//! One physical provider per desktop. Old and new policy revisions share
//! grants and input state. A private candidate never starts a process.
use super::*;
use agistack_adapters_cua::CuaSessionState;
use agistack_plugin_sdk::native::DesktopHelper;

#[derive(Clone, Default)]
pub(super) struct Desktop(
    Arc<tokio::sync::Mutex<Option<Mount>>>,
    pub(super) Arc<agistack_automation_control::Device>,
);

struct Helper {
    path: String,
    package: Option<DesktopHelper>,
    client: Option<Arc<CuaClient>>,
    provider: Arc<dyn CuaProvider>,
}

impl Helper {
    fn new(plugin: &CuaPlugin, path: String, package: Option<DesktopHelper>) -> Self {
        let mut client = None;
        let provider: Arc<dyn CuaProvider> = if let Some(p) = &plugin.override_provider {
            Arc::clone(p)
        } else {
            let mut builder = CuaClient::builder();
            if !path.is_empty() {
                builder = builder.helper_path(PathBuf::from(&path));
            }
            if let Some(arbiter) = &plugin.hardware_arbiter {
                builder = builder.hardware_arbiter(Arc::clone(arbiter));
            }
            let connection = Arc::new(builder.build());
            client = Some(Arc::clone(&connection));
            Arc::new(HelperCuaProvider::new(
                connection,
                (!path.is_empty()).then(|| path.clone()),
            ))
        };
        Self {
            path,
            package,
            client,
            provider,
        }
    }

    fn same_program(&self, candidate: &Self) -> bool {
        match (&self.package, &candidate.package) {
            (Some(a), Some(b)) => a.sha256() == b.sha256(),
            (None, None) => self.path == candidate.path,
            _ => false,
        }
    }

    async fn shutdown(self) {
        if let Some(client) = &self.client {
            client.begin_shutdown();
            client
                .stop_all_sessions("Computer Use helper retired")
                .await;
            client.shutdown().await;
        }
        // Keep the verified executable alive until the process has exited.
        drop(self.package);
    }
}

struct Mount {
    helper: Helper,
    registry: Arc<CuaProviderRegistry>,
    permissions: Arc<CuaPermissionStore>,
    sessions: Arc<CuaSessionState>,
    users: usize,
}

impl Mount {
    fn open(plugin: &CuaPlugin, helper: Helper, settings: &Value) -> RuntimeResult<Self> {
        let (permissions, first_setup) = match &plugin.permissions_path {
            Some(path) => {
                let exists = path.try_exists().map_err(|e| {
                    RuntimeError::Other(format!("cannot check Computer Use permissions: {e}"))
                })?;
                (Arc::new(CuaPermissionStore::open(path)), !exists)
            }
            None => (Arc::new(CuaPermissionStore::in_memory()), true),
        };
        if first_setup {
            let blocked = settings
                .get("system_input_blocked")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            permissions
                .set_system_input_blocked(blocked)
                .map_err(RuntimeError::Other)?;
        }
        let registry = Arc::new(CuaProviderRegistry::new());
        registry
            .register(
                helper.provider.provider_name().to_owned(),
                helper.provider.clone(),
            )
            .map_err(|e| RuntimeError::Other(e.to_string()))?;
        Ok(Self {
            helper,
            registry,
            permissions,
            sessions: Arc::new(CuaSessionState::new()),
            users: 0,
        })
    }
}

impl Desktop {
    pub(super) async fn active_client(&self) -> Option<Arc<CuaClient>> {
        self.0
            .lock()
            .await
            .as_ref()
            .and_then(|mount| mount.helper.client.clone())
    }

    pub(super) async fn acquire(
        &self,
        plugin: &CuaPlugin,
        host: &ScopedHostApi,
        settings: &Value,
        max_click_hold_ms: u64,
    ) -> RuntimeResult<Arc<DshCuaEngine>> {
        let package = host.desktop_helper()?;
        let path = match &package {
            Some(helper) => helper
                .path()
                .to_str()
                .ok_or_else(|| RuntimeError::Other("Invalid desktop helper path".into()))?
                .to_owned(),
            None => helper_path(
                settings,
                std::env::var("AGISTACK_CUA_HELPER_BIN").ok().as_deref(),
            )?,
        };
        let candidate = Helper::new(plugin, path, package);
        let mut slot = self.0.lock().await;
        let candidate = match slot.as_ref() {
            None => {
                *slot = Some(Mount::open(plugin, candidate, settings)?);
                None
            }
            Some(mount) if mount.helper.same_program(&candidate) => None,
            Some(_) => Some(candidate),
        };
        let active = slot.as_mut().expect("initialized desktop");
        let mut engine = DshCuaEngine::new(
            active.registry.clone(),
            active.permissions.clone(),
            active.helper.path.clone(),
        );
        engine.device = self.1.clone();
        engine.sessions = active.sessions.clone();
        let engine = Arc::new(
            engine
                .with_max_click_hold_ms(max_click_hold_ms)
                .with_observer(Arc::new(HostBusObserver { host: host.clone() })),
        );
        active.users += 1;
        let shared = self.clone();
        host.on_dispose_async(move || async move { shared.release().await });
        let shared = self.clone();
        let live = host.clone();
        let published = engine.clone();
        host.on_published(move || async move {
            if let Some(candidate) = candidate {
                let mut slot = shared.0.lock().await;
                let Some(active) = slot.as_mut().filter(|_| live.is_current()) else {
                    return;
                };
                let retired = if published
                    .replace_helper(candidate.provider.clone(), candidate.path.clone())
                    .await
                    .is_ok()
                {
                    std::mem::replace(&mut active.helper, candidate)
                } else {
                    candidate
                };
                retired.shutdown().await;
            }
            // Only the selected generation probes. No prompts or app enumeration.
            if live.is_current() {
                let _ = published.system_status().await;
            }
        })?;
        Ok(engine)
    }

    async fn release(&self) {
        let mut slot = self.0.lock().await;
        let Some(active) = slot.as_mut() else { return };
        active.users -= 1;
        if active.users == 0 {
            if let Some(mount) = slot.take() {
                mount.helper.shutdown().await;
            }
        }
    }
}
