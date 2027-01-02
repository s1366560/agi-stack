//! One immutable guest per mount. Routes, tools, events, and dependency registrations
//! remain live even when there is no child process. Never look up the default release
//! or acquire the profile lock on the request path.
mod client;
mod transport;

use crate::process_diagnostics::{ProcessDiagnostics, ProcessStats};
use agistack_plugin_abi as abi;
use agistack_plugin_host_protocol::{
    HostCall, HostFrame, WorkerFrame, MAX_GUEST_FRAME_BYTES, MAX_IN_FLIGHT,
};
use agistack_runtime::journal::JournalCaller;
use agistack_runtime::scoped_api::guest::{
    bind_guest, guest_principal, GuestCallbacks, GuestEventKind,
};
use agistack_runtime::{
    route_handler, EventEnvelope, PluginHttpRequest, PluginHttpResponse, PluginManifestV2,
    PrincipalContext, RuntimeError, RuntimeResult, ScopedHostApi, ZeroPrivilegePlugin,
};
use async_trait::async_trait;
use client::{Client, Pending};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch, Semaphore},
    time::{timeout, Instant},
};
pub(crate) use transport::preflight_process_module;
pub use transport::{plugin_host_executable, validate_process_module};
use transport::{MountCache, Worker};

const IDLE: Duration = Duration::from_secs(300);
const RESTART_WINDOW: Duration = Duration::from_secs(300);
const MAX_RESTARTS: usize = 3;
const MAX_TENANTS: usize = 64;
const LONG_RPC_WALL_MS: u64 = 300_000;

/// Proof that a process module already passed `Purpose::Preflight` (compile,
/// embedded manifest check, and `__agistack_activate`) with `cache` warmed
/// outside `ProfileLock`.
pub(crate) struct ProcessPreflight {
    pub(crate) cache: Arc<MountCache>,
    bytes_sha256: String,
    manifest_digest: String,
    config_digest: String,
}

impl ProcessPreflight {
    pub(crate) fn new(
        cache: Arc<MountCache>,
        manifest: &PluginManifestV2,
        bytes: &[u8],
        config: &Value,
    ) -> Self {
        Self {
            cache,
            bytes_sha256: crate::market_download::sha256_hex(bytes),
            manifest_digest: digest_json(manifest),
            config_digest: digest_json(config),
        }
    }

    pub(crate) fn matches(
        &self,
        manifest: &PluginManifestV2,
        bytes: &[u8],
        config: &Value,
    ) -> bool {
        self.bytes_sha256 == crate::market_download::sha256_hex(bytes)
            && self.manifest_digest == digest_json(manifest)
            && self.config_digest == digest_json(config)
    }
}

fn digest_json(value: &impl serde::Serialize) -> String {
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    crate::market_download::sha256_hex(&bytes)
}

struct Module {
    manifest: PluginManifestV2,
    bytes: Vec<u8>,
}

pub(crate) struct ProcessPlugin {
    module: Arc<Module>,
    diagnostics: ProcessDiagnostics,
    restoring: bool,
    preflight: Option<ProcessPreflight>,
}

impl ProcessPlugin {
    pub(crate) fn new(
        manifest: PluginManifestV2,
        bytes: Vec<u8>,
        diagnostics: ProcessDiagnostics,
        restoring: bool,
        preflight: Option<ProcessPreflight>,
    ) -> Self {
        Self {
            module: Arc::new(Module { manifest, bytes }),
            diagnostics,
            restoring,
            preflight,
        }
    }
}

#[async_trait]
impl ZeroPrivilegePlugin for ProcessPlugin {
    fn manifest(&self) -> PluginManifestV2 {
        self.module.manifest.clone()
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        let mut expected = self.manifest();
        expected.id = host.plugin_id().to_owned();
        if host.package_id() != self.module.manifest.id || &expected != host.manifest() {
            return Err(RuntimeError::Other(
                "unexpected process guest binding".into(),
            ));
        }
        // Reuse the pre-lock preflight proof + warmed MountCache when the
        // exact bytes, manifest, and live settings match; otherwise fail closed
        // and run a fresh preflight inside the reversible mount.
        let live_config = host.settings_get();
        let cache = if let Some(pf) = self
            .preflight
            .as_ref()
            .filter(|pf| pf.matches(&self.module.manifest, &self.module.bytes, &live_config))
        {
            Arc::clone(&pf.cache)
        } else {
            let cache = Arc::new(MountCache::default());
            if !self.restoring {
                Worker::start(
                    &self.module,
                    &cache,
                    live_config,
                    transport::Purpose::Preflight,
                )
                .await
                .map_err(|error| RuntimeError::Other(error.into()))?
                .shutdown()
                .await;
            }
            cache
        };
        let pool = Arc::new(Pool {
            module: self.module.clone(),
            host: host.clone(),
            cache,
            stats: self.diagnostics.mount(host)?,
            slots: Mutex::new(Some(BTreeMap::new())),
        });
        let retired = pool.clone();
        host.on_dispose_async(move || async move { retired.close().await });
        bind_guest(host, Arc::new(PoolHandle(pool.clone())))?;
        for route in &expected.routes {
            let pool = pool.clone();
            let api = host.clone();
            let cap = format!("route:register:{}", route.path);
            host.routes_register(
                &route.method,
                &route.path,
                route_handler(move |req| {
                    let (pool, api, cap) = (pool.clone(), api.clone(), cap.clone());
                    async move { pool.request(&api, &cap, req).await }
                }),
            )?;
        }
        start_declarative_intervals(host);
        Ok(())
    }
}

fn start_declarative_intervals(host: &ScopedHostApi) {
    let intervals = host.manifest().runtime.intervals.clone();
    if intervals.is_empty() {
        return;
    }
    let (stop_tx, stop_rx) = watch::channel(false);
    host.on_dispose_sync(move || {
        let _ = stop_tx.send(true);
    });
    let host_for_pub = host.clone();
    let intervals_for_pub = intervals.clone();
    let rx_for_pub = stop_rx.clone();
    if host
        .on_published(move || async move {
            spawn_interval_loops(host_for_pub, intervals_for_pub, rx_for_pub);
        })
        .is_err()
    {
        spawn_interval_loops(host.clone(), intervals, stop_rx);
    }
}

fn spawn_interval_loops(
    host: ScopedHostApi,
    intervals: Vec<agistack_runtime::PluginIntervalSpec>,
    stop_rx: watch::Receiver<bool>,
) {
    for spec in intervals {
        let host = host.clone();
        let mut stop = stop_rx.clone();
        tokio::spawn(async move {
            let period = Duration::from_millis(spec.interval_ms.max(1000));
            loop {
                tokio::select! {
                    biased;
                    changed = stop.wait_for(|&stopped| stopped) => {
                        let _ = changed;
                        break;
                    }
                    _ = tokio::time::sleep(period) => {}
                }
                if *stop.borrow() || !host.is_current() {
                    break;
                }
                let _ = tokio::select! {
                    biased;
                    changed = stop.wait_for(|&stopped| stopped) => {
                        let _ = changed;
                        break;
                    }
                    res = host.dispatch_declared_interval(&spec.id, &spec.topic) => res,
                };
            }
        });
    }
}

#[derive(Default)]
struct Slot {
    current: Option<Arc<Client>>,
    failures: VecDeque<Instant>,
}
impl Slot {
    fn allows_start(&mut self, now: Instant) -> bool {
        self.failures
            .retain(|last| now.duration_since(*last) < RESTART_WINDOW);
        // The initial attempt consumes no restart allowance.
        self.failures.len() <= MAX_RESTARTS
    }
}

struct Pool {
    module: Arc<Module>,
    host: ScopedHostApi,
    cache: Arc<MountCache>,
    stats: ProcessStats,
    slots: Mutex<Option<BTreeMap<String, Slot>>>,
}

struct PoolHandle(Arc<Pool>);

struct CallSpec<'a> {
    host: &'a ScopedHostApi,
    principal: &'a PrincipalContext,
    journal_caller: &'a JournalCaller,
    cap: &'a str,
    kind: u32,
    request: Value,
    allow_retry: bool,
    allow_isolation: bool,
}

enum CallError {
    Forbidden,
    Timeout,
    Unavailable,
    Guest {
        error: abi::PluginError,
        calls_made: u32,
    },
}

fn outer_call_timeout(manifest: &PluginManifestV2) -> Duration {
    let wall_ms = manifest.runtime.limits.max_wall_ms.unwrap_or(5000);
    let long_rpc = manifest.requires_resource_rpc()
        || wall_ms >= 20_000
        || manifest.permissions.required.iter().any(|p| {
            matches!(
                p.as_str(),
                "event:request:host.ptc.eval"
                    | "event:request:host.memory"
                    | "event:request:host.graph"
                    | "event:request:host.task"
                    | "event:request:agent.session.distill"
                    | "timer:self"
            ) || p.starts_with("event:request:llm.")
        });
    Duration::from_millis(if long_rpc {
        wall_ms.max(LONG_RPC_WALL_MS)
    } else {
        wall_ms
    })
}

impl Pool {
    fn connect(self: &Arc<Self>, tenant: &str) -> Option<Arc<Client>> {
        let mut guard = self.slots.lock().ok()?;
        let slots = guard.as_mut()?;
        let now = Instant::now();
        if slots.len() >= MAX_TENANTS && !slots.contains_key(tenant) {
            slots.retain(|id, slot| {
                slot.allows_start(now);
                if slot.current.is_none() && slot.failures.is_empty() {
                    self.stats.dormant(id);
                    return false;
                }
                true
            });
            if slots.len() >= MAX_TENANTS {
                return None;
            }
        }
        let slot = slots.entry(tenant.into()).or_default();
        if let Some(client) = &slot.current {
            return Some(client.clone());
        }
        if !slot.allows_start(now) {
            self.stats.failed(tenant, "restart_limit");
            return None;
        }
        self.stats.starting(
            tenant,
            if slot.failures.is_empty() {
                "request"
            } else {
                "restart"
            },
        );
        let client = Client::launch(self, tenant.to_owned());
        slot.current = Some(client.clone());
        Some(client)
    }

    fn is_read_only_tool(&self, name: &str) -> bool {
        self.module
            .manifest
            .runtime
            .tools
            .iter()
            .find(|t| t.name == name)
            .is_some_and(|t| t.effective_risk_flags().0)
    }

    async fn call_worker(self: &Arc<Self>, spec: CallSpec<'_>) -> Result<Value, CallError> {
        let CallSpec {
            host,
            principal,
            journal_caller,
            cap,
            kind,
            request,
            allow_retry,
            allow_isolation,
        } = spec;
        let tenant = &principal.tenant_id;
        if !authorized(host, tenant, cap) {
            return Err(CallError::Forbidden);
        }
        let duration = outer_call_timeout(&self.module.manifest);
        let max_attempts = if allow_retry { 2 } else { 1 };
        for attempt in 0..max_attempts {
            let Some(mut client) = self.connect(tenant) else {
                return Err(CallError::Unavailable);
            };
            if client.stopping() {
                // This request has never been dispatched. Finish draining the
                // previous process before acquiring a new slot for this tenant.
                client.wait_closed().await;
                if !authorized(host, tenant, cap) {
                    return Err(CallError::Forbidden);
                }
                let Some(next) = self.connect(tenant) else {
                    return Err(CallError::Unavailable);
                };
                client = next;
            }
            let _permit = match client.admit(allow_isolation).await {
                Ok(permit) => permit,
                Err(client::AdmitError::ClosedAfterReady) if attempt + 1 < max_attempts => {
                    client.wait_closed().await;
                    if !authorized(host, tenant, cap) {
                        return Err(CallError::Forbidden);
                    }
                    continue;
                }
                Err(_) => return Err(CallError::Unavailable),
            };
            if !authorized(host, tenant, cap) {
                return Err(CallError::Forbidden);
            }
            let config = host.settings_get();
            let result = timeout(
                duration,
                client.invoke(client::InvokeRequest {
                    host,
                    principal,
                    journal_caller,
                    cap,
                    kind,
                    config,
                    request: request.clone(),
                }),
            )
            .await;
            if !authorized(host, tenant, cap) {
                return Err(CallError::Forbidden);
            }
            return match result {
                Ok(client::InvokeOutcome::Value { value }) => Ok(value),
                Ok(client::InvokeOutcome::PluginError { error, calls_made }) => {
                    Err(CallError::Guest { error, calls_made })
                }
                Ok(client::InvokeOutcome::NotDispatchedClosed) if attempt + 1 < max_attempts => {
                    drop(_permit);
                    client.wait_closed().await;
                    if !authorized(host, tenant, cap) {
                        return Err(CallError::Forbidden);
                    }
                    continue;
                }
                Ok(_) => Err(CallError::Unavailable),
                Err(_) => {
                    self.stats.record_timeout();
                    Err(CallError::Timeout)
                }
            };
        }
        Err(CallError::Unavailable)
    }

    async fn request(
        self: &Arc<Self>,
        host: &ScopedHostApi,
        cap: &str,
        req: PluginHttpRequest,
    ) -> PluginHttpResponse {
        let denied = || PluginHttpResponse::error(403, "forbidden");
        let unavailable = || PluginHttpResponse::error(503, "plugin worker unavailable");
        if !authorized(host, &req.principal.tenant_id, cap) {
            return denied();
        }
        // At least one digit and a separator per byte in the guest JSON array.
        // Reject impossible sizes before cloning the body or launching a process.
        if req.body.len() >= MAX_GUEST_FRAME_BYTES / 2
            || (!req.body.is_empty()
                && !serde_json::to_vec(&abi::PluginHttpRequest::from(&req))
                    .is_ok_and(|bytes| bytes.len() <= MAX_GUEST_FRAME_BYTES))
        {
            return PluginHttpResponse::error(413, "plugin request too large");
        }
        let Ok(request) = serde_json::to_value(abi::PluginHttpRequest::from(&req)) else {
            return unavailable();
        };
        let journal_caller = host.guest_caller_from_request(&req);
        let allow_retry = req.method == "GET";
        match self
            .call_worker(CallSpec {
                host,
                principal: &req.principal,
                journal_caller: &journal_caller,
                cap,
                kind: 2,
                request,
                allow_retry,
                allow_isolation: false,
            })
            .await
        {
            Ok(value) => serde_json::from_value::<abi::PluginHttpResponse>(value)
                .map(Into::into)
                .unwrap_or_else(|_| unavailable()),
            Err(CallError::Forbidden) => denied(),
            Err(CallError::Timeout) => PluginHttpResponse::error(504, "plugin request timed out"),
            Err(CallError::Guest { error, .. }) if error.code == "permission_denied" => denied(),
            Err(_) => unavailable(),
        }
    }

    async fn close(&self) {
        let slots = self
            .slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .unwrap_or_default();
        let clients: Vec<_> = slots.into_values().filter_map(|s| s.current).collect();
        for client in &clients {
            client.stop();
        }
        futures::future::join_all(clients.iter().map(|client| client.wait_closed())).await;
        self.cache.retire();
    }
}

fn map_callback_error(
    host: &ScopedHostApi,
    cap: &str,
    event_env: Option<&EventEnvelope>,
    err: CallError,
) -> RuntimeError {
    match err {
        CallError::Forbidden => RuntimeError::PermissionDenied {
            plugin: host.plugin_id().to_owned(),
            capability: cap.to_owned(),
            reason: "forbidden".into(),
        },
        CallError::Timeout => RuntimeError::Other("plugin worker timed out".into()),
        CallError::Unavailable => RuntimeError::Other("plugin worker unavailable".into()),
        CallError::Guest { error, calls_made } => match error.code.as_str() {
            "permission_denied" => RuntimeError::PermissionDenied {
                plugin: host.plugin_id().to_owned(),
                capability: cap.to_owned(),
                reason: error.message,
            },
            "conflict" => RuntimeError::Other(
                "conflict: operation identifier reused with different arguments".into(),
            ),
            "tool_rejected" if calls_made == 0 => match event_env {
                Some(env) => host.reject_zero_effect_guest_tool(env, error.message),
                None => RuntimeError::Other(error.message),
            },
            _ => RuntimeError::Other(error.message),
        },
    }
}

#[async_trait]
impl GuestCallbacks for PoolHandle {
    async fn tool(
        &self,
        name: &str,
        args: Value,
        principal: PrincipalContext,
    ) -> RuntimeResult<Value> {
        let cap = format!("event:handle:tools.invoke.{name}");
        let input = json!({
            "tool": name,
            "args": args,
            "ctx": abi::CallContext::from(&principal),
        });
        let allow_retry = self.0.is_read_only_tool(name);
        self.0
            .call_worker(CallSpec {
                host: &self.0.host,
                principal: &principal,
                journal_caller: &JournalCaller::none(),
                cap: &cap,
                kind: 1,
                request: input,
                allow_retry,
                allow_isolation: false,
            })
            .await
            .map_err(|err| map_callback_error(&self.0.host, &cap, None, err))
    }

    async fn event(&self, kind: GuestEventKind, env: EventEnvelope) -> RuntimeResult<Value> {
        let mut principal = guest_principal(&self.0.host, &env);
        let session_tool = !env.caller_superadmin && env.caller_auth_method == "session_tool";
        if session_tool && principal.auth_method != "session_delegate" {
            principal.auth_method = "session_tool".into();
        }
        let journal_caller = self.0.host.journal_caller_from_event(&env);
        let cap = match kind {
            GuestEventKind::Subscribe => format!("event:subscribe:{}", env.topic),
            GuestEventKind::Request => format!("event:handle:{}", env.topic),
            GuestEventKind::Intercept => format!("event:intercept:{}", env.topic),
            GuestEventKind::PurePolicy => {
                return Err(RuntimeError::Other(
                    "pure policy evaluation requires in-process wasm_module".into(),
                ));
            }
        };
        let allow_retry = matches!(kind, GuestEventKind::Request)
            && env
                .topic
                .strip_prefix("tools.invoke.")
                .is_some_and(|name| self.0.is_read_only_tool(name));
        let allow_isolation = self.0.host.manifest().runtime.parallel
            && session_tool
            && (env.topic == "tools.catalog" || env.topic.starts_with("tools.invoke."))
            && env.payload["session_id"].as_str().is_some_and(|sid| {
                !sid.is_empty() && env.user_id.strip_prefix("session:") == Some(sid)
            })
            && self
                .0
                .host
                .manifest()
                .events
                .intercepts
                .iter()
                .any(|i| i.topic == "tools.catalog");
        let request = serde_json::to_value(abi::EventEnvelope::from(env.clone()))
            .map_err(|e| RuntimeError::Other(e.to_string()))?;
        self.0
            .call_worker(CallSpec {
                host: &self.0.host,
                principal: &principal,
                journal_caller: &journal_caller,
                cap: &cap,
                kind: 3,
                request,
                allow_retry,
                allow_isolation,
            })
            .await
            .map_err(|err| map_callback_error(&self.0.host, &cap, Some(&env), err))
    }
}

fn authorized(host: &ScopedHostApi, tenant: &str, cap: &str) -> bool {
    host.require_capability(tenant, cap).is_ok()
        && host
            .manifest()
            .permissions
            .required
            .iter()
            .filter(|p| p.starts_with("event:request:"))
            .all(|p| host.require_capability(tenant, p).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permits_three_restarts_in_a_sliding_window() {
        let mut slot = Slot::default();
        let now = Instant::now();
        for _ in 0..=MAX_RESTARTS {
            assert!(slot.allows_start(now));
            slot.failures.push_back(now);
        }
        assert!(!slot.allows_start(now + RESTART_WINDOW - Duration::from_millis(1)));
        assert!(slot.allows_start(now + RESTART_WINDOW));
        assert!(slot.failures.is_empty());
    }

    #[test]
    fn process_preflight_matches_only_identical_manifest_bytes_and_config() {
        let manifest = PluginManifestV2::new(
            "demo.proc",
            "Demo Proc",
            "1.0.0",
            agistack_runtime::PluginRuntimeKind::WasmModule,
        );
        let bytes = b"\0asm\x01\0\0\0";
        let config = json!({"mode": "fast"});
        let pf = ProcessPreflight::new(Arc::new(MountCache::default()), &manifest, bytes, &config);
        assert!(pf.matches(&manifest, bytes, &config));
        assert!(!pf.matches(&manifest, b"\0asm\x01\0\0\x01", &config));
        assert!(!pf.matches(&manifest, bytes, &json!({"mode": "safe"})));
        let mut changed_manifest = manifest.clone();
        changed_manifest.version = "1.0.1".into();
        assert!(!pf.matches(&changed_manifest, bytes, &config));
    }

    #[tokio::test]
    async fn session_slots_admit_isolated_calls_when_primary_invocations_are_saturated() {
        let (outbound, _rx) =
            mpsc::channel(agistack_plugin_host_protocol::MAX_WORKER_IN_FLIGHT * 3);
        let client = client::Client::new_ready_for_test(outbound);
        let mut parked = Vec::new();
        for _ in 0..MAX_IN_FLIGHT {
            parked.push(client.admit(false).await.unwrap());
        }
        // Non-isolated call blocks when primary slots are saturated, while
        // isolated session_tool call immediately obtains a session slot.
        let non_isolated =
            tokio::time::timeout(Duration::from_millis(30), client.admit(false)).await;
        assert!(non_isolated.is_err(), "expected non-isolated call to wait");
        let isolated = tokio::time::timeout(Duration::from_millis(100), client.admit(true))
            .await
            .expect("isolated call must not deadlock")
            .expect("isolated call must acquire session_slot");
        drop(isolated);
        drop(parked);
    }

    #[tokio::test]
    async fn conflict_error_mapping_matches_in_process_wasm_module() {
        struct Capture(Arc<Mutex<Option<ScopedHostApi>>>);
        #[async_trait]
        impl agistack_runtime::ZeroPrivilegePlugin for Capture {
            fn manifest(&self) -> PluginManifestV2 {
                PluginManifestV2::new(
                    "demo.proc",
                    "Demo Proc",
                    "1.0.0",
                    agistack_runtime::PluginRuntimeKind::Declarative,
                )
            }
            async fn activate(&self, api: &ScopedHostApi) -> RuntimeResult<()> {
                *self.0.lock().unwrap() = Some(api.clone());
                Ok(())
            }
        }
        let kernel = agistack_runtime::HostKernel::new("cloud");
        let slot = Arc::new(Mutex::new(None));
        kernel
            .mount_plugin(Arc::new(Capture(slot.clone())), None, None)
            .await
            .unwrap();
        let host = slot.lock().unwrap().take().unwrap();
        let err = map_callback_error(
            &host,
            "event:handle:tools.invoke.demo",
            None,
            CallError::Guest {
                error: abi::PluginError::new("conflict", "duplicate id"),
                calls_made: 0,
            },
        );
        match err {
            RuntimeError::Other(msg) => assert_eq!(
                msg,
                "conflict: operation identifier reused with different arguments"
            ),
            other => panic!("expected RuntimeError::Other, got {other:?}"),
        }
    }
}
