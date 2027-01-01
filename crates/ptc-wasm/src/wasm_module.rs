//! Compiled wasm32 guest adapter. The host supplies a trusted manifest and
//! caller. Guest bytes can neither select a grant set nor invent a caller.
#[cfg(test)]
mod abi_v1_tests;
pub mod host_cache;
mod host_ops;
mod instance;
mod intervals;
#[cfg(test)]
mod policy_abi_tests;
mod portable;
mod sandbox_fs;
mod session;
mod sse;
#[cfg(test)]
pub(crate) mod tests;
mod worker;
pub use intervals::start_declarative_intervals;
pub(crate) use portable::Program as PortableProgram;
pub(crate) use worker::{configure_process_allocator, ProcessModule};

use std::{sync::Arc, time::Duration};

use agistack_plugin_abi as abi;
use agistack_plugin_host_protocol::{MAX_IN_FLIGHT as MAX_CONCURRENT_GUEST_CALLS, MAX_WASM_BYTES};
use agistack_runtime::journal::JournalCaller;
use agistack_runtime::scoped_api::guest::{bind_guest, GuestCallbacks, GuestEventKind};
use agistack_runtime::{
    route_handler, EffectState, PluginHttpResponse, PluginManifestV2, PrincipalContext,
    RuntimeError, RuntimeResult, ScopedHostApi, ZeroPrivilegePlugin,
};
use async_trait::async_trait;
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use wasmtime::{Error, ExternType, Module, Result};

use host_cache::wasm_module_engine as shared_engine;
use instance::Guest;

// Upper bound covering total async Host RPC waits (e.g. LLM distillation or
// nested tool approval) while active Wasm execution slices remain strictly
// bounded by `WasmModuleLimits::max_wall_ms` (<= 30s).
pub(super) const OUTER_INVOCATION_WALL: Duration = Duration::from_secs(300);

#[derive(Debug)]
pub(super) struct GuestCallError {
    pub(super) code: String,
    pub(super) message: String,
    pub(super) host_calls_made: u32,
}

impl std::fmt::Display for GuestCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "guest error ({})", self.code)
    }
}

impl std::error::Error for GuestCallError {}

pub(super) fn map_guest_event_error(
    host: &ScopedHostApi,
    env: &agistack_runtime::EventEnvelope,
    err: &Error,
) -> RuntimeError {
    if env.topic == "tools.invoke.run_code" && env.source_plugin == "agistack.agent-runtime" {
        if let Some(limit) = err.downcast_ref::<host_ops::PtcLimit>() {
            return RuntimeError::Other(limit.to_string());
        }
    }
    if let Some(g) = err.downcast_ref::<GuestCallError>() {
        return match g.code.as_str() {
            // Only propagate stable error classes, never arbitrary guest text.
            "not_found" => RuntimeError::Other("not found".into()),
            "resource_unavailable" => RuntimeError::Other("plugin resource unavailable".into()),
            "protocol_error" => RuntimeError::Other("protocol error".into()),
            "conflict" => RuntimeError::Other(
                "conflict: operation identifier reused with different arguments".into(),
            ),
            "permission_denied" => RuntimeError::PermissionDenied {
                plugin: host.plugin_id().to_owned(),
                capability: env.topic.clone(),
                reason: g.message.clone(),
            },
            "tool_rejected" if g.host_calls_made == 0 => {
                host.reject_zero_effect_guest_tool(env, g.message.clone())
            }
            _ => RuntimeError::Other("wasm guest event failed".into()),
        };
    }
    RuntimeError::Other("wasm guest event failed".into())
}

const MIB: usize = 1024 * 1024;
const MAX_MEMORY: usize = 256 * MIB;
const MAX_TABLE_ELEMENTS: usize = 65_536;
const IMPORT: &str = "__agistack_host_call";

/// Administratively set ceilings. A manifest may only lower these budgets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WasmModuleLimits {
    pub max_memory_bytes: usize,
    pub max_fuel: u64,
    pub max_wall_ms: u64,
    /// Optional total invocation wall ceiling including async Host RPC waits
    /// (paused from Wasm CPU/epoch accounting). `None` matches `max_wall_ms`.
    pub max_rpc_wait_ms: Option<u64>,
}

const SHARED_MODULE_LRU_CAP: usize = 64;

use instance::shared_module_cache;

impl Default for WasmModuleLimits {
    fn default() -> Self {
        Self {
            max_memory_bytes: 16 * MIB,
            max_fuel: 100_000_000,
            max_wall_ms: 5_000,
            max_rpc_wait_ms: None,
        }
    }
}

impl WasmModuleLimits {
    fn wall(self) -> Duration {
        Duration::from_millis(self.max_wall_ms)
    }

    pub(super) fn outer_wall(self) -> Duration {
        Duration::from_millis(self.max_rpc_wait_ms.unwrap_or(self.max_wall_ms))
    }
}

const MAX_POOLED_GUESTS: usize = 8;

/// Compile once off the request path. Mount through HostKernel::mount_plugin
/// on a Tokio runtime with a timer. Each mount owns a bounded concurrent pool of warm instances.
#[derive(Clone)]
pub struct WasmModuleHost {
    artifact: Option<String>,
    module_digest: String,
    previous: Option<Arc<Self>>,
    module: Module,
    prelinked: Arc<instance::Prelinked>,
    checked_manifest: Arc<std::sync::OnceLock<Box<[u8]>>>,
    manifest: PluginManifestV2,
    limits: WasmModuleLimits,
}

impl WasmModuleHost {
    pub fn compile(bytes: &[u8], expected: PluginManifestV2) -> Result<Self> {
        let limits = Self::requested_limits(&expected);
        Self::compile_with_limits(bytes, expected, limits)
    }

    pub(crate) fn compile_process(
        bytes: &[u8],
        expected: PluginManifestV2,
        engine: &wasmtime::Engine,
    ) -> Result<Self> {
        if !expected.runtime.is_process() {
            return Err(Error::msg("process module required"));
        }
        let limits = Self::requested_limits(&expected);
        Self::compile_on(bytes, expected, limits, engine)
    }

    fn requested_limits(expected: &PluginManifestV2) -> WasmModuleLimits {
        // Default per-call budgets are 16 MiB / 100M fuel / 5s, while manifests may
        // explicitly request up to the host ceiling (256 MiB / 500M fuel / 30s).
        let spec = &expected.runtime.limits;
        let defaults = WasmModuleLimits::default();
        let max_wall_ms = spec.max_wall_ms.unwrap_or(defaults.max_wall_ms);
        let uses_long_rpc = expected.requires_resource_rpc()
            || max_wall_ms >= 20_000
            || expected.permissions.required.iter().any(|cap| {
                matches!(
                    cap.as_str(),
                    "event:request:agent.session.distill"
                        | "event:request:host.ptc.eval"
                        | "event:request:host.memory"
                        | "event:request:host.graph"
                        | "event:request:host.task"
                        | "timer:self"
                ) || cap.starts_with("event:request:llm.")
            });
        WasmModuleLimits {
            max_memory_bytes: spec.max_memory_bytes.unwrap_or(defaults.max_memory_bytes),
            max_fuel: spec.max_fuel.unwrap_or(defaults.max_fuel),
            max_wall_ms,
            max_rpc_wait_ms: uses_long_rpc.then_some(OUTER_INVOCATION_WALL.as_millis() as u64),
        }
    }

    pub fn compile_with_limits(
        bytes: &[u8],
        expected: PluginManifestV2,
        limits: WasmModuleLimits,
    ) -> Result<Self> {
        Self::compile_on(
            bytes,
            expected,
            limits,
            shared_engine().map_err(Error::msg)?,
        )
    }

    fn checked_limits(
        bytes: &[u8],
        expected: &PluginManifestV2,
        mut limits: WasmModuleLimits,
    ) -> Result<WasmModuleLimits> {
        expected.validate().map_err(Error::msg)?;
        if expected.runtime.kind != abi::PluginRuntimeKind::WasmModule {
            return Err(Error::msg("guest requires wasm_module manifest"));
        }
        let spec = &expected.runtime.limits;
        if let Some(fuel) = spec.max_fuel {
            limits.max_fuel = limits.max_fuel.min(fuel);
        }
        if expected.runtime.is_process() {
            limits.max_fuel = limits.max_fuel.min(500_000_000);
        }
        if let Some(ms) = spec.max_wall_ms {
            limits.max_wall_ms = limits.max_wall_ms.min(ms);
        }
        if let Some(bytes) = spec.max_memory_bytes {
            limits.max_memory_bytes = limits.max_memory_bytes.min(bytes);
        }
        let max_outer_ms = OUTER_INVOCATION_WALL.as_millis() as u64;
        if let Some(rpc_ms) = limits.max_rpc_wait_ms {
            if !(limits.max_wall_ms..=max_outer_ms).contains(&rpc_ms) {
                return Err(Error::msg("invalid wasm module rpc wait budget"));
            }
        }
        if !(MIB..=MAX_MEMORY).contains(&limits.max_memory_bytes)
            || !(1..=30_000).contains(&limits.max_wall_ms)
            || limits.max_fuel == 0
            || bytes.len() > MAX_WASM_BYTES
        {
            return Err(Error::msg("invalid wasm module budget or size"));
        }
        Ok(limits)
    }

    fn compile_on(
        bytes: &[u8],
        expected: PluginManifestV2,
        limits: WasmModuleLimits,
        engine: &wasmtime::Engine,
    ) -> Result<Self> {
        let limits = Self::checked_limits(bytes, &expected, limits)?;
        let raw_hash: [u8; 32] = Sha256::digest(bytes).into();
        let use_shared_cache = shared_engine().is_ok_and(|shared| std::ptr::eq(engine, shared));
        let cache_key = (raw_hash, limits);
        let cached = if use_shared_cache {
            shared_module_cache()
                .lock()
                .ok()
                .and_then(|mut lru| lru.get(&cache_key))
        } else {
            None
        };
        let module = match cached {
            Some(module) => module,
            None => {
                let compiled = Module::from_binary(engine, bytes)?;
                if use_shared_cache {
                    if let Ok(mut lru) = shared_module_cache().lock() {
                        lru.insert(cache_key, compiled.clone());
                    }
                }
                compiled
            }
        };
        let service =
            agistack_runtime::scoped_api::service::service_name(&expected).map_err(Error::msg)?;
        if let Some(name) = service {
            if expected.runtime.parallel
                && !matches!(
                    module.get_export(&format!("__agistack_stream_v1_{name}")),
                    Some(ExternType::Func(_))
                )
            {
                return Err(Error::msg("stream policy export missing"));
            }
            if !matches!(
                module.get_export(&format!("__agistack_service_v1_{name}")),
                Some(ExternType::Func(_))
            ) {
                return Err(Error::msg("guest service export missing"));
            }
        } else if expected
            .routes
            .iter()
            .any(|r| r.method.eq_ignore_ascii_case("WS") && !expected.resource_socket(&r.path))
        {
            return Err(Error::msg("WebSocket requires a scoped duplex service"));
        }
        for (i, import) in module.imports().enumerate() {
            if i != 0
                || import.module() != "env"
                || import.name() != IMPORT
                || !matches!(import.ty(), ExternType::Func(_))
            {
                return Err(Error::msg("unexpected wasm guest import"));
            }
        }
        match module.get_export("memory") {
            Some(ExternType::Memory(ty)) if !ty.is_shared() && !ty.is_64() => {}
            _ => return Err(Error::msg("guest requires private wasm32 memory")),
        }
        let prelinked = Arc::new(instance::Prelinked::new(&module)?);
        Ok(Self {
            module,
            prelinked,
            checked_manifest: Arc::new(std::sync::OnceLock::new()),
            artifact: None,
            module_digest: format!("{:x}", Sha256::digest(bytes)),
            previous: None,
            manifest: expected,
            limits,
        })
    }

    fn guest_config(&self, host: &ScopedHostApi) -> Value {
        if matches!(
            agistack_runtime::scoped_api::service::service_name(&self.manifest),
            Ok(None)
        ) {
            host.settings_get()
        } else {
            json!({})
        }
    }

    async fn start(&self, config: Value) -> Result<Guest> {
        tokio::time::timeout(self.limits.wall(), Guest::start(self, config))
            .await
            .map_err(|_| Error::msg("wasm guest activation timed out"))?
    }
}

struct Mount {
    code: WasmModuleHost,
    host: ScopedHostApi,
    pool: Mutex<Vec<Guest>>,
    invoke_slots: tokio::sync::Semaphore,
    session_slots: tokio::sync::Semaphore,
    self_weak: std::sync::OnceLock<std::sync::Weak<Mount>>,
}

impl Mount {
    pub(super) fn policy_host(&self) -> Option<Arc<dyn instance::PinnedPolicyHost>> {
        self.self_weak
            .get()?
            .upgrade()
            .map(|m| m as Arc<dyn instance::PinnedPolicyHost>)
    }

    async fn invoke<T: Serialize + Sync, R: DeserializeOwned>(
        &self,
        principal: PrincipalContext,
        journal_caller: JournalCaller,
        kind: u32,
        request: &T,
    ) -> Result<R> {
        self.invoke_with_slot(principal, journal_caller, kind, request, false, false)
            .await
    }

    async fn invoke_with_slot<T: Serialize + Sync, R: DeserializeOwned>(
        &self,
        principal: PrincipalContext,
        journal_caller: JournalCaller,
        kind: u32,
        request: &T,
        allow_isolation: bool,
        pure_no_imports: bool,
    ) -> Result<R> {
        tokio::time::timeout(self.code.limits.outer_wall(), async {
            // A resource operation can synchronously ask the same guest for
            // policy. Never queue that callback behind its own outer call.
            let permit = if allow_isolation || pure_no_imports {
                self.invoke_slots.try_acquire().ok()
            } else {
                Some(
                    self.invoke_slots
                        .acquire()
                        .await
                        .map_err(|_| Error::msg("guest concurrency pool closed"))?,
                )
            };
            if self.host.effects().state() != EffectState::Active {
                return Err(Error::msg("guest is no longer active"));
            }
            let settings = self.code.guest_config(&self.host);
            // A waiting tool may occupy the invoke pool while its child discovers
            // and invokes tools on the same mount. Never queue the child behind it.
            let Some(_permit) = permit else {
                let _session_permit = self
                    .session_slots
                    .try_acquire()
                    .map_err(|_| Error::msg("session guest busy"))?;
                let mut guest = self.code.start(settings).await?;
                let ctx = instance::LocalImportContext {
                    host: self.host.clone(),
                    principal,
                    journal_caller,
                    policy: self.policy_host(),
                };
                let result = guest.invoke(ctx, pure_no_imports, kind, request).await;
                guest.dispose().await;
                return result;
            };
            // Never reuse another principal's linear memory, and never hold the pool
            // mutex across `guest.invoke(...).await` so concurrent requests run in parallel.
            let mut evicted = Vec::new();
            let reused = {
                let mut pool = self.pool.lock().await;
                let idx = pool
                    .iter()
                    .position(|g| g.reusable(&self.host, &principal, &settings));
                let picked = idx.map(|i| pool.swap_remove(i));
                if picked.is_none() && pool.len() >= MAX_POOLED_GUESTS {
                    if let Some(oldest) = pool.pop() {
                        evicted.push(oldest);
                    }
                }
                picked
            };
            for old in evicted {
                old.dispose().await;
            }
            let mut guest = match reused {
                Some(guest) => guest,
                None => self.code.start(settings).await?,
            };
            let ctx = instance::LocalImportContext {
                host: self.host.clone(),
                principal,
                journal_caller,
                policy: self.policy_host(),
            };
            let value = guest.invoke(ctx, pure_no_imports, kind, request).await?;
            let overflow = if self.host.effects().state() == EffectState::Active {
                let mut pool = self.pool.lock().await;
                if pool.len() < MAX_POOLED_GUESTS {
                    pool.push(guest);
                    None
                } else {
                    Some(guest)
                }
            } else {
                Some(guest)
            };
            if let Some(extra) = overflow {
                extra.dispose().await;
            }
            Ok(value)
        })
        .await
        .map_err(|_| Error::msg("wasm guest call timed out"))?
    }
}

#[async_trait]
impl ZeroPrivilegePlugin for WasmModuleHost {
    fn package_artifact(&self) -> Option<&str> {
        Some(self.artifact.as_deref().unwrap_or(&self.module_digest))
    }
    fn manifest(&self) -> PluginManifestV2 {
        self.manifest.clone()
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        let mut binding = self.manifest.clone();
        binding.id = host.plugin_id().to_owned();
        if host.package_id() != self.manifest.id || host.manifest() != &binding {
            return Err(RuntimeError::Other("unexpected host binding".into()));
        }
        let guest = self
            .start(self.guest_config(host))
            .await
            .map_err(|e| RuntimeError::Other(format!("wasm guest activation failed: {e}")))?;
        if let Some(old) = &self.previous {
            old.start(old.guest_config(host))
                .await
                .map_err(|_| RuntimeError::Other("previous guest unavailable".into()))?
                .dispose()
                .await;
        }
        // Always preflight the ABI, embedded manifest and activation without host
        // calls. Tool-only mounts keep no guest until an authorized invocation.
        let pool = if self.manifest.runtime.is_on_tool() {
            guest.dispose().await;
            Vec::new()
        } else {
            vec![guest]
        };
        let mount = Arc::new(Mount {
            code: self.clone(),
            host: host.clone(),
            pool: Mutex::new(pool),
            invoke_slots: tokio::sync::Semaphore::new(MAX_CONCURRENT_GUEST_CALLS),
            session_slots: tokio::sync::Semaphore::new(MAX_CONCURRENT_GUEST_CALLS),
            self_weak: std::sync::OnceLock::new(),
        });
        let _ = mount.self_weak.set(Arc::downgrade(&mount));
        let retired = mount.clone();
        host.on_dispose_async(move || async move {
            let drained: Vec<Guest> = {
                let mut pool = retired.pool.lock().await;
                std::mem::take(&mut *pool)
            };
            for guest in drained {
                guest.dispose().await;
            }
        });
        if agistack_runtime::scoped_api::service::service_name(&self.manifest)?.is_some() {
            return host.activate_guest_service(mount).await;
        }
        for projection in &self.manifest.projections {
            let code = self.clone();
            let projection_id = projection.id.clone();
            host.register_projection(&projection.id, move |state, event| {
                use futures::FutureExt;
                let input = abi::ProjectionFoldInput {
                    projection_id: projection_id.clone(),
                    state,
                    event: event.clone(),
                };
                // No imports may suspend a deterministic synchronous fold.
                // Wasmtime's fuel, epoch deadline and memory limits still apply.
                Guest::fold(&code, &input)
                    .now_or_never()
                    .and_then(Result::ok)
                    .ok_or_else(|| RuntimeError::Other("wasm projection failed".into()))
            })?;
        }
        for route in &self.manifest.routes {
            if route.method.eq_ignore_ascii_case("WS") {
                if self.manifest.resource_socket(&route.path) {
                    continue;
                }
                return Err(RuntimeError::Other("guest requires an HTTP route".into()));
            }
            let instance = mount.clone();
            if route.response_mode == abi::RouteResponseMode::SseStream
                && self.manifest.delivery.is_some()
            {
                let permission = route.permission.clone();
                host.routes_register(
                    &route.method,
                    &route.path,
                    route_handler(move |req| sse::open(instance.clone(), req, permission.clone())),
                )?;
                continue;
            }
            host.routes_register(
                &route.method,
                &route.path,
                route_handler(move |req| {
                    let instance = instance.clone();
                    async move {
                        let request = instance.host.guest_resource_request(&req);
                        if agistack_runtime::session_module(&instance.code.manifest) {
                            return instance.session_route(req.principal, &request).await;
                        }
                        let journal_caller = instance.host.guest_caller_from_request(&req);
                        let complete = instance.host.resource_response(&journal_caller);
                        match instance
                            .invoke::<_, abi::PluginHttpResponse>(
                                req.principal,
                                journal_caller,
                                2,
                                &request,
                            )
                            .await
                        {
                            Ok(response) => complete(response),
                            Err(err)
                                if err
                                    .downcast_ref::<GuestCallError>()
                                    .is_some_and(|g| g.code == "permission_denied") =>
                            {
                                PluginHttpResponse::error(403, "forbidden")
                            }
                            Err(_) => PluginHttpResponse::error(503, "wasm guest unavailable"),
                        }
                    }
                }),
            )?;
        }
        bind_guest(host, mount)?;
        start_declarative_intervals(host);
        Ok(())
    }
}

#[async_trait]
impl instance::PinnedPolicyHost for Mount {
    fn current_artifact(&self) -> Option<&str> {
        self.code.artifact.as_deref()
    }

    fn previous_artifact(&self) -> Option<&str> {
        self.code
            .previous
            .as_deref()
            .and_then(|p| p.artifact.as_deref())
    }

    async fn eval_pinned_policy(
        &self,
        principal: PrincipalContext,
        artifact: &str,
        op: &str,
        input: Value,
    ) -> RuntimeResult<Value> {
        <Self as agistack_runtime::scoped_api::service::GuestServiceGate>::pinned_policy(
            self, principal, artifact, op, input,
        )
        .await
    }
}

#[async_trait]
impl agistack_runtime::scoped_api::service::GuestServiceGate for Mount {
    fn artifact(&self) -> Option<&str> {
        Some(
            self.code
                .artifact
                .as_deref()
                .unwrap_or(&self.code.module_digest),
        )
    }

    async fn pinned_policy(
        &self,
        principal: PrincipalContext,
        artifact: &str,
        op: &str,
        input: Value,
    ) -> RuntimeResult<Value> {
        let code = if self.artifact() == Some(artifact) {
            &self.code
        } else {
            self.code
                .previous
                .as_deref()
                .filter(|code| code.artifact.as_deref() == Some(artifact))
                .ok_or_else(|| RuntimeError::Other("bound policy unavailable".into()))?
        };
        let _permit = self
            .session_slots
            .try_acquire()
            .map_err(|_| RuntimeError::Other("policy busy".into()))?;
        let event = agistack_runtime::EventEnvelope::new(op, "host", &principal, input);
        let request = abi::EventEnvelope::from(event);
        let invoke = async {
            let mut guest = code.start(code.guest_config(&self.host)).await?;
            let ctx = instance::LocalImportContext {
                host: self.host.clone(),
                principal,
                journal_caller: JournalCaller::none(),
                policy: None,
            };
            let output: Value = guest.invoke(ctx, true, 3, &request).await?;
            guest.dispose().await;
            Result::<Value>::Ok(output)
        };
        tokio::time::timeout(code.limits.wall(), invoke)
            .await
            .map_err(|_| RuntimeError::Other("bound policy timed out".into()))?
            .map_err(|_| RuntimeError::Other("bound policy failed".into()))
    }
    async fn policy(
        &self,
        principal: PrincipalContext,
        op: &str,
        input: Value,
    ) -> RuntimeResult<Value> {
        let event = agistack_runtime::EventEnvelope::new(op, "host", &principal, input);
        self.invoke_with_slot(
            principal,
            JournalCaller::none(),
            3,
            &abi::EventEnvelope::from(event),
            false,
            true,
        )
        .await
        .map_err(|_| RuntimeError::Other("stream policy invocation failed".into()))
    }

    async fn select(&self, principal: PrincipalContext, op: &str) -> RuntimeResult<String> {
        self.invoke(principal, JournalCaller::none(), 5, &op)
            .await
            .map_err(|_| RuntimeError::Other("guest operation unavailable".into()))
    }
}

#[async_trait]
impl GuestCallbacks for Mount {
    async fn tool(
        &self,
        name: &str,
        args: Value,
        principal: PrincipalContext,
    ) -> RuntimeResult<Value> {
        let input = json!({"tool": name, "args": args, "ctx": abi::CallContext::from(&principal)});
        self.invoke(principal, JournalCaller::none(), 1, &input)
            .await
            .map_err(|err| {
                if let Some(g) = err.downcast_ref::<GuestCallError>() {
                    if g.code == "permission_denied" {
                        return RuntimeError::PermissionDenied {
                            plugin: self.host.plugin_id().to_owned(),
                            capability: name.to_owned(),
                            reason: g.message.clone(),
                        };
                    }
                }
                RuntimeError::Other("wasm guest tool failed".into())
            })
    }

    async fn event(
        &self,
        kind: GuestEventKind,
        env: agistack_runtime::EventEnvelope,
    ) -> RuntimeResult<Value> {
        let mut principal = agistack_runtime::scoped_api::guest::guest_principal(&self.host, &env);
        let session_tool = !env.caller_superadmin && env.caller_auth_method == "session_tool";
        if session_tool && principal.auth_method != "session_delegate" {
            principal.auth_method = "session_tool".into();
        }
        let pure_no_imports = kind == GuestEventKind::PurePolicy;
        let journal_caller = if pure_no_imports {
            JournalCaller::none()
        } else {
            self.host.journal_caller_from_event(&env)
        };
        let abi_env = self.host.guest_resource_event(kind, env.clone());
        let is_session_mod = agistack_runtime::session_module(&self.code.manifest);
        if !pure_no_imports && is_session_mod {
            let sid = env.payload["session_id"].as_str().or_else(|| {
                if session_tool {
                    env.user_id.strip_prefix("session:")
                } else {
                    None
                }
            });
            if let Some(sid) = sid.map(str::to_owned) {
                if session_tool && env.user_id != format!("session:{sid}") {
                    return Err(RuntimeError::Other("session tool mismatch".into()));
                }
                return self
                    .session_call(principal, journal_caller, &sid, 3, &abi_env, Some(&env))
                    .await;
            }
        }
        let allow_isolation = !pure_no_imports
            && self.code.manifest.runtime.parallel
            && !is_session_mod
            && session_tool
            && (env.topic == "tools.catalog" || env.topic.starts_with("tools.invoke."))
            && env.payload["session_id"].as_str().is_some_and(|sid| {
                !sid.is_empty() && env.user_id.strip_prefix("session:") == Some(sid)
            })
            && self
                .code
                .manifest
                .events
                .intercepts
                .iter()
                .any(|i| i.topic == "tools.catalog");
        self.invoke_with_slot(
            principal,
            journal_caller,
            3,
            &abi_env,
            allow_isolation,
            pure_no_imports,
        )
        .await
        .map_err(|e| map_guest_event_error(&self.host, &env, &e))
    }
}
