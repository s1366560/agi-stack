//! ABI v1. Nothing from the QuickJS WASI linker is available to these guests.
use super::host_ops::dispatch_host_op;
pub(super) use super::host_ops::process_call;
use super::*;
use crate::process::{Callbacks, MAX_GUEST_FRAME_BYTES as FRAME, MAX_HOST_CALLS};
use crate::ptc::EPOCH_TICK_MS;
use agistack_runtime::journal::JournalCaller;
use std::sync::OnceLock;
use std::time::Instant;
use wasmtime::{
    AsContextMut, Caller, Linker, Memory, Store, StoreLimits, StoreLimitsBuilder, TypedFunc,
};

pub(super) const HOST_REQUEST: usize = MIB / 4;

type ModuleCacheKey = ([u8; 32], WasmModuleLimits);

pub(super) struct SharedModuleLru {
    pub(super) entries: std::collections::VecDeque<(ModuleCacheKey, Module)>,
}

impl SharedModuleLru {
    pub(super) fn new() -> Self {
        Self {
            entries: std::collections::VecDeque::with_capacity(SHARED_MODULE_LRU_CAP),
        }
    }

    pub(super) fn get(&mut self, key: &ModuleCacheKey) -> Option<Module> {
        let pos = self.entries.iter().position(|(k, _)| k == key)?;
        let entry = self.entries.remove(pos)?;
        let module = entry.1.clone();
        self.entries.push_back(entry);
        Some(module)
    }

    pub(super) fn insert(&mut self, key: ModuleCacheKey, module: Module) {
        if let Some(pos) = self.entries.iter().position(|(k, _)| k == &key) {
            self.entries.remove(pos);
        } else if self.entries.len() >= SHARED_MODULE_LRU_CAP {
            self.entries.pop_front();
        }
        self.entries.push_back((key, module));
    }
}

pub(super) fn shared_module_cache() -> &'static std::sync::Mutex<SharedModuleLru> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<SharedModuleLru>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(SharedModuleLru::new()))
}

#[async_trait]
pub(super) trait PinnedPolicyHost: Send + Sync {
    fn current_artifact(&self) -> Option<&str>;
    fn previous_artifact(&self) -> Option<&str>;
    async fn eval_pinned_policy(
        &self,
        principal: PrincipalContext,
        artifact: &str,
        op: &str,
        input: Value,
    ) -> RuntimeResult<Value>;
}

pub(super) struct LocalImportContext {
    pub(super) host: ScopedHostApi,
    pub(super) principal: PrincipalContext,
    pub(super) journal_caller: JournalCaller,
    pub(super) policy: Option<Arc<dyn PinnedPolicyHost>>,
}

enum ImportTarget {
    Local(Box<LocalImportContext>),
    Process(Callbacks),
}

struct State {
    limits: StoreLimits,
    caller: Option<ImportTarget>,
    calls_left: u32,
    host_calls_made: u32,
    guest_budget: Duration,
    slice_started: Instant,
}

fn deadline_ticks(budget: Duration) -> u64 {
    (budget.as_millis() as u64).max(1).div_ceil(EPOCH_TICK_MS)
}

// Waiting for a model can require several minutes of credential checks
// and fenced journal renewals. Raise only the callback count, never the
// wall, fuel or memory budget. Process RPC has its own fixed wire limit.
pub(super) fn call_limit(local_worker: Option<(&str, &str, bool)>) -> u32 {
    match local_worker {
        Some((owner, source, true)) if !owner.is_empty() && owner == source => 2048,
        _ => MAX_HOST_CALLS,
    }
}

#[test]
fn only_a_live_worker_can_extend_its_own_callback_budget() {
    assert_eq!(call_limit(None), MAX_HOST_CALLS);
    assert_eq!(call_limit(Some(("demo", "demo", false))), MAX_HOST_CALLS);
    assert_eq!(call_limit(Some(("demo", "other", true))), MAX_HOST_CALLS);
    assert_eq!(call_limit(Some(("", "", true))), MAX_HOST_CALLS);
    assert_eq!(call_limit(Some(("demo", "demo", true))), 2048);
}

fn reset(store: &mut Store<State>, limits: WasmModuleLimits) -> Result<()> {
    store.set_fuel(limits.max_fuel)?;
    let budget = limits.wall();
    store.set_epoch_deadline(deadline_ticks(budget));
    let data = store.data_mut();
    data.calls_left = MAX_HOST_CALLS;
    data.host_calls_made = 0;
    data.guest_budget = budget;
    data.slice_started = Instant::now();
    Ok(())
}

struct Buffer(Vec<u8>);
impl std::io::Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > FRAME - self.0.len() {
            return Err(std::io::Error::other("guest frame too large"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn encode(value: &impl Serialize) -> Result<Vec<u8>> {
    let mut bytes = Buffer(Vec::new());
    serde_json::to_writer(&mut bytes, value)
        .map_err(|_| Error::msg("cannot encode guest frame"))?;
    Ok(bytes.0)
}

pub(super) fn slice(memory: &[u8], ptr: u32, len: u32, limit: usize) -> Result<&[u8]> {
    if ptr == 0 || len == 0 || len as usize > limit {
        return Err(Error::msg("invalid guest buffer"));
    }
    let end = ptr
        .checked_add(len)
        .ok_or_else(|| Error::msg("guest pointer overflow"))?;
    memory
        .get(ptr as usize..end as usize)
        .ok_or_else(|| Error::msg("guest buffer out of bounds"))
}

pub(super) fn truncate_utf8(mut msg: String, limit: usize) -> String {
    if msg.len() > limit {
        let mut end = limit;
        while end > 0 && !msg.is_char_boundary(end) {
            end -= 1;
        }
        msg.truncate(end);
    }
    msg
}

pub(super) fn map_host_err(code: &str, err: agistack_runtime::RuntimeError) -> abi::PluginError {
    let (err_code, msg) = match err {
        agistack_runtime::RuntimeError::PermissionDenied { .. } => {
            ("permission_denied", err.to_string())
        }
        agistack_runtime::RuntimeError::Other(inner) => (code, inner),
        other => (code, other.to_string()),
    };
    abi::PluginError::new(err_code, truncate_utf8(msg, 512))
}

async fn host_call(
    mut caller: Caller<'_, State>,
    (op, op_len, ptr, len): (u32, u32, u32, u32),
) -> Result<u64> {
    // Detach authority before calling any guest allocator. Neither recursive
    // imports nor startup/disposal may act on behalf of a prior caller.
    let mut target = caller
        .data_mut()
        .caller
        .take()
        .ok_or_else(|| Error::msg("missing wasm guest caller"))?;
    let remaining = {
        let data = caller.data_mut();
        data.calls_left = data
            .calls_left
            .checked_sub(1)
            .ok_or_else(|| Error::msg("guest host-call budget exhausted"))?;
        data.host_calls_made = data.host_calls_made.saturating_add(1);
        let remaining = data
            .guest_budget
            .saturating_sub(data.slice_started.elapsed());
        if remaining.is_zero() {
            return Err(Error::msg("wasm guest wall budget exhausted"));
        }
        data.guest_budget = remaining;
        remaining
    };
    let memory = caller
        .get_export("memory")
        .and_then(|e| e.into_memory())
        .ok_or_else(|| Error::msg("missing guest memory"))?;
    let (op_bytes, raw_bytes) = {
        let data = memory.data(&caller);
        (
            slice(data, op, op_len, 64)?.to_vec(),
            slice(data, ptr, len, HOST_REQUEST)?.to_vec(),
        )
    };
    // Pause guest epoch interruption while suspended inside an async Host RPC
    // (such as LLM distillation or nested tool approval) so Host wait time is
    // not charged against the 5s-30s Wasm execution wall budget.
    caller.as_context_mut().set_epoch_deadline(u64::MAX / 2);
    let reply = match &mut target {
        ImportTarget::Local(ctx) => Box::pin(dispatch_host_op(&op_bytes, &raw_bytes, ctx)).await?,
        ImportTarget::Process(callbacks) => {
            Box::pin(callbacks.request(process_call(&op_bytes, &raw_bytes)?)).await?
        }
    };
    caller
        .as_context_mut()
        .set_epoch_deadline(deadline_ticks(remaining));
    caller.data_mut().slice_started = Instant::now();
    let bytes = encode(&reply)?;
    let size = bytes.len() as u32;
    let alloc = caller
        .get_export("__agistack_alloc")
        .and_then(|e| e.into_func())
        .ok_or_else(|| Error::msg("missing guest allocator"))?
        .typed::<u32, u32>(&caller)?;
    let out = alloc.call_async(&mut caller, size).await?;
    slice(memory.data(&caller), out, size, FRAME)?;
    memory.write(&mut caller, out as usize, &bytes)?;
    caller.data_mut().caller = Some(target);
    Ok((u64::from(out) << 32) | u64::from(size))
}

/// The only allowed import is an unbound trampoline. Its authorization
/// context is installed into the private store only for one invocation.
pub(super) struct Prelinked(wasmtime::InstancePre<State>);

impl Prelinked {
    pub(super) fn new(module: &Module) -> Result<Self> {
        let mut linker = Linker::<State>::new(module.engine());
        linker.func_wrap_async("env", IMPORT, |caller, params| {
            Box::new(host_call(caller, params))
        })?;
        Ok(Self(linker.instantiate_pre(module)?))
    }
}

fn normalize_expected_manifest(expected: &PluginManifestV2) -> PluginManifestV2 {
    let mut source = expected.clone();
    if let Some(helper) = source.runtime.desktop_helper.as_mut() {
        helper.program_variants.clear();
    }
    if let Some(companion) = source.ui.native_companion.as_mut() {
        // `program_variants` is generated by `plugin pack` after `plugin.wasm` is compiled;
        // guest binaries always embed the source manifest with empty `program_variants`.
        companion.program_variants.clear();
    }
    source
}

pub(super) fn check_manifest(
    bytes: &[u8],
    expected: &PluginManifestV2,
    checked: Option<&OnceLock<Box<[u8]>>>,
) -> Result<()> {
    if checked
        .and_then(OnceLock::get)
        .is_some_and(|old| old.as_ref() == bytes)
    {
        return Ok(());
    }
    let actual: PluginManifestV2 =
        serde_json::from_slice(bytes).map_err(|_| Error::msg("invalid guest response"))?;
    let expected_source = normalize_expected_manifest(expected);
    if actual != expected_source {
        return Err(Error::msg("wasm guest manifest mismatch"));
    }
    if let Some(checked) = checked {
        checked.get_or_init(|| bytes.into());
    }
    Ok(())
}

pub(super) struct Guest {
    store: Store<State>,
    memory: Memory,
    alloc: TypedFunc<u32, u32>,
    free: TypedFunc<(u32, u32), ()>,
    invoke: TypedFunc<(u32, u32, u32), u64>,
    dispose: TypedFunc<(), ()>,
    limits: WasmModuleLimits,
    config: Value,
    previous: Option<PrincipalContext>,
    execution: Option<agistack_runtime::event_bus::ExecutionIdentity>,
}

impl Guest {
    pub(super) async fn start(code: &WasmModuleHost, config: Value) -> Result<Self> {
        Self::start_prelinked(code, config, &code.prelinked, Some(&code.checked_manifest)).await
    }

    pub(super) async fn start_prelinked(
        code: &WasmModuleHost,
        config: Value,
        linked: &Prelinked,
        checked_manifest: Option<&OnceLock<Box<[u8]>>>,
    ) -> Result<Self> {
        let _epoch_guard = super::host_cache::WasmEpochGuard::acquire();
        let mut store = Store::new(
            linked.0.module().engine(),
            State {
                limits: StoreLimitsBuilder::new()
                    .instances(1)
                    .memories(1)
                    .tables(1)
                    .table_elements(MAX_TABLE_ELEMENTS)
                    .memory_size(code.limits.max_memory_bytes)
                    .trap_on_grow_failure(true)
                    .build(),
                caller: None,
                calls_left: 0,
                host_calls_made: 0,
                guest_budget: code.limits.wall(),
                slice_started: Instant::now(),
            },
        );
        store.limiter(|state| &mut state.limits);
        if code.manifest.runtime.is_process() {
            // Yield CPU-bound guest code to observe cancellation as well as the
            // existing hard epoch deadline, fuel and memory limits.
            store.fuel_async_yield_interval(Some(1_000_000))?;
        }
        reset(&mut store, code.limits)?;
        let instance = linked.0.instantiate_async(&mut store).await?;
        let version = instance.get_typed_func::<(), u32>(&mut store, "__agistack_abi_version")?;
        if version.call_async(&mut store, ()).await? != 1 {
            return Err(Error::msg("unsupported wasm guest ABI"));
        }
        let manifest = instance.get_typed_func::<(), u64>(&mut store, "__agistack_manifest")?;
        let activate =
            instance.get_typed_func::<(u32, u32), u64>(&mut store, "__agistack_activate")?;
        let mut guest = Self {
            memory: instance
                .get_memory(&mut store, "memory")
                .ok_or_else(|| Error::msg("missing memory"))?,
            alloc: instance.get_typed_func(&mut store, "__agistack_alloc")?,
            free: instance.get_typed_func(&mut store, "__agistack_dealloc")?,
            invoke: instance.get_typed_func(&mut store, "__agistack_invoke")?,
            dispose: instance.get_typed_func(&mut store, "__agistack_dispose")?,
            store,
            limits: code.limits,
            config,
            previous: None,
            execution: None,
        };
        // Always run the export and check its buffer. Only byte-for-byte
        // matches with a validated output can skip parsing on this worker.
        let packed = manifest.call_async(&mut guest.store, ()).await?;
        guest
            .read_with(packed, None, |bytes| {
                check_manifest(bytes, &code.manifest, checked_manifest)
            })
            .await?;
        let input = guest.write(encode(&guest.config)?).await?;
        let packed = activate.call_async(&mut guest.store, input).await?;
        guest
            .read::<std::result::Result<(), abi::PluginError>>(packed, Some(input))
            .await?
            .map_err(|_| Error::msg("guest rejected activation"))?;
        Ok(guest)
    }

    pub(super) fn reusable(
        &self,
        host: &ScopedHostApi,
        principal: &PrincipalContext,
        config: &Value,
    ) -> bool {
        // Multiple users share the model adapter's system principal. Never let
        // its linear memory carry dialog content between distinct admissions.
        self.previous.as_ref().is_none_or(|last| {
            last == principal
                && (!host.has_stream_policy()
                    || self
                        .execution
                        .as_ref()
                        .is_some_and(|owner| host.same_execution(owner)))
        }) && self.config == *config
    }

    async fn write(&mut self, bytes: Vec<u8>) -> Result<(u32, u32)> {
        let len = bytes.len() as u32;
        let ptr = self.alloc.call_async(&mut self.store, len).await?;
        slice(self.memory.data(&self.store), ptr, len, FRAME)?;
        self.memory.write(&mut self.store, ptr as usize, &bytes)?;
        Ok((ptr, len))
    }

    async fn read<T: DeserializeOwned>(
        &mut self,
        packed: u64,
        input: Option<(u32, u32)>,
    ) -> Result<T> {
        self.read_with(packed, input, |bytes| {
            serde_json::from_slice(bytes).map_err(|_| Error::msg("invalid guest response"))
        })
        .await
    }

    async fn read_with<T>(
        &mut self,
        packed: u64,
        input: Option<(u32, u32)>,
        decode: impl FnOnce(&[u8]) -> Result<T>,
    ) -> Result<T> {
        let output = ((packed >> 32) as u32, packed as u32);
        let bytes = slice(self.memory.data(&self.store), output.0, output.1, FRAME)?;
        let decoded = decode(bytes);
        if let Some((ptr, len)) = input {
            if ptr < output.0 + output.1 && output.0 < ptr + len {
                return Err(Error::msg("overlapping guest buffers"));
            }
            self.free.call_async(&mut self.store, (ptr, len)).await?;
        }
        self.free.call_async(&mut self.store, output).await?;
        decoded
    }

    /// Folds are pure. A fresh store has no previous principal, settings,
    /// mutable guest state or caller capable of making host imports.
    pub(super) async fn fold(
        code: &WasmModuleHost,
        input: &abi::ProjectionFoldInput,
    ) -> Result<Value> {
        let _epoch_guard = super::host_cache::WasmEpochGuard::acquire();
        let mut guest = Self::start(code, json!({})).await?;
        let out = async {
            let (ptr, len) = guest.write(encode(input)?).await?;
            let result = guest
                .invoke
                .call_async(&mut guest.store, (4, ptr, len))
                .await?;
            guest
                .read::<std::result::Result<Value, abi::PluginError>>(result, Some((ptr, len)))
                .await?
                .map_err(|_| Error::msg("guest fold failed"))
        }
        .await;
        guest.dispose().await;
        out
    }

    pub(super) async fn invoke<T: Serialize + Sync, R: DeserializeOwned>(
        &mut self,
        ctx: LocalImportContext,
        pure_no_imports: bool,
        kind: u32,
        request: &T,
    ) -> Result<R> {
        self.previous = Some(ctx.principal.clone());
        if ctx.host.has_stream_policy() {
            self.execution = ctx.host.execution_identity();
        }
        // Policy calls operate only on adapter-supplied data. No pure policy
        // or service guest receives a host import, even if it exports an event ABI.
        let caller = (!pure_no_imports
            && kind != 5
            && !agistack_runtime::scoped_api::service::stream_service(ctx.host.manifest()))
        .then(|| ImportTarget::Local(Box::new(ctx)));
        self.invoke_with(caller, kind, request).await
    }

    pub(super) async fn process_invoke(
        &mut self,
        kind: u32,
        callbacks: Callbacks,
        request: &Value,
    ) -> Result<Value> {
        self.invoke_with(Some(ImportTarget::Process(callbacks)), kind, request)
            .await
    }

    async fn invoke_with<T: Serialize + Sync, R: DeserializeOwned>(
        &mut self,
        caller: Option<ImportTarget>,
        kind: u32,
        request: &T,
    ) -> Result<R> {
        let _epoch_guard = super::host_cache::WasmEpochGuard::acquire();
        reset(&mut self.store, self.limits)?;
        let (ptr, len) = self.write(encode(request)?).await?;
        if let Some(ImportTarget::Local(ctx)) = &caller {
            if let agistack_runtime::ResourceOrigin::Event(env) =
                ctx.journal_caller.resource_origin()
            {
                self.store.data_mut().calls_left = call_limit(Some((
                    ctx.host.plugin_id(),
                    &env.source_plugin,
                    ctx.host.has_journal_worker(),
                )));
            }
        }
        self.store.data_mut().caller = caller;
        let result = self
            .invoke
            .call_async(&mut self.store, (kind, ptr, len))
            .await;
        self.store.data_mut().caller = None;
        let host_calls_made = self.store.data().host_calls_made;
        self.read::<std::result::Result<R, abi::PluginError>>(result?, Some((ptr, len)))
            .await?
            .map_err(|err| {
                Error::new(super::GuestCallError {
                    code: err.code,
                    message: truncate_utf8(err.message, 512),
                    host_calls_made,
                })
            })
    }

    pub(super) async fn dispose(mut self) {
        let _epoch_guard = super::host_cache::WasmEpochGuard::acquire();
        if reset(&mut self.store, self.limits).is_ok() {
            let _ = self.dispose.call_async(&mut self.store, ()).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_cache_keeps_only_a_validated_output_and_checks_any_changed_bytes() {
        let manifest = crate::process::tests::manifest();
        let mut wrong = manifest.clone();
        wrong.id = "test.different".into();
        let wrong = serde_json::to_vec(&wrong).unwrap();
        let compact = serde_json::to_vec(&manifest).unwrap();
        let pretty = serde_json::to_vec_pretty(&manifest).unwrap();
        let checked = OnceLock::new();
        let verify = |bytes: &[u8]| check_manifest(bytes, &manifest, Some(&checked));
        assert!(verify(&wrong).is_err());
        assert!(checked.get().is_none());
        verify(&compact).unwrap();
        verify(&compact).unwrap();
        verify(&pretty).unwrap();
        assert!(verify(&wrong).is_err());
        assert!(verify(b"not JSON").is_err());
        assert_eq!(checked.get().unwrap().as_ref(), compact.as_slice());
    }
}
