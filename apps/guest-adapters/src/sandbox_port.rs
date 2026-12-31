//! Native sandbox resources. Only the published, explicitly granted instance
//! can use the driver. The v3 guest owns scheduling policy and the HTTP API.
use std::sync::{Arc, Mutex};

use agistack_cloud_sandbox_contracts::resource::{
    Configuration, Failure, Operation, Reply, Scope, CAPABILITY, TOPIC,
};
use agistack_runtime::{
    host_api::ResourceHandler, HostKernel, PrincipalContext, RuntimeError, RuntimeResult,
    ScopedHostApi,
};
use agistack_sandbox_docker::DockerHardeningPolicy;
use agistack_sandbox_provider::{
    BoundCloudSandboxHandle, CloudSandboxProvider, CubeSandboxConfig, CubeSandboxProvider,
    DockerCloudSandboxConfig, DockerCloudSandboxProvider, SandboxLifecycleMode,
    SandboxProviderError, SandboxProviderRegistry, SandboxQuotaPort, SessionSandboxConfig,
    SessionSandboxManager, WorkspaceCoordinationPort, WorkspacePersistenceMode,
    DEFAULT_FALLBACK_COOLDOWN_MS,
};
use serde_json::{json, Value};

mod authorization;
mod drivers;
#[cfg(test)]
mod tests;
mod workspaces;

const PLUGIN: &str = "agistack.cloud-sandbox";
const STORAGE_KEY: &str = "runtime_config";
const SECRET_KEY: &str = "cubesandbox_api_key";
type Fault = (Failure, String);

struct Resources {
    default_image: String,
    hardening: DockerHardeningPolicy,
    quota: Option<Arc<dyn SandboxQuotaPort>>,
    coordinator: Option<Arc<dyn WorkspaceCoordinationPort>>,
    active: Mutex<Option<Binding>>,
}

struct Binding {
    owner: Arc<ScopedHostApi>,
    state: Arc<State>,
    reaper: tokio::task::JoinHandle<()>,
}

struct State {
    manager: Arc<SessionSandboxManager>,
    cube: Arc<CubeSandboxProvider>,
    docker: Arc<DockerCloudSandboxProvider>,
    hardening: DockerHardeningPolicy,
    configuration: Arc<tokio::sync::Mutex<(u64, Configuration)>>,
}

pub(super) fn register(
    kernel: &HostKernel,
    default_image: String,
    hardening: DockerHardeningPolicy,
    quota: Option<Arc<dyn SandboxQuotaPort>>,
    coordinator: Option<Arc<dyn WorkspaceCoordinationPort>>,
) -> RuntimeResult<()> {
    let resources = Arc::new(Resources {
        default_image,
        hardening,
        quota,
        coordinator,
        active: Mutex::new(None),
    });
    kernel.register_resource_port(
        PLUGIN,
        TOPIC,
        CAPABILITY,
        &["sandbox:provider:bind", "storage:kv:self", "secret:self"],
        move |host| Arc::clone(&resources).attach(host),
    )
}

impl Resources {
    async fn attach(self: Arc<Self>, host: ScopedHostApi) -> RuntimeResult<ResourceHandler> {
        if host.scope() != &agistack_runtime::ScopePath::Global {
            return Err(RuntimeError::Other(
                "global sandbox provider cannot be tenant-bound".into(),
            ));
        }
        let current = self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|live| live.state.clone());
        // Retain leases and quota reservations on a compatible upgrade. V2's
        // host service drains separately before the first v3 activation.
        let state = match current {
            Some(state) => state,
            None => Arc::new(State::open(&host, &self).await?),
        };
        let owner = Arc::new(host);
        let lock = state.configuration.clone().try_lock_owned().map_err(|_| {
            RuntimeError::Other("sandbox configuration transition in progress".into())
        })?;
        state.bind(&owner)?;
        let slot = self.clone();
        let active = owner.clone();
        let resource = state.clone();
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|_| RuntimeError::Other("sandbox resources require a task runtime".into()))?;
        owner.on_committed(move || {
            // A rejected draft leaves both the old callback and reaper intact.
            let manager = resource.manager.clone();
            let callback = Arc::downgrade(&active);
            let background = runtime.clone();
            manager.set_degradation_hook(Arc::new(move |event| {
                let Some(host) = callback.upgrade() else {
                    return;
                };
                background.spawn(async move {
                    let _ = host
                        .events_publish(
                            &PrincipalContext::system(),
                            "sandbox.provider.degraded",
                            json!({
                                "primary_provider":event.primary_provider,
                                "fallback_provider":event.fallback_provider,
                                "reason":event.reason,
                            }),
                        )
                        .await;
                });
            }));
            let mut guard = slot.active.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(old) = guard.take() {
                old.reaper.abort();
            }
            let reaper = runtime.spawn(async move {
                let mut timer = tokio::time::interval(std::time::Duration::from_secs(60));
                loop {
                    timer.tick().await;
                    let _ = manager.reap_idle().await;
                }
            });
            *guard = Some(Binding {
                owner: active,
                state: resource,
                reaper,
            });
            drop(lock);
        })?;
        let expected = owner.clone();
        owner.on_dispose_async(move || async move {
            let binding = {
                let mut live = self.active.lock().unwrap_or_else(|e| e.into_inner());
                if !live
                    .as_ref()
                    .is_some_and(|b| Arc::ptr_eq(&b.owner, &expected))
                {
                    return;
                }
                live.take().expect("verified owner")
            };
            binding.reaper.abort();
            let _ = binding.reaper.await;
            let manager = &binding.state.manager;
            if manager.persistence_mode() == WorkspacePersistenceMode::DurableVolume {
                let _ = manager.detach_local_leases_only().await;
            } else {
                let _ = manager.destroy_all_sandboxes().await;
            }
        });
        Ok(Arc::new(move |principal, value, origin| {
            let owner = owner.clone();
            let state = state.clone();
            Box::pin(async move {
                let reply = match serde_json::from_value(value) {
                    Ok(op) if authorized(&origin, &principal, &op) => {
                        state.execute(&owner, &principal, op, &origin).await
                    }
                    Ok(_) => Err(forbidden()),
                    Err(_) => Err(invalid("invalid sandbox operation")),
                };
                Ok(json!(reply))
            })
        }))
    }
}

impl State {
    fn bind(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        let driver = self.manager.active_provider();
        host.sandbox_provider_bind(
            driver.provider_id(),
            driver.display_name(),
            driver.capabilities().supports_remote_fs,
            Arc::new(BoundCloudSandboxHandle(self.manager.clone())),
        )
    }

    async fn execute(
        &self,
        host: &ScopedHostApi,
        caller: &PrincipalContext,
        op: Operation,
        origin: &agistack_runtime::ResourceOrigin,
    ) -> Reply {
        use Operation::*;
        let read = matches!(
            op,
            Inspect
                | Drivers
                | Leases
                | Workspaces { .. }
                | Workspace { .. }
                | Snapshots { .. }
                | Versions { .. }
        );
        let permission = if read {
            "agistack.cloud-sandbox:read"
        } else {
            "agistack.cloud-sandbox:configure"
        };
        if !host.resource_execution_active()
            || (!read && !host.is_current())
            || caller.auth_method == "system"
            || caller.user_id.is_empty()
            || caller.tenant_id.trim().is_empty()
            || host.check_principal_permission(caller, permission).is_err()
            || host
                .require_capability(&caller.tenant_id, "sandbox:provider:bind")
                .is_err()
            || !read
                && !caller.is_platform_superadmin()
                && !caller.has_permission(permission)
                && !matches!(caller.role.as_str(), "owner" | "admin")
        {
            return Err(forbidden());
        }
        // Tenant admins may manage their own leases. Global driver operations
        // can touch credentials, remote endpoints and the infrastructure of
        // other tenants and require platform authority.
        if matches!(
            op,
            ReadConfiguration | Transition { .. } | Probe { .. } | Recover { .. }
        ) && !caller.is_platform_superadmin()
        {
            return Err(forbidden());
        }
        if !read && !matches!(op, ReadConfiguration) {
            host.claim_resource_request(origin)
                .map_err(|_| forbidden())?;
        }
        let tenant = &caller.tenant_id;
        match op {
            Inspect => self.inspect(caller).await,
            Drivers => {
                let drivers = self.manager.registry().list().into_iter().map(|driver|json!({
                    "provider_id":driver.provider_id(), "display_name":driver.display_name(),
                    "capabilities":driver.capabilities(),
                })).collect::<Vec<_>>();
                Ok(json!({"drivers":drivers, "active":self.manager.active_provider_id()}))
            }
            ReadConfiguration => {
                let cfg = self.configuration.lock().await;
                Ok(json!({"revision":cfg.0,"config":cfg.1}))
            }
            Transition { revision, config } => {
                self.transition(host, revision, config, origin).await
            }
            Probe { draft } => self.probe(draft, origin).await,
            Leases => Ok(json!(self.manager.list_leases(Some(tenant)))),
            Pause { id } => {
                self.manager
                    .pause_sandbox_by_id(tenant, &id)
                    .await
                    .map_err(provider)?;
                Ok(Value::Null)
            }
            Resume { id } => Ok(json!(self
                .manager
                .resume_sandbox_by_id(tenant, &id)
                .await
                .map_err(provider)?)),
            Destroy { id } => {
                self.manager
                    .destroy_sandbox_by_id(tenant, &id)
                    .await
                    .map_err(provider)?;
                Ok(Value::Null)
            }
            workspace => self.workspace(caller, workspace).await,
        }
    }
}

fn forbidden() -> Fault {
    (Failure::Forbidden, "sandbox access denied".into())
}
fn invalid(reason: impl Into<String>) -> Fault {
    (Failure::Invalid, reason.into())
}
fn internal() -> Fault {
    (Failure::Internal, "sandbox driver operation failed".into())
}

fn provider(err: SandboxProviderError) -> Fault {
    use SandboxProviderError::*;
    let code = match &err {
        PermissionDenied(_) => return forbidden(),
        QuotaExceeded(message) => return (Failure::Quota, message.clone()),
        NotFound(_) | VolumeNotFound(_) => Failure::Missing,
        Conflict(_) | VolumeInUse(_) => Failure::Conflict,
        InvalidConfig(_) | DurabilityViolation(_) => Failure::Invalid,
        Unsupported(_, _) => Failure::Unsupported,
        Unavailable(_, _) | Transport(_) => {
            return (Failure::Unavailable, "provider unavailable".into())
        }
        Execution(_) => return internal(),
    };
    (code, err.to_string())
}

use authorization::authorized;
