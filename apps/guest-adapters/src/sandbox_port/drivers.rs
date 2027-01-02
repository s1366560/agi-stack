use super::*;

fn durable_required() -> bool {
    std::env::var("AGISTACK_REQUIRE_DURABLE_WORKSPACE").is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn mode(cfg: &Configuration) -> Result<WorkspacePersistenceMode, Fault> {
    let mode = WorkspacePersistenceMode::parse(&cfg.persistence_mode)
        .ok_or_else(|| invalid("invalid persistence_mode"))?;
    if durable_required() && mode != WorkspacePersistenceMode::DurableVolume {
        return Err(invalid("durable workspace required"));
    }
    if mode == WorkspacePersistenceMode::DurableVolume
        && (cfg.fallback_enabled
            || cfg.lifecycle != "per_session"
            || cfg.fallback_provider.is_some())
    {
        return Err(invalid(
            "durable_volume requires per_session without fallback",
        ));
    }
    if !(30..=86400).contains(&cfg.idle_timeout_secs)
        || !matches!(
            cfg.lifecycle.as_str(),
            "per_session" | "ephemeral" | "per_command"
        )
        || cfg
            .fallback_provider
            .as_ref()
            .is_some_and(|id| !matches!(id.as_str(), "docker" | "cubesandbox"))
    {
        return Err(invalid("invalid lifecycle or fallback"));
    }
    Ok(mode)
}

fn session(cfg: &Configuration) -> SessionSandboxConfig {
    SessionSandboxConfig {
        lifecycle: SandboxLifecycleMode::parse(&cfg.lifecycle),
        idle_timeout_secs: cfg.idle_timeout_secs,
        default_template_id: Some(if cfg.active_provider == "docker" {
            cfg.docker_image.clone()
        } else {
            cfg.cubesandbox_template_id.clone()
        }),
        allow_internet_access: cfg.allow_internet_access,
        fallback_provider: cfg.fallback_provider.clone(),
        fallback_enabled: cfg.fallback_enabled,
        fallback_cooldown_ms: DEFAULT_FALLBACK_COOLDOWN_MS,
    }
}

fn cube(cfg: &Configuration, api_key: Option<String>) -> CubeSandboxConfig {
    CubeSandboxConfig {
        api_url: cfg.cubesandbox_api_url.clone(),
        api_key,
        domain: cfg.cubesandbox_domain.clone(),
        proxy_node_ip: (!cfg.cubesandbox_proxy_node_ip.is_empty())
            .then(|| cfg.cubesandbox_proxy_node_ip.clone()),
        proxy_port: cfg.cubesandbox_proxy_port,
        default_template_id: cfg.cubesandbox_template_id.clone(),
        default_timeout_secs: cfg.idle_timeout_secs,
        default_workdir: "/workspace".into(),
        process_user: "root".into(),
        allow_internet_access: cfg.allow_internet_access,
        ..Default::default()
    }
}

fn docker(cfg: &Configuration, hardening: &DockerHardeningPolicy) -> DockerCloudSandboxConfig {
    DockerCloudSandboxConfig {
        image: cfg.docker_image.clone(),
        allow_network: cfg.allow_internet_access,
        workdir: "/workspace".into(),
        hardening: hardening.clone(),
        ..Default::default()
    }
}

fn candidate_key(
    live: &CubeSandboxConfig,
    cfg: &Configuration,
    key: Option<&str>,
) -> Result<Option<String>, Fault> {
    match key {
        Some(raw) => Ok((!raw.trim().is_empty()).then(|| raw.trim().to_string())),
        None if live.api_key.is_none()
            || live.api_url.trim_end_matches('/')
                == cfg.cubesandbox_api_url.trim_end_matches('/') =>
        {
            Ok(live.api_key.clone())
        }
        None => Err(invalid(
            "provide a new key for the changed CubeAPI endpoint",
        )),
    }
}

async fn set_key(host: &ScopedHostApi, key: Option<&str>) -> RuntimeResult<()> {
    match key {
        Some(value) => host.secret_set("default", SECRET_KEY, value).await,
        None => host.secret_delete("default", SECRET_KEY).await.map(|_| ()),
    }
}

impl State {
    pub(super) async fn open(host: &ScopedHostApi, resources: &Resources) -> RuntimeResult<Self> {
        let mut cfg = Configuration::from_settings(&host.settings_get(), &resources.default_image);
        let stored = host.storage_get("default", STORAGE_KEY).await?;
        if let Some(value) = stored.as_ref() {
            cfg.apply_stored_json(value);
        }
        let key = host.secret_get("default", SECRET_KEY).await.ok().flatten();
        if cfg.persistence_mode == "durable_volume"
            && (!cfg.fallback_enabled || !durable_required())
        {
            // Legacy durable rows could retain a disabled fallback provider.
            cfg.fallback_provider = None;
            cfg.fallback_enabled = false;
        }
        let persistence = mode(&cfg).map_err(|(_, msg)| RuntimeError::Other(msg))?;
        let cube = Arc::new(
            CubeSandboxProvider::new(cube(&cfg, key))
                .map_err(|_| RuntimeError::Other("invalid CubeAPI configuration".into()))?,
        );
        let docker = docker(&cfg, &resources.hardening);
        DockerCloudSandboxProvider::validate_config(&docker)
            .map_err(|_| RuntimeError::Other("invalid Docker configuration".into()))?;
        let docker = Arc::new(DockerCloudSandboxProvider::new(docker));
        let registry = SandboxProviderRegistry::new();
        registry.register(cube.clone());
        registry.register(docker.clone());
        let active = registry
            .get(&cfg.active_provider)
            .ok_or_else(|| RuntimeError::Other("unknown sandbox provider".into()))?;
        let manager = Arc::new(match persistence {
            WorkspacePersistenceMode::DurableVolume => {
                SessionSandboxManager::new_durable(registry, active, session(&cfg))
                    .map_err(|e| RuntimeError::Other(e.to_string()))?
            }
            WorkspacePersistenceMode::EphemeralLocalDev => {
                SessionSandboxManager::new(registry, active, session(&cfg))
            }
        });
        manager.set_quota_port(resources.quota.clone());
        manager.set_workspace_coordinator(resources.coordinator.clone());
        Ok(Self {
            manager,
            cube,
            docker,
            hardening: resources.hardening.clone(),
            configuration: Arc::new(tokio::sync::Mutex::new((0, cfg))),
        })
    }

    pub(super) async fn inspect(&self, caller: &PrincipalContext) -> Reply {
        let lock = self.configuration.lock().await;
        let mut cfg = lock.1.clone();
        let active = self.manager.active_provider();
        let fallback = self.manager.fallback_status();
        let details = caller.is_platform_superadmin();
        if !details {
            cfg.cubesandbox_api_url.clear();
            cfg.cubesandbox_domain.clear();
            cfg.cubesandbox_proxy_node_ip.clear();
            cfg.cubesandbox_proxy_port = 0;
        }
        Ok(json!({
            "config":cfg, "display_name":active.display_name(), "capabilities":active.capabilities(),
            "effective_provider":fallback.effective_provider, "fallback_provider":fallback.fallback_provider,
            "fallback_enabled":fallback.fallback_enabled,"degraded":fallback.degraded,
            "fallback_reason":if details {fallback.fallback_reason} else {None},
            "count":self.manager.list_leases(Some(&caller.tenant_id)).len(),
            "has_key":details && self.cube.config().api_key.is_some_and(|k|!k.trim().is_empty()),
        }))
    }

    pub(super) async fn transition(
        &self,
        host: &ScopedHostApi,
        revision: u64,
        cfg: Configuration,
        origin: &agistack_runtime::ResourceOrigin,
    ) -> Reply {
        let mut lock = self.configuration.lock().await;
        if revision != lock.0 {
            return Err((
                Failure::Conflict,
                "configuration changed, reload and retry".into(),
            ));
        }
        if !host.is_current() {
            return Err(forbidden());
        }
        let key = authorization::authorized_key(origin, &lock.1, Some(&cfg))?;
        let mode = mode(&cfg)?;
        let transition = self.manager.lock_runtime_transition().await;
        let driver = self
            .manager
            .registry()
            .get(&cfg.active_provider)
            .ok_or_else(|| invalid("unknown sandbox provider"))?;
        let old_cube = self.cube.config();
        let old_docker = self.docker.config();
        let next_key = candidate_key(&old_cube, &cfg, key.as_deref())?;
        let new_cube = cube(&cfg, next_key.clone());
        let new_docker = docker(&cfg, &self.hardening);
        CubeSandboxProvider::validate_config(&new_cube)
            .map_err(|_| invalid("invalid CubeAPI configuration"))?;
        DockerCloudSandboxProvider::validate_config(&new_docker)
            .map_err(|_| invalid("invalid Docker configuration"))?;
        let session = session(&cfg);
        transition
            .validate(mode, &driver, &session)
            .map_err(provider)?;
        let before = transition.snapshot();
        let stored = host
            .storage_get("default", STORAGE_KEY)
            .await
            .map_err(|_| internal())?;
        if key.is_some() {
            set_key(host, next_key.as_deref())
                .await
                .map_err(|_| internal())?;
        }
        if host
            .storage_set("default", STORAGE_KEY, json!(cfg))
            .await
            .is_err()
        {
            if key.is_some() {
                let _ = set_key(host, old_cube.api_key.as_deref()).await;
            }
            return Err(internal());
        }
        let result = self
            .cube
            .reconfigure(new_cube)
            .and_then(|_| self.docker.reconfigure(new_docker))
            .and_then(|_| {
                transition.apply(
                    self.manager.registry().list(),
                    driver.clone(),
                    session,
                    mode,
                )
            })
            .map_err(provider)
            .and_then(|_| self.bind(host).map_err(|_| internal()));
        if let Err(error) = result {
            let _ = self.cube.reconfigure(old_cube.clone());
            let _ = self.docker.reconfigure(old_docker);
            transition.restore(before);
            let _ = self.bind(host);
            match stored {
                Some(value) => {
                    let _ = host.storage_set("default", STORAGE_KEY, value).await;
                }
                None => {
                    let _ = host.storage_delete("default", STORAGE_KEY).await;
                }
            }
            if key.is_some() {
                let _ = set_key(host, old_cube.api_key.as_deref()).await;
            }
            return Err(error);
        }
        *lock = (revision + 1, cfg);
        Ok(json!({
            "provider_id":driver.provider_id(), "display_name":driver.display_name(),
            "capabilities":driver.capabilities(), "persistence_mode":lock.1.persistence_mode,
        }))
    }

    pub(super) async fn probe(
        &self,
        draft: Option<Configuration>,
        origin: &agistack_runtime::ResourceOrigin,
    ) -> Reply {
        let key = authorization::authorized_key(
            origin,
            &self.configuration.lock().await.1,
            draft.as_ref(),
        )?;
        let (driver, api_url): (Arc<dyn CloudSandboxProvider>, String) = if let Some(cfg) = draft {
            mode(&cfg)?;
            let key = candidate_key(&self.cube.config(), &cfg, key.as_deref())?;
            let cube = CubeSandboxProvider::new(cube(&cfg, key))
                .map_err(|_| invalid("invalid CubeAPI configuration"))?;
            let docker = docker(&cfg, &self.hardening);
            DockerCloudSandboxProvider::validate_config(&docker)
                .map_err(|_| invalid("invalid Docker configuration"))?;
            match cfg.active_provider.as_str() {
                "cubesandbox" => (Arc::new(cube), cfg.cubesandbox_api_url),
                "docker" => (
                    Arc::new(DockerCloudSandboxProvider::new(docker)),
                    String::new(),
                ),
                _ => return Err(invalid("unknown provider")),
            }
        } else {
            (self.manager.active_provider(), self.cube.config().api_url)
        };
        match driver.health_check().await {
            Ok(health) if health.provider_id == driver.provider_id() => Ok(
                json!({"provider_id":health.provider_id,"healthy":health.healthy,"latency_ms":health.latency_ms,"api_url":api_url}),
            ),
            _ => Err((Failure::Health, "provider health unavailable".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_endpoint_never_inherits_saved_credentials() {
        let mut cfg = Configuration::default();
        let live = cube(&cfg, Some("local-placeholder".into()));
        cfg.cubesandbox_api_url = "https://other.invalid".into();
        assert!(candidate_key(&live, &cfg, None).is_err());
        assert_eq!(candidate_key(&live, &cfg, Some("")).unwrap(), None);
        assert_eq!(
            candidate_key(&live, &cfg, Some("new")).unwrap().as_deref(),
            Some("new")
        );
    }

    #[test]
    fn drivers_enforce_durable_policy_even_if_guest_is_untrusted() {
        let mut cfg = Configuration {
            persistence_mode: "durable_volume".into(),
            ..Configuration::default()
        };
        assert!(mode(&cfg).is_err());
        cfg.fallback_enabled = false;
        cfg.fallback_provider = None;
        assert!(mode(&cfg).is_ok());
        cfg.lifecycle = "ephemeral".into();
        assert!(mode(&cfg).is_err());
    }
}
