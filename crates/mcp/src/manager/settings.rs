//! One configuration writer per manager. The caller holds registration_lock
//! across the durable change and replacement of the in-memory connection.
use super::*;

/// Maximum compare-and-swap retry attempts when concurrent replicas update shared MCP config.
pub(super) const MAX_CONFIG_STORE_CAS_ATTEMPTS: usize = 16;

impl McpManager {
    /// Replacement preparation cannot migrate secrets or write the shared file.
    /// A credential from one endpoint must never be used to probe another.
    pub async fn replacement_configs(
        &self,
        previous: &Self,
    ) -> Result<Vec<McpServerConfig>, McpError> {
        let entries: Vec<DiskMcpServerConfig> = if let Some(kv) = self.current_config_store() {
            kv.load_entries().await?.unwrap_or_default()
        } else {
            let path = self
                .current_config_path()
                .ok_or_else(|| McpError::SecretStore("missing config path".into()))?;
            match std::fs::read(path) {
                Ok(bytes) => serde_json::from_slice(&bytes)?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
                Err(e) => return Err(e.into()),
            }
        };
        let store = self.current_secret_store();
        let expected = previous.durable_settings().await;
        if entries.len() != expected.len() {
            return Err(McpError::Disconnected("MCP registrations changed".into()));
        }
        let mut staged = BTreeMap::new();
        let mut configs = vec![];
        for item in entries {
            let (saved, legacy) = migrate_disk_entry(item, None).await?;
            let approved = expected
                .get(&saved.name)
                .ok_or_else(|| McpError::Disconnected("unapproved MCP server".into()))?;
            if legacy
                || serde_json::to_vec(approved)? != serde_json::to_vec(&saved)?
                || staged.insert(saved.name.clone(), saved.clone()).is_some()
            {
                return Err(McpError::SecretStore(
                    "uncommitted MCP configuration".into(),
                ));
            }
            if !saved.enabled {
                continue;
            }
            let config = hydrate_persisted_config(&saved, store.as_deref()).await?;
            let digest = endpoint_digest(&config)?;
            if previous
                .servers
                .read()
                .await
                .get(&config.name)
                .is_some_and(|e| e.endpoint != digest)
            {
                return Err(McpError::Disconnected("MCP endpoint changed".into()));
            }
            configs.push(config);
        }
        *self.inactive_persisted.write().await = staged;
        Ok(configs)
    }

    /// Reconcile local non-sidecar MCP servers with the shared [`McpConfigStore`] (Cloud PG KV).
    /// No-op when no shared config store is attached (Desktop/local SQLite mode).
    pub async fn sync_from_config_store(&self, allow_stdio: bool) -> Result<(), McpError> {
        let Some(cfg_store) = self.current_config_store() else {
            return Ok(());
        };
        let disk_entries = cfg_store.load_entries().await?.unwrap_or_default();
        let secret_store = self.current_secret_store();
        let mut desired: BTreeMap<String, PersistedMcpServerConfig> = BTreeMap::new();
        for item in disk_entries {
            match migrate_disk_entry(item, secret_store.as_deref()).await {
                Ok((persisted, _)) => {
                    desired.insert(persisted.name.clone(), persisted);
                }
                Err(err) => {
                    tracing::warn!(error = %err, "skipping unreadable shared MCP server entry");
                }
            }
        }

        let mut to_remove = Vec::new();
        let mut to_connect = Vec::new();
        let mut to_store_inactive = Vec::new();
        {
            let active = self.servers.read().await;
            let inactive = self.inactive_persisted.read().await;
            for (name, entry) in active.iter() {
                if entry.sidecar_owners.is_empty() && !desired.contains_key(name) {
                    to_remove.push(name.clone());
                }
            }
            for name in inactive.keys() {
                if !desired.contains_key(name) {
                    to_remove.push(name.clone());
                }
            }
            for (name, persisted) in &desired {
                let active_entry = active.get(name);
                if active_entry.is_some_and(|e| !e.sidecar_owners.is_empty()) {
                    continue;
                }
                let desired_bytes = serde_json::to_vec(persisted)?;
                if !persisted.enabled {
                    let inactive_same = inactive
                        .get(name)
                        .and_then(|p| serde_json::to_vec(p).ok())
                        .is_some_and(|b| b == desired_bytes);
                    if active_entry.is_some() || !inactive_same {
                        to_store_inactive.push(persisted.clone());
                    }
                    continue;
                }
                let active_same = active_entry
                    .and_then(|e| serde_json::to_vec(&e.persisted).ok())
                    .is_some_and(|b| b == desired_bytes);
                if !active_same {
                    to_connect.push(persisted.clone());
                }
            }
        }

        let mut changed = false;
        if !to_remove.is_empty() {
            let mut active = self.servers.write().await;
            let mut inactive = self.inactive_persisted.write().await;
            for name in &to_remove {
                if active
                    .get(name)
                    .is_some_and(|e| e.sidecar_owners.is_empty())
                {
                    active.remove(name);
                    changed = true;
                }
                if inactive.remove(name).is_some() {
                    changed = true;
                }
            }
        }

        if !to_store_inactive.is_empty() {
            let mut active = self.servers.write().await;
            let mut inactive = self.inactive_persisted.write().await;
            for persisted in to_store_inactive {
                if active
                    .get(&persisted.name)
                    .is_some_and(|e| e.sidecar_owners.is_empty())
                {
                    active.remove(&persisted.name);
                }
                inactive.insert(persisted.name.clone(), persisted);
                changed = true;
            }
        }

        for persisted in to_connect {
            let hydrated = match hydrate_persisted_config(&persisted, secret_store.as_deref()).await
            {
                Ok(cfg) => cfg,
                Err(err) => {
                    tracing::warn!(
                        server = %persisted.name,
                        error = %err,
                        "failed to hydrate shared MCP server config during sync"
                    );
                    self.inactive_persisted
                        .write()
                        .await
                        .insert(persisted.name.clone(), persisted);
                    continue;
                }
            };
            if !allow_stdio && matches!(hydrated.transport, McpTransportConfig::Stdio { .. }) {
                self.inactive_persisted
                    .write()
                    .await
                    .insert(persisted.name.clone(), persisted);
                continue;
            }
            match self.connect_transport(&hydrated).await {
                Ok(transport) => match transport.list_tools().await {
                    Ok(tools) => {
                        let gen = transport.tools_changed_generation();
                        let digest = endpoint_digest(&hydrated)?;
                        let name = persisted.name.clone();
                        let mut active = self.servers.write().await;
                        if active
                            .get(&name)
                            .is_some_and(|e| !e.sidecar_owners.is_empty())
                        {
                            continue;
                        }
                        active.insert(
                            name.clone(),
                            ServerEntry {
                                registration: NEXT_REGISTRATION.fetch_add(1, Ordering::Relaxed),
                                sidecar_owners: BTreeSet::new(),
                                endpoint: digest,
                                persisted,
                                ephemeral_config: None,
                                client: Arc::new(transport),
                                last_synced_gen: gen,
                                tools,
                            },
                        );
                        drop(active);
                        self.inactive_persisted.write().await.remove(&name);
                        changed = true;
                    }
                    Err(err) => {
                        tracing::warn!(
                            server = %persisted.name,
                            error = %err,
                            "shared MCP server list_tools failed during sync"
                        );
                        self.inactive_persisted
                            .write()
                            .await
                            .insert(persisted.name.clone(), persisted);
                    }
                },
                Err(err) => {
                    tracing::warn!(
                        server = %persisted.name,
                        error = %err,
                        "shared MCP server connect failed during sync"
                    );
                    self.inactive_persisted
                        .write()
                        .await
                        .insert(persisted.name.clone(), persisted);
                }
            }
        }

        if changed {
            self.rebuild_cached_defs().await;
        }
        Ok(())
    }

    async fn durable_settings(&self) -> BTreeMap<String, PersistedMcpServerConfig> {
        let mut combined: BTreeMap<String, PersistedMcpServerConfig> = {
            let inactive = self.inactive_persisted.read().await;
            inactive.clone()
        };
        {
            let active = self.servers.read().await;
            for (name, entry) in active.iter() {
                if entry.sidecar_owners.is_empty() {
                    combined.insert(name.clone(), entry.persisted.clone());
                }
            }
        }
        combined
    }

    pub(super) async fn existing_secret_keys(&self, name: &str) -> BTreeSet<String> {
        if let Some(keys) = self
            .servers
            .read()
            .await
            .get(name)
            .map(|e| e.persisted.secret_keys())
        {
            return keys;
        }
        self.inactive_persisted
            .read()
            .await
            .get(name)
            .map(PersistedMcpServerConfig::secret_keys)
            .unwrap_or_default()
    }

    pub(super) async fn commit_settings(
        &self,
        name: &str,
        selection: Option<&PersistedMcpServerConfig>,
        secrets: &[(String, String)],
    ) -> Result<(), McpError> {
        let _persist_guard = self.persist_lock.lock().await;
        let cfg_store = self.current_config_store();
        enum PersistTarget {
            SharedKv(Arc<dyn McpConfigStore>),
            Disk(PathBuf, Vec<u8>),
        }

        let target = if let Some(kv) = cfg_store {
            if self.has_unmigrated_legacy.load(Ordering::SeqCst) {
                return Err(McpError::SecretStore(
                    "cannot replace unmigrated MCP settings".into(),
                ));
            }
            Some(PersistTarget::SharedKv(kv))
        } else if let Some(path) = self.current_config_path() {
            if self.has_unmigrated_legacy.load(Ordering::SeqCst) {
                return Err(McpError::SecretStore(
                    "cannot replace unmigrated MCP settings".into(),
                ));
            }
            let mut settings = self.durable_settings().await;
            if let Some(selection) = selection {
                settings.insert(name.into(), selection.clone());
            } else {
                settings.remove(name);
            }
            let values: Vec<_> = settings.into_values().collect();
            Some(PersistTarget::Disk(
                path,
                serde_json::to_vec_pretty(&values)?,
            ))
        } else {
            None
        };
        let store = self.current_secret_store();
        let mut before = vec![];
        if let Some(store) = store.as_deref() {
            for (key, _) in secrets {
                before.push((key, store.get_secret(key).await?));
            }
        }
        let mut applied = 0;
        let commit = async {
            if let Some(store) = store.as_deref() {
                for (key, value) in secrets {
                    store.set_secret(key, value).await?;
                    applied += 1;
                }
            }
            match target {
                Some(PersistTarget::SharedKv(kv)) => {
                    self.commit_shared_kv_cas(kv.as_ref(), store.as_deref(), name, selection)
                        .await?;
                }
                Some(PersistTarget::Disk(path, bytes)) => {
                    write_private_atomic(&path, &bytes)?;
                }
                None => {}
            }
            Ok(())
        }
        .await;
        if commit.is_err() {
            if let Some(store) = store.as_deref() {
                for (key, prior) in before.into_iter().take(applied).rev() {
                    match prior {
                        Some(value) => store.set_secret(key, &value).await?,
                        None => {
                            store.delete_secret(key).await?;
                        }
                    }
                }
            }
        }
        commit
    }

    async fn commit_shared_kv_cas(
        &self,
        kv: &dyn McpConfigStore,
        secret_store: Option<&dyn McpSecretStore>,
        name: &str,
        selection: Option<&PersistedMcpServerConfig>,
    ) -> Result<(), McpError> {
        for attempt in 0..MAX_CONFIG_STORE_CAS_ATTEMPTS {
            let snapshot = kv.load_snapshot().await?.unwrap_or_default();
            let mut settings = BTreeMap::new();
            for item in snapshot.entries {
                if item.name == name {
                    continue;
                }
                let (persisted, _) = migrate_disk_entry(item, secret_store).await?;
                settings.insert(persisted.name.clone(), persisted);
            }
            if let Some(selection) = selection {
                settings.insert(name.into(), selection.clone());
            }
            let values: Vec<_> = settings.into_values().collect();
            let next_revision = snapshot.revision.checked_add(1).unwrap_or(1);
            match kv
                .compare_and_swap_entries(snapshot.revision, next_revision, &values)
                .await?
            {
                McpConfigCasOutcome::Committed => return Ok(()),
                McpConfigCasOutcome::Conflict { .. }
                    if attempt + 1 < MAX_CONFIG_STORE_CAS_ATTEMPTS =>
                {
                    continue;
                }
                McpConfigCasOutcome::Conflict { current_revision } => {
                    return Err(McpError::SecretStore(format!(
                        "concurrent MCP configuration update conflict after {MAX_CONFIG_STORE_CAS_ATTEMPTS} attempts (current revision {current_revision})"
                    )));
                }
            }
        }
        Err(McpError::SecretStore(
            "concurrent MCP configuration update exhausted CAS retries".into(),
        ))
    }

    pub async fn disconnect_server(&self, name: &str) -> bool {
        self.try_disconnect_server(name).await.unwrap_or(false)
    }

    pub async fn try_disconnect_server(&self, name: &str) -> Result<bool, McpError> {
        let _registration = self.registration_lock.lock().await;
        self.reject_sidecar(name).await?;
        if !self.reserves_server_name(name).await {
            return Ok(false);
        }
        let keys = self.existing_secret_keys(name).await;
        self.commit_settings(name, None, &[]).await?;
        self.servers.write().await.remove(name);
        self.inactive_persisted.write().await.remove(name);
        self.rebuild_cached_defs().await;
        if let Some(store) = self.current_secret_store() {
            for key in keys {
                if store.delete_secret(&key).await.is_err() {
                    tracing::warn!(server=%name,"failed to remove an unused MCP credential");
                }
            }
        }
        Ok(true)
    }
}
