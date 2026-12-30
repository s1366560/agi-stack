//! Fail-closed Host EventBus port (`host.plugin_assets`, `host_port:plugin_assets`)
//! unifying activation-scoped `[assets]` mounts, verified compat mounts,
//! activation-bound ephemeral registries (e.g. runtime skills), and Host-brokered
//! dynamic provider queries with 3s timeout isolation.
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use agistack_plugins::PluginManager;
use agistack_runtime::{
    EventEnvelope, HostKernel, PermissionGrantTable, PluginAssetKind, PluginAssetMountPort,
    PrincipalContext, RuntimeError, RuntimeResult, ScopedIdentityPort, CAP_HOST_PORT_PLUGIN_ASSETS,
    HOST_PLUGIN_ASSETS,
};
use serde_json::{json, Value};

use crate::workspace_fs_ops::{list_dir_entries, list_tree_entries, read_text_file, SymlinkPolicy};

#[path = "plugin_assets_types.rs"]
mod types;
use types::{
    event_principal, map_assets_err, valid_non_host_topic, AssetsState, EphemeralEntry, MountEntry,
    PluginAssetsRequest, ProviderEntry, CAP_PLUGIN_ASSETS,
};

const PROVIDER_TIMEOUT: Duration = Duration::from_secs(3);

pub(crate) struct PluginAssetsRegistry {
    kernel: HostKernel,
    manager: Option<Weak<PluginManager>>,
    permissions: PermissionGrantTable,
    identity: Option<Arc<dyn ScopedIdentityPort>>,
    state: Arc<Mutex<AssetsState>>,
    next_id: AtomicU64,
}

pub(crate) fn register(
    kernel: &HostKernel,
    manager: Option<Weak<PluginManager>>,
    identity: Option<Arc<dyn ScopedIdentityPort>>,
) -> RuntimeResult<Arc<PluginAssetsRegistry>> {
    let registry = Arc::new(PluginAssetsRegistry {
        kernel: kernel.clone(),
        manager,
        permissions: kernel.permissions().clone(),
        identity,
        state: Arc::new(Mutex::new(AssetsState::default())),
        next_id: AtomicU64::new(1),
    });
    kernel.attach_plugin_assets_port(registry.clone());
    let bus = kernel.events();
    let effects = kernel.context().effects();
    bus.register_metadata_only("host", &[HOST_PLUGIN_ASSETS.to_owned()], effects);
    let handler_reg = Arc::clone(&registry);
    bus.handle(
        "host",
        HOST_PLUGIN_ASSETS,
        Arc::new(move |env| {
            let reg = Arc::clone(&handler_reg);
            Box::pin(async move { reg.execute(env).await })
        }),
        effects,
    )?;
    kernel.register_host_capability(CAP_HOST_PORT_PLUGIN_ASSETS);
    Ok(registry)
}

impl PluginAssetMountPort for PluginAssetsRegistry {
    fn mount_dir(
        &self,
        owner_plugin: &str,
        activation_id: u64,
        kind: PluginAssetKind,
        dir_path: String,
    ) -> RuntimeResult<String> {
        if activation_id == 0 {
            return Err(RuntimeError::Other(
                "plugin asset mount requires a live activation".into(),
            ));
        }
        let canon = PathBuf::from(&dir_path)
            .canonicalize()
            .map_err(|_| RuntimeError::Other("plugin asset directory unavailable".into()))?;
        if !canon.is_dir() {
            return Err(RuntimeError::Other(
                "plugin asset path is not a directory".into(),
            ));
        }
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mount_id = format!("mnt-{seq}");
        let mut guard = self
            .state
            .lock()
            .map_err(|_| RuntimeError::Other("plugin assets lock poisoned".into()))?;
        guard.mounts.insert(
            mount_id.clone(),
            MountEntry {
                mount_id: mount_id.clone(),
                owner_plugin: owner_plugin.to_owned(),
                activation_id,
                kind,
                canonical_dir: canon,
                compat: false,
                registry_plugin: None,
            },
        );
        Ok(mount_id)
    }

    fn unmount_dir(&self, mount_id: &str) {
        if let Ok(mut guard) = self.state.lock() {
            guard.mounts.remove(mount_id);
        }
    }
}

impl PluginAssetsRegistry {
    fn authorize_caller(&self, env: &EventEnvelope, p: &PrincipalContext) -> RuntimeResult<()> {
        let plugin = env.source_plugin.trim();
        if plugin.is_empty()
            || p.tenant_id.trim().is_empty()
            || p.tenant_id == "*"
            || p.user_id.is_empty()
            || matches!(p.auth_method.as_str(), "none" | "anonymous")
        {
            return Err(RuntimeError::PermissionDenied {
                plugin: plugin.to_owned(),
                capability: CAP_PLUGIN_ASSETS.into(),
                reason: "invalid host.plugin_assets caller identity".into(),
            });
        }
        self.permissions
            .check_plugin_capability(plugin, &p.tenant_id, CAP_PLUGIN_ASSETS)
            .map_err(|reason| RuntimeError::PermissionDenied {
                plugin: plugin.to_owned(),
                capability: CAP_PLUGIN_ASSETS.into(),
                reason,
            })?;
        if p.auth_method != "session_tool"
            && !matches!(p.auth_method.as_str(), "system" | "local_ipc" | "local_dev")
        {
            if let Some(identity) = &self.identity {
                let live = identity
                    .principal_for(&p.tenant_id, &p.user_id)
                    .ok_or_else(|| RuntimeError::PermissionDenied {
                        plugin: plugin.to_owned(),
                        capability: CAP_PLUGIN_ASSETS.into(),
                        reason: "caller is no longer an active tenant member".into(),
                    })?;
                if live.tenant_id != p.tenant_id || live.user_id != p.user_id {
                    return Err(RuntimeError::PermissionDenied {
                        plugin: plugin.to_owned(),
                        capability: CAP_PLUGIN_ASSETS.into(),
                        reason: "caller identity mismatch".into(),
                    });
                }
            }
        }
        Ok(())
    }

    fn authorize_owner(
        &self,
        caller_plugin: &str,
        owner_plugin: &str,
        allowed_topics: &[&str],
        require_live_activation: bool,
    ) -> RuntimeResult<u64> {
        let owner = owner_plugin.trim();
        if owner.is_empty() {
            return Err(RuntimeError::PermissionDenied {
                plugin: caller_plugin.to_owned(),
                capability: CAP_PLUGIN_ASSETS.into(),
                reason: "owner_plugin is required".into(),
            });
        }
        let attested = owner == caller_plugin
            || self
                .kernel
                .events()
                .active_caller_for(caller_plugin)
                .is_some_and(|(sender, topic)| {
                    sender == owner && allowed_topics.contains(&topic.as_str())
                });
        if !attested {
            return Err(RuntimeError::PermissionDenied {
                plugin: caller_plugin.to_owned(),
                capability: CAP_PLUGIN_ASSETS.into(),
                reason: format!("caller '{caller_plugin}' cannot act on behalf of '{owner}'"),
            });
        }
        match self
            .kernel
            .execution_activation(owner)
            .filter(|&id| id != 0)
        {
            Some(id) => Ok(id),
            None if !require_live_activation => Ok(0),
            None => Err(RuntimeError::PermissionDenied {
                plugin: caller_plugin.to_owned(),
                capability: CAP_PLUGIN_ASSETS.into(),
                reason: format!("owner plugin '{owner}' has no active execution"),
            }),
        }
    }

    fn is_live_in_binding(&self, owner: &str, activation_id: u64) -> bool {
        activation_id != 0 && self.kernel.execution_activation(owner) == Some(activation_id)
    }

    fn ensure_owner_cleanup(&self, owner: &str, activation_id: u64) {
        if activation_id == 0 {
            return;
        }
        let should_register = {
            let Ok(mut guard) = self.state.lock() else {
                return;
            };
            guard
                .registered_activations
                .insert((owner.to_owned(), activation_id))
        };
        if !should_register {
            return;
        }
        let state = Arc::clone(&self.state);
        let owner_owned = owner.to_owned();
        let _ = self
            .kernel
            .on_activation_dispose(owner, activation_id, move || {
                if let Ok(mut guard) = state.lock() {
                    guard
                        .registered_activations
                        .remove(&(owner_owned.clone(), activation_id));
                    guard.mounts.retain(|_, m| {
                        !(m.owner_plugin == owner_owned && m.activation_id == activation_id)
                    });
                    guard.ephemeral.retain(|_, e| {
                        !(e.owner_plugin == owner_owned && e.activation_id == activation_id)
                    });
                    guard.providers.retain(|_, p| {
                        !(p.owner_plugin == owner_owned && p.activation_id == activation_id)
                    });
                }
            });
    }

    fn resolve_live_mount(&self, caller_plugin: &str, mount_id: &str) -> RuntimeResult<PathBuf> {
        let entry = {
            let guard = self
                .state
                .lock()
                .map_err(|_| RuntimeError::Other("plugin assets lock poisoned".into()))?;
            guard.mounts.get(mount_id).cloned()
        }
        .ok_or_else(|| RuntimeError::Other(format!("unknown asset mount '{mount_id}'")))?;
        if entry
            .registry_plugin
            .as_deref()
            .is_some_and(|reg| reg != caller_plugin)
        {
            return Err(RuntimeError::PermissionDenied {
                plugin: caller_plugin.to_owned(),
                capability: CAP_PLUGIN_ASSETS.into(),
                reason: "asset mount is scoped to another plugin registry".into(),
            });
        }
        if !self.is_live_in_binding(&entry.owner_plugin, entry.activation_id) {
            return Err(RuntimeError::PermissionDenied {
                plugin: entry.owner_plugin,
                capability: CAP_PLUGIN_ASSETS.into(),
                reason: "asset mount activation is no longer live in this execution".into(),
            });
        }
        Ok(entry.canonical_dir)
    }

    async fn execute(&self, env: EventEnvelope) -> RuntimeResult<Value> {
        let principal = event_principal(&env);
        self.authorize_caller(&env, &principal)?;
        let caller_plugin = env.source_plugin.clone();
        let scope = env
            .request_scope()
            .cloned()
            .unwrap_or_else(|| self.kernel.scope().clone());
        let req: PluginAssetsRequest = serde_json::from_value(env.payload)
            .map_err(|e| RuntimeError::Other(format!("invalid host.plugin_assets request: {e}")))?;

        match req {
            PluginAssetsRequest::ListMounts { kind } => {
                let filter = match kind.as_deref() {
                    Some(raw) => Some(PluginAssetKind::parse(raw).ok_or_else(|| {
                        RuntimeError::Other(format!("invalid asset kind '{raw}'"))
                    })?),
                    None => None,
                };
                let mut mounts: Vec<MountEntry> = {
                    let guard = self
                        .state
                        .lock()
                        .map_err(|_| RuntimeError::Other("plugin assets lock poisoned".into()))?;
                    guard.mounts.values().cloned().collect()
                };
                mounts.sort_by(|a, b| {
                    a.owner_plugin
                        .cmp(&b.owner_plugin)
                        .then_with(|| a.mount_id.cmp(&b.mount_id))
                });
                let items: Vec<Value> = mounts
                    .into_iter()
                    .filter(|m| {
                        m.registry_plugin.is_none()
                            || m.registry_plugin.as_deref() == Some(caller_plugin.as_str())
                    })
                    .filter(|m| filter.is_none_or(|k| m.kind == k))
                    .filter(|m| self.is_live_in_binding(&m.owner_plugin, m.activation_id))
                    .map(|m| {
                        json!({
                            "mount_id": m.mount_id,
                            "owner_plugin": m.owner_plugin,
                            "kind": m.kind.as_str(),
                            "display_path": m.canonical_dir.to_string_lossy(),
                        })
                    })
                    .collect();
                Ok(json!({ "mounts": items }))
            }
            PluginAssetsRequest::ListDir { mount_id, rel_path } => {
                let root = self.resolve_live_mount(&caller_plugin, &mount_id)?;
                tokio::task::spawn_blocking(move || {
                    list_dir_entries(&root, &rel_path, SymlinkPolicy::Reject)
                })
                .await
                .map_err(|e| RuntimeError::Other(e.to_string()))?
                .map_err(|(code, msg)| map_assets_err(&caller_plugin, code, msg))
            }
            PluginAssetsRequest::ListTree {
                mount_id,
                rel_path,
                max_depth,
                max_entries,
            } => {
                let root = self.resolve_live_mount(&caller_plugin, &mount_id)?;
                tokio::task::spawn_blocking(move || {
                    list_tree_entries(
                        &root,
                        &rel_path,
                        max_depth,
                        max_entries,
                        SymlinkPolicy::Reject,
                    )
                })
                .await
                .map_err(|e| RuntimeError::Other(e.to_string()))?
                .map_err(|(code, msg)| map_assets_err(&caller_plugin, code, msg))
            }
            PluginAssetsRequest::ReadText {
                mount_id,
                rel_path,
                max_bytes,
                truncate,
            } => {
                let root = self.resolve_live_mount(&caller_plugin, &mount_id)?;
                tokio::task::spawn_blocking(move || {
                    read_text_file(
                        &root,
                        &rel_path,
                        max_bytes,
                        truncate,
                        false,
                        SymlinkPolicy::Reject,
                    )
                })
                .await
                .map_err(|e| RuntimeError::Other(e.to_string()))?
                .map_err(|(code, msg)| map_assets_err(&caller_plugin, code, msg))
            }
            PluginAssetsRequest::RegisterCompatMount {
                owner_plugin,
                kind,
                dir,
            } => {
                let activation_id = self.authorize_owner(
                    &caller_plugin,
                    &owner_plugin,
                    types::COMPAT_MOUNT_TOPICS,
                    true,
                )?;
                let asset_kind = PluginAssetKind::parse(&kind)
                    .ok_or_else(|| RuntimeError::Other(format!("invalid asset kind '{kind}'")))?;
                let candidate = PathBuf::from(&dir).canonicalize().map_err(|_| {
                    RuntimeError::PermissionDenied {
                        plugin: caller_plugin.clone(),
                        capability: CAP_PLUGIN_ASSETS.into(),
                        reason: "compat mount directory does not exist".into(),
                    }
                })?;
                if !candidate.is_dir() {
                    return Err(RuntimeError::PermissionDenied {
                        plugin: caller_plugin,
                        capability: CAP_PLUGIN_ASSETS.into(),
                        reason: "compat mount path is not a directory".into(),
                    });
                }
                let existing_id = {
                    let guard = self
                        .state
                        .lock()
                        .map_err(|_| RuntimeError::Other("plugin assets lock poisoned".into()))?;
                    guard
                        .mounts
                        .values()
                        .find(|m| {
                            m.owner_plugin == owner_plugin
                                && m.kind == asset_kind
                                && m.canonical_dir == candidate
                                && m.activation_id == activation_id
                                && (!m.compat
                                    || m.registry_plugin.as_deref() == Some(caller_plugin.as_str()))
                        })
                        .map(|m| m.mount_id.clone())
                };
                if let Some(mount_id) = existing_id {
                    return Ok(json!({ "mounted": true, "mount_id": mount_id }));
                }
                let pkg_dir = self
                    .manager
                    .as_ref()
                    .and_then(Weak::upgrade)
                    .and_then(|mgr| mgr.package_dir(&owner_plugin))
                    .and_then(|p| p.canonicalize().ok())
                    .ok_or_else(|| RuntimeError::PermissionDenied {
                        plugin: caller_plugin.clone(),
                        capability: CAP_PLUGIN_ASSETS.into(),
                        reason: format!(
                            "compat mount denied: '{owner_plugin}' has no verified installed package directory"
                        ),
                    })?;
                if !candidate.starts_with(&pkg_dir) {
                    return Err(RuntimeError::PermissionDenied {
                        plugin: caller_plugin,
                        capability: CAP_PLUGIN_ASSETS.into(),
                        reason: "compat mount path must lie strictly inside owner package_dir"
                            .into(),
                    });
                }
                self.ensure_owner_cleanup(&owner_plugin, activation_id);
                let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
                let mount_id = format!("mnt-{seq}");
                {
                    let mut guard = self
                        .state
                        .lock()
                        .map_err(|_| RuntimeError::Other("plugin assets lock poisoned".into()))?;
                    guard.mounts.insert(
                        mount_id.clone(),
                        MountEntry {
                            mount_id: mount_id.clone(),
                            owner_plugin,
                            activation_id,
                            kind: asset_kind,
                            canonical_dir: candidate,
                            compat: true,
                            registry_plugin: Some(caller_plugin),
                        },
                    );
                }
                Ok(json!({ "mounted": true, "mount_id": mount_id }))
            }
            PluginAssetsRequest::UnregisterCompatMount { owner_plugin, kind } => {
                let _ = self.authorize_owner(
                    &caller_plugin,
                    &owner_plugin,
                    types::COMPAT_UNMOUNT_TOPICS,
                    false,
                )?;
                let asset_kind = PluginAssetKind::parse(&kind)
                    .ok_or_else(|| RuntimeError::Other(format!("invalid asset kind '{kind}'")))?;
                let removed = {
                    let mut guard = self
                        .state
                        .lock()
                        .map_err(|_| RuntimeError::Other("plugin assets lock poisoned".into()))?;
                    let before = guard.mounts.len();
                    guard.mounts.retain(|_, m| {
                        !(m.compat
                            && m.registry_plugin.as_deref() == Some(caller_plugin.as_str())
                            && m.owner_plugin == owner_plugin
                            && m.kind == asset_kind)
                    });
                    before - guard.mounts.len()
                };
                Ok(json!({ "unmounted": removed > 0, "count": removed }))
            }
            PluginAssetsRequest::EphemeralPut {
                namespace,
                owner_plugin,
                key,
                value,
            } => {
                if namespace.trim().is_empty()
                    || owner_plugin.trim().is_empty()
                    || key.trim().is_empty()
                {
                    return Err(RuntimeError::Other(
                        "namespace, owner_plugin, and key are required".into(),
                    ));
                }
                let activation_id = self.authorize_owner(
                    &caller_plugin,
                    &owner_plugin,
                    types::EPHEMERAL_PUT_TOPICS,
                    true,
                )?;
                self.ensure_owner_cleanup(&owner_plugin, activation_id);
                {
                    let mut guard = self
                        .state
                        .lock()
                        .map_err(|_| RuntimeError::Other("plugin assets lock poisoned".into()))?;
                    let map_key = (caller_plugin, namespace, key.clone());
                    if let Some(existing) = guard.ephemeral.get(&map_key) {
                        if self.is_live_in_binding(&existing.owner_plugin, existing.activation_id)
                            && (existing.owner_plugin != owner_plugin
                                || existing.activation_id != activation_id)
                        {
                            return Err(RuntimeError::Other(format!(
                                "conflict: ephemeral entry '{key}' is already owned by '{}'",
                                existing.owner_plugin
                            )));
                        }
                    }
                    guard.ephemeral.insert(
                        map_key,
                        EphemeralEntry {
                            owner_plugin,
                            activation_id,
                            key: key.clone(),
                            value,
                        },
                    );
                }
                Ok(json!({ "stored": true, "key": key }))
            }
            PluginAssetsRequest::EphemeralDelete {
                namespace,
                owner_plugin,
                key,
            } => {
                let _ = self.authorize_owner(
                    &caller_plugin,
                    &owner_plugin,
                    types::EPHEMERAL_DELETE_TOPICS,
                    false,
                )?;
                let removed = {
                    let mut guard = self
                        .state
                        .lock()
                        .map_err(|_| RuntimeError::Other("plugin assets lock poisoned".into()))?;
                    let map_key = (caller_plugin, namespace, key.clone());
                    if guard
                        .ephemeral
                        .get(&map_key)
                        .is_some_and(|e| e.owner_plugin == owner_plugin)
                    {
                        guard.ephemeral.remove(&map_key);
                        true
                    } else {
                        false
                    }
                };
                Ok(json!({ "deleted": removed, "key": key }))
            }
            PluginAssetsRequest::EphemeralList { namespace } => {
                let entries: Vec<EphemeralEntry> = {
                    let guard = self
                        .state
                        .lock()
                        .map_err(|_| RuntimeError::Other("plugin assets lock poisoned".into()))?;
                    guard
                        .ephemeral
                        .iter()
                        .filter(|((reg, ns, _), _)| reg == &caller_plugin && ns == &namespace)
                        .map(|(_, entry)| entry.clone())
                        .collect()
                };
                let items: Vec<Value> = entries
                    .into_iter()
                    .filter(|e| self.is_live_in_binding(&e.owner_plugin, e.activation_id))
                    .map(|e| {
                        json!({
                            "owner_plugin": e.owner_plugin,
                            "key": e.key,
                            "value": e.value,
                        })
                    })
                    .collect();
                Ok(json!({ "entries": items }))
            }
            PluginAssetsRequest::ProviderRegister {
                namespace,
                owner_plugin,
                provider_id,
                rank,
                list_topic,
                load_topic,
            } => {
                if namespace.trim().is_empty()
                    || owner_plugin.trim().is_empty()
                    || provider_id.trim().is_empty()
                    || !valid_non_host_topic(&list_topic)
                    || !valid_non_host_topic(&load_topic)
                {
                    return Err(RuntimeError::Other(
                        "invalid dynamic provider registration".into(),
                    ));
                }
                let activation_id = self.authorize_owner(
                    &caller_plugin,
                    &owner_plugin,
                    types::PROVIDER_REGISTER_TOPICS,
                    true,
                )?;
                let owner_handles = self.kernel.active_manifest(&owner_plugin).is_some_and(|m| {
                    m.events.handles.iter().any(|h| h.topic == list_topic)
                        && m.events.handles.iter().any(|h| h.topic == load_topic)
                });
                if !owner_handles {
                    return Err(RuntimeError::PermissionDenied {
                        plugin: owner_plugin,
                        capability: format!("event:handle:{list_topic}"),
                        reason: "provider owner does not declare list_topic and load_topic".into(),
                    });
                }
                self.ensure_owner_cleanup(&owner_plugin, activation_id);
                let provider_key = format!("{owner_plugin}:{}", provider_id.trim());
                let order = self.next_id.fetch_add(1, Ordering::Relaxed);
                {
                    let mut guard = self
                        .state
                        .lock()
                        .map_err(|_| RuntimeError::Other("plugin assets lock poisoned".into()))?;
                    guard.providers.insert(
                        (caller_plugin, namespace, provider_key.clone()),
                        ProviderEntry {
                            owner_plugin,
                            activation_id,
                            provider_id: provider_id.trim().to_owned(),
                            rank,
                            order,
                            list_topic,
                            load_topic,
                        },
                    );
                }
                Ok(json!({ "registered": true, "provider_key": provider_key }))
            }
            PluginAssetsRequest::ProviderUnregister {
                namespace,
                owner_plugin,
                provider_id,
            } => {
                let _ = self.authorize_owner(
                    &caller_plugin,
                    &owner_plugin,
                    types::PROVIDER_UNREGISTER_TOPICS,
                    false,
                )?;
                let provider_key = format!("{owner_plugin}:{}", provider_id.trim());
                let removed = {
                    let mut guard = self
                        .state
                        .lock()
                        .map_err(|_| RuntimeError::Other("plugin assets lock poisoned".into()))?;
                    let key = (caller_plugin, namespace, provider_key.clone());
                    if guard
                        .providers
                        .get(&key)
                        .is_some_and(|p| p.owner_plugin == owner_plugin)
                    {
                        guard.providers.remove(&key);
                        true
                    } else {
                        false
                    }
                };
                Ok(json!({ "unregistered": removed, "provider_key": provider_key }))
            }
            PluginAssetsRequest::ProviderList { namespace } => {
                let providers: Vec<(String, ProviderEntry)> = {
                    let guard = self
                        .state
                        .lock()
                        .map_err(|_| RuntimeError::Other("plugin assets lock poisoned".into()))?;
                    guard
                        .providers
                        .iter()
                        .filter(|((reg, ns, _), _)| reg == &caller_plugin && ns == &namespace)
                        .map(|((_, _, key), entry)| (key.clone(), entry.clone()))
                        .collect()
                };
                let items: Vec<Value> = providers
                    .into_iter()
                    .filter(|(_, p)| self.is_live_in_binding(&p.owner_plugin, p.activation_id))
                    .map(|(key, p)| {
                        json!({
                            "provider_key": key,
                            "owner_plugin": p.owner_plugin,
                            "provider_id": p.provider_id,
                            "rank": p.rank,
                            "order": p.order,
                        })
                    })
                    .collect();
                Ok(json!({ "providers": items }))
            }
            PluginAssetsRequest::ProviderQuery {
                namespace,
                provider_key,
                mode,
                payload,
            } => {
                let entry = {
                    let guard = self
                        .state
                        .lock()
                        .map_err(|_| RuntimeError::Other("plugin assets lock poisoned".into()))?;
                    guard
                        .providers
                        .get(&(caller_plugin.clone(), namespace, provider_key.clone()))
                        .cloned()
                }
                .ok_or_else(|| {
                    RuntimeError::Other(format!("provider '{provider_key}' unavailable"))
                })?;
                if !self.is_live_in_binding(&entry.owner_plugin, entry.activation_id) {
                    return Err(RuntimeError::Other(format!(
                        "provider '{provider_key}' is no longer active in this execution"
                    )));
                }
                let topic = match mode.as_str() {
                    "list" => entry.list_topic.as_str(),
                    "load" => entry.load_topic.as_str(),
                    _ => return Err(RuntimeError::Other("invalid provider_query mode".into())),
                };
                let binding = self.kernel.events().bind_execution(&scope, &principal)?;
                let query_env = EventEnvelope::new(topic, &caller_plugin, &principal, payload);
                tokio::time::timeout(
                    PROVIDER_TIMEOUT,
                    binding.run(self.kernel.events().request_to_in(
                        &scope,
                        &entry.owner_plugin,
                        query_env,
                    )),
                )
                .await
                .map_err(|_| RuntimeError::Other(format!("provider '{provider_key}' timed out")))?
            }
        }
    }
}

#[cfg(test)]
#[path = "plugin_assets_port_tests.rs"]
mod tests;
