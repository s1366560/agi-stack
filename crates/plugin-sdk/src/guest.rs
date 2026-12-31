//! Linear memory ABI for standalone plugins. Input and output buffers belong to
//! the host, except for a host-call reply, which is consumed by the guest.
//! An encoded result is (pointer << 32) | length. Zero signals allocation failure.

mod memory;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::future::Future;

use agistack_plugin_abi::{PluginError, ProjectionFoldInput, ToolInput};
use futures::FutureExt;
use serde_json::Value;

use crate::AgiStackPlugin;
#[doc(hidden)]
pub use memory::{allocate, deallocate};

#[derive(Clone)]
pub struct GuestHostApi {
    settings: Value,
    activated: bool,
}

impl GuestHostApi {
    pub fn settings_get(&self) -> Value {
        self.settings.clone()
    }

    fn require_active(&self) -> Result<(), PluginError> {
        if !self.activated {
            return Err(PluginError::new(
                "missing_caller",
                "host call requires an active invocation caller",
            ));
        }
        Ok(())
    }

    pub async fn events_request(&self, topic: &str, payload: Value) -> Result<Value, PluginError> {
        self.require_active()?;
        // Caller identity belongs to the current invocation in the host.
        let request = serde_json::json!({"topic": topic, "payload": payload});
        host_call("events_request", request)
    }

    pub async fn events_request_bound(
        &self,
        target: &str,
        topic: &str,
        payload: Value,
    ) -> Result<(String, Value), PluginError> {
        self.require_active()?;
        let reply = host_call(
            "events_request_bound",
            serde_json::json!({"target_plugin_id":target,"topic":topic,"payload":payload}),
        )?;
        serde_json::from_value(reply)
            .map_err(|_| PluginError::new("binding", "invalid bound response"))
    }

    /// Resolve a declared capability in this execution and return its provider's
    /// host-stamped activation ID alongside the reply.
    pub async fn events_request_capability_bound(
        &self,
        capability: &str,
        topic: &str,
        payload: Value,
    ) -> Result<(String, Value), PluginError> {
        self.require_active()?;
        let reply = host_call(
            "events_request_capability_bound",
            serde_json::json!({"capability":capability,"topic":topic,"payload":payload}),
        )?;
        serde_json::from_value(reply)
            .map_err(|_| PluginError::new("binding", "invalid bound response"))
    }

    pub async fn events_request_to(
        &self,
        target_plugin_id: &str,
        topic: &str,
        payload: Value,
    ) -> Result<Value, PluginError> {
        self.require_active()?;
        let request = serde_json::json!({
            "target_plugin_id": target_plugin_id,
            "topic": topic,
            "payload": payload,
        });
        host_call("events_request_to", request)
    }

    pub async fn events_publish(&self, topic: &str, payload: Value) -> Result<(), PluginError> {
        self.require_active()?;
        let request = serde_json::json!({"topic": topic, "payload": payload});
        host_call("events_publish", request)?;
        Ok(())
    }

    pub async fn storage_get(&self, key: &str) -> Result<Option<Value>, PluginError> {
        self.require_active()?;
        let reply = host_call("storage_get", serde_json::json!({"key": key}))?;
        let found = reply.get("found").and_then(Value::as_bool).unwrap_or(false);
        if found {
            Ok(Some(reply.get("value").cloned().unwrap_or(Value::Null)))
        } else {
            Ok(None)
        }
    }

    pub async fn storage_append_once(
        &self,
        prefix: &str,
        item: &str,
        value: Value,
    ) -> Result<Value, PluginError> {
        self.require_active()?;
        host_call(
            "storage_append_once",
            serde_json::json!({"prefix":prefix,"item":item,"value":value}),
        )
    }

    pub async fn storage_set(&self, key: &str, value: Value) -> Result<(), PluginError> {
        self.require_active()?;
        host_call(
            "storage_set",
            serde_json::json!({"key": key, "value": value}),
        )?;
        Ok(())
    }

    pub async fn storage_delete(&self, key: &str) -> Result<bool, PluginError> {
        self.require_active()?;
        let reply = host_call("storage_delete", serde_json::json!({"key": key}))?;
        Ok(reply.as_bool().unwrap_or(false))
    }

    /// Deletes up to 32 keys from this plugin's own tenant storage.
    /// A retry after partial completion is safe.
    pub async fn storage_delete_many(&self, keys: &[String]) -> Result<(), PluginError> {
        self.require_active()?;
        host_call("storage_delete_many", serde_json::json!(keys))?;
        Ok(())
    }

    pub async fn storage_list(&self, prefix: &str) -> Result<Vec<String>, PluginError> {
        self.require_active()?;
        let reply = host_call("storage_list", serde_json::json!({"prefix": prefix}))?;
        serde_json::from_value(reply)
            .map_err(|_| PluginError::new("storage_list", "invalid key list from host"))
    }

    pub async fn runtime_profile(&self) -> Result<String, PluginError> {
        self.require_active()?;
        let reply = host_call("runtime_profile", serde_json::json!({}))?;
        reply
            .as_str()
            .map(ToOwned::to_owned)
            .ok_or_else(|| PluginError::new("runtime_profile", "invalid profile from host"))
    }

    pub async fn clock_now_ms(&self) -> Result<i64, PluginError> {
        self.require_active()?;
        let reply = host_call("clock_now_ms", serde_json::json!({}))?;
        reply
            .as_i64()
            .ok_or_else(|| PluginError::new("clock_now_ms", "invalid timestamp from host"))
    }

    /// Return true when the active sandbox provider routes workspace file reads to a remote
    /// sandbox `/workspace` volume instead of the Host Pod's local `--workspace` directory.
    pub async fn sandbox_uses_remote_fs(
        &self,
        session_id: Option<&str>,
    ) -> Result<bool, PluginError> {
        self.require_active()?;
        let reply = host_call(
            "sandbox_uses_remote_fs",
            serde_json::json!({ "session_id": session_id }),
        )?;
        Ok(reply.as_bool().unwrap_or(false))
    }

    /// Read a file from the session's remote `/workspace` via the host's permission-scoped
    /// read-only `sandbox_fs` bridge (requires `"sandbox:exec"` or `"event:request:workspace.snapshot"`).
    pub async fn sandbox_fs_read_file(
        &self,
        session_id: Option<&str>,
        path: &str,
    ) -> Result<Value, PluginError> {
        self.require_active()?;
        host_call(
            "sandbox_fs_read_file",
            serde_json::json!({ "session_id": session_id, "path": path }),
        )
    }

    pub async fn check_principal_permission(&self, permission: &str) -> Result<bool, PluginError> {
        self.require_active()?;
        let reply = host_call(
            "check_principal_permission",
            serde_json::json!({ "permission": permission }),
        )?;
        reply
            .as_bool()
            .ok_or_else(|| PluginError::new("check_principal_permission", "invalid host reply"))
    }

    pub async fn journal_load(
        &self,
        permission: &str,
    ) -> Result<Option<agistack_plugin_abi::AbiJournalLoad>, PluginError> {
        self.require_active()?;
        let reply = host_call(
            "journal_load",
            serde_json::json!({ "permission": permission }),
        )?;
        serde_json::from_value(reply)
            .map_err(|_| PluginError::new("journal_load", "invalid journal snapshot from host"))
    }

    pub async fn journal_page(
        &self,
        permission: &str,
        query: agistack_plugin_abi::AbiJournalPageQuery,
    ) -> Result<Vec<agistack_plugin_abi::AbiJournalEntry>, PluginError> {
        self.require_active()?;
        let reply = host_call(
            "journal_page",
            serde_json::json!({ "permission": permission, "query": query }),
        )?;
        serde_json::from_value(reply)
            .map_err(|_| PluginError::new("journal_page", "invalid journal page from host"))
    }

    pub async fn journal_compare_and_append(
        &self,
        permission: &str,
        batch: agistack_plugin_abi::AbiJournalAppendBatch,
    ) -> Result<agistack_plugin_abi::AbiJournalAppendResult, PluginError> {
        self.require_active()?;
        let reply = host_call(
            "journal_compare_and_append",
            serde_json::json!({ "permission": permission, "batch": batch }),
        )?;
        serde_json::from_value(reply).map_err(|_| {
            PluginError::new(
                "journal_compare_and_append",
                "invalid journal append reply from host",
            )
        })
    }

    pub async fn timer_arm(
        &self,
        req: agistack_plugin_abi::AbiTimerArmRequest,
    ) -> Result<(), PluginError> {
        self.require_active()?;
        host_call("timer_arm", serde_json::json!(req))?;
        Ok(())
    }

    pub async fn timer_cancel(&self, timer_id: &str) -> Result<bool, PluginError> {
        self.require_active()?;
        let reply = host_call("timer_cancel", serde_json::json!({ "timer_id": timer_id }))?;
        Ok(reply.as_bool().unwrap_or(false))
    }

    pub async fn timer_cancel_by_session(&self, session_id: &str) -> Result<usize, PluginError> {
        self.require_active()?;
        let reply = host_call(
            "timer_cancel_by_session",
            serde_json::json!({ "session_id": session_id }),
        )?;
        Ok(reply.as_u64().unwrap_or(0) as usize)
    }

    pub async fn timer_list(&self) -> Result<Vec<agistack_plugin_abi::AbiTimerEntry>, PluginError> {
        self.require_active()?;
        let reply = host_call("timer_list", serde_json::json!({}))?;
        serde_json::from_value(reply)
            .map_err(|_| PluginError::new("timer_list", "invalid timer list from host"))
    }

    pub async fn timer_mint_id(&self) -> Result<String, PluginError> {
        self.require_active()?;
        let reply = host_call("timer_mint_id", serde_json::json!({}))?;
        reply
            .as_str()
            .map(ToOwned::to_owned)
            .ok_or_else(|| PluginError::new("timer_mint_id", "invalid timer id from host"))
    }

    pub async fn shared_catalog_get(&self, key: &str) -> Result<Option<Value>, PluginError> {
        self.require_active()?;
        let reply = host_call("shared_catalog_get", serde_json::json!({ "key": key }))?;
        if reply.get("found").and_then(Value::as_bool) == Some(true) {
            Ok(Some(reply.get("value").cloned().unwrap_or(Value::Null)))
        } else {
            Ok(None)
        }
    }

    pub async fn shared_catalog_list(&self, prefix: &str) -> Result<Vec<String>, PluginError> {
        self.require_active()?;
        let reply = host_call(
            "shared_catalog_list",
            serde_json::json!({ "prefix": prefix }),
        )?;
        serde_json::from_value(reply).map_err(|_| {
            PluginError::new(
                "shared_catalog_list",
                "invalid shared catalog keys from host",
            )
        })
    }

    pub async fn shared_catalog_create_if_absent(
        &self,
        key: &str,
        value: Value,
    ) -> Result<(), PluginError> {
        self.require_active()?;
        host_call(
            "shared_catalog_create_if_absent",
            serde_json::json!({ "key": key, "value": value }),
        )?;
        Ok(())
    }

    pub async fn shared_catalog_put(&self, key: &str, value: Value) -> Result<(), PluginError> {
        self.require_active()?;
        host_call(
            "shared_catalog_put",
            serde_json::json!({ "key": key, "value": value }),
        )?;
        Ok(())
    }

    pub async fn shared_catalog_delete(&self, key: &str) -> Result<bool, PluginError> {
        self.require_active()?;
        let reply = host_call("shared_catalog_delete", serde_json::json!({ "key": key }))?;
        Ok(reply.as_bool().unwrap_or(false))
    }

    pub async fn host_runtime_info(
        &self,
    ) -> Result<agistack_plugin_abi::AbiHostRuntimeInfo, PluginError> {
        self.require_active()?;
        let reply = host_call("host_runtime_info", serde_json::json!({}))?;
        serde_json::from_value(reply)
            .map_err(|_| PluginError::new("host_runtime_info", "invalid runtime info from host"))
    }

    pub async fn eval_pinned_policy(
        &self,
        artifact: &str,
        op: &str,
        input: Value,
    ) -> Result<Value, PluginError> {
        self.require_active()?;
        host_call(
            "eval_pinned_policy",
            serde_json::json!({ "artifact": artifact, "op": op, "input": input }),
        )
    }
}

#[cfg(target_arch = "wasm32")]
fn host_call(op: &str, request: Value) -> Result<Value, PluginError> {
    #[link(wasm_import_module = "env")]
    unsafe extern "C" {
        fn __agistack_host_call(op: u32, op_len: u32, request: u32, request_len: u32) -> u64;
    }
    let bytes = serde_json::to_vec(&request)
        .map_err(|_| PluginError::new("invalid_request", "cannot encode host request"))?;
    memory::host_response(|| {
        // SAFETY: Both slices remain live through this synchronous import.
        // The returned address is checked against the allocation table.
        unsafe {
            __agistack_host_call(
                op.as_ptr() as u32,
                op.len() as u32,
                bytes.as_ptr() as u32,
                bytes.len() as u32,
            )
        }
    })
}

#[cfg(not(target_arch = "wasm32"))]
fn host_call(_op: &str, _request: Value) -> Result<Value, PluginError> {
    Err(PluginError::new(
        "host_unavailable",
        "standalone guest requires wasm32",
    ))
}

// The synchronous ABI has no continuation or waker import. Fail explicitly
// instead of parking the WebAssembly thread on an unsupported async operation.
fn complete<T>(future: impl Future<Output = Result<T, PluginError>>) -> Result<T, PluginError> {
    future.now_or_never().ok_or_else(|| {
        PluginError::new(
            "pending",
            "guest operation requires an asynchronous executor",
        )
    })?
}

#[doc(hidden)]
pub struct Instance<P>(RefCell<Option<(P, GuestHostApi)>>);

impl<P: AgiStackPlugin> Instance<P> {
    pub const fn empty() -> Self {
        Self(RefCell::new(None))
    }

    pub fn manifest() -> u64 {
        memory::encode(&P::manifest().into_wasm_module())
    }

    pub fn activate(&self, ptr: u32, len: u32) -> u64 {
        memory::encode(&self.start(ptr, len))
    }

    fn start(&self, ptr: u32, len: u32) -> Result<(), PluginError> {
        let mut state = self.0.try_borrow_mut().map_err(|_| busy())?;
        if state.is_some() {
            return Err(PluginError::new("already_active", "plugin already active"));
        }
        let mut host = GuestHostApi {
            settings: memory::decode(ptr, len)?,
            activated: false,
        };
        let mut plugin = P::default();
        complete(plugin.activate(&host))?;
        host.activated = true;
        *state = Some((plugin, host));
        Ok(())
    }

    pub fn invoke(&self, kind: u32, ptr: u32, len: u32) -> u64 {
        self.dispatch(kind, ptr, len)
            .unwrap_or_else(|err| memory::encode(&Err::<(), _>(err)))
    }

    fn dispatch(&self, kind: u32, ptr: u32, len: u32) -> Result<u64, PluginError> {
        let state = self.0.try_borrow_mut().map_err(|_| busy())?;
        let (plugin, host) = state
            .as_ref()
            .ok_or_else(|| PluginError::new("inactive", "plugin is not active"))?;
        Ok(match kind {
            1 => {
                let ToolInput { tool, args, ctx } = memory::decode(ptr, len)?;
                memory::encode(&complete(plugin.handle_tool(&tool, args, ctx, host)))
            }
            2 => memory::encode(&complete(
                plugin.handle_route(memory::decode(ptr, len)?, host),
            )),
            3 => memory::encode(&complete(
                plugin.handle_event(memory::decode(ptr, len)?, host),
            )),
            4 => {
                let ProjectionFoldInput {
                    projection_id,
                    state,
                    event,
                } = memory::decode(ptr, len)?;
                memory::encode(&plugin.fold_projection(&projection_id, state, &event))
            }
            5 => {
                let op: String = memory::decode(ptr, len)?;
                memory::encode(&plugin.service(&op).ok_or_else(|| {
                    PluginError::new("permission_denied", "undeclared service operation")
                }))
            }
            _ => return Err(PluginError::new("invalid_kind", "unknown operation")),
        })
    }

    pub fn dispose(&self) {
        if let Ok(mut state) = self.0.try_borrow_mut() {
            *state = None;
        }
    }
}

fn busy() -> PluginError {
    PluginError::new("busy", "reentrant guest call")
}

/// Each standalone module contains exactly one plugin. Its state is isolated
/// per WebAssembly instance, including its guest buffer allocation table.
#[macro_export]
macro_rules! export_guest {
    ($plugin:ty) => {
        #[cfg(target_arch = "wasm32")]
        const _: () = {
            ::std::thread_local! {
                static INSTANCE: $crate::guest::Instance<$plugin> =
                    const { $crate::guest::Instance::empty() };
            }

            #[unsafe(no_mangle)]
            pub extern "C" fn __agistack_abi_version() -> u32 {
                1
            }

            #[unsafe(no_mangle)]
            pub extern "C" fn __agistack_alloc(size: u32) -> u32 {
                $crate::guest::allocate(size)
            }

            #[unsafe(no_mangle)]
            pub extern "C" fn __agistack_dealloc(ptr: u32, size: u32) {
                $crate::guest::deallocate(ptr, size);
            }

            #[unsafe(no_mangle)]
            pub extern "C" fn __agistack_manifest() -> u64 {
                $crate::guest::Instance::<$plugin>::manifest()
            }

            #[unsafe(no_mangle)]
            pub extern "C" fn __agistack_activate(ptr: u32, len: u32) -> u64 {
                INSTANCE.with(|instance| instance.activate(ptr, len))
            }

            #[unsafe(no_mangle)]
            pub extern "C" fn __agistack_invoke(kind: u32, ptr: u32, len: u32) -> u64 {
                INSTANCE.with(|instance| instance.invoke(kind, ptr, len))
            }

            #[unsafe(no_mangle)]
            pub extern "C" fn __agistack_dispose() {
                INSTANCE.with(|instance| instance.dispose());
            }
        };
    };
}
