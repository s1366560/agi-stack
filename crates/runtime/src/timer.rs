//! Host-managed durable timer port and declarative interval dispatch (`wasm32-clean`).
pub use agistack_plugin_abi::{
    AbiTimerArmRequest, AbiTimerCallbackAction, AbiTimerEntry, MAX_TIMERS_PER_OWNER,
    MAX_TIMER_PAYLOAD_BYTES, TIMER_CAPABILITY,
};
use async_trait::async_trait;
use serde_json::{json, Value};

use crate::journal::JournalCaller;
use crate::{
    EventEnvelope, HostKernel, PrincipalContext, RuntimeError, RuntimeResult, ScopedHostApi,
};

pub const CAP_WASM_ABI_TIMER_V1: &str = "wasm_abi:timer:v1";
pub const CAP_WASM_ABI_INTERVAL_V1: &str = "wasm_abi:interval:v1";
pub const HOST_TASK: &str = "host.task";
pub const CAP_HOST_PORT_TASK: &str = "host_port:task";

/// Fail-closed durable timer backing store attached by the Host.
#[async_trait]
pub trait ScopedTimerPort: Send + Sync {
    async fn arm(
        &self,
        plugin: &str,
        tenant: &str,
        user: &str,
        req: AbiTimerArmRequest,
    ) -> RuntimeResult<()>;

    async fn cancel(
        &self,
        plugin: &str,
        tenant: &str,
        user: &str,
        timer_id: &str,
    ) -> RuntimeResult<bool>;

    async fn cancel_by_session(
        &self,
        plugin: &str,
        tenant: &str,
        session_id: &str,
    ) -> RuntimeResult<usize>;

    async fn list(
        &self,
        plugin: &str,
        tenant: &str,
        user: &str,
    ) -> RuntimeResult<Vec<AbiTimerEntry>>;

    async fn mint_id(&self, plugin: &str) -> RuntimeResult<String>;
}

fn denied(plugin: &str, reason: impl Into<String>) -> RuntimeError {
    RuntimeError::PermissionDenied {
        plugin: plugin.to_owned(),
        capability: TIMER_CAPABILITY.to_owned(),
        reason: reason.into(),
    }
}

fn valid_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 128
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b":._-/".contains(&b))
}

fn valid_callback_topic(topic: &str) -> bool {
    !topic.is_empty()
        && topic.len() <= 256
        && topic != "host"
        && !topic.starts_with("host.")
        && topic
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

impl HostKernel {
    pub fn attach_timer_port(&self, port: std::sync::Arc<dyn ScopedTimerPort>) {
        if let Ok(mut guard) = self.timer.write() {
            *guard = Some(port);
        }
        self.register_host_capability(CAP_WASM_ABI_TIMER_V1);
    }

    pub fn timer_port(&self) -> Option<std::sync::Arc<dyn ScopedTimerPort>> {
        self.timer.read().ok().and_then(|g| g.clone())
    }
}

impl ScopedHostApi {
    fn timer_port_or_err(&self) -> RuntimeResult<std::sync::Arc<dyn ScopedTimerPort>> {
        self.kernel
            .timer_port()
            .ok_or_else(|| RuntimeError::Other("timer service unavailable".into()))
    }

    fn authenticate_timer_owner(&self, caller: &JournalCaller) -> RuntimeResult<(String, String)> {
        let principal = caller
            .principal()
            .ok_or_else(|| denied(self.plugin_id(), "timer authority unavailable"))?;
        if principal.auth_method == "session_tool" {
            return Err(denied(
                self.plugin_id(),
                "session_tool principal cannot directly bind timer authority",
            ));
        }
        if principal.user_id.starts_with("__session__:") {
            return Err(denied(self.plugin_id(), "reserved timer owner namespace"));
        }
        self.require_capability(&principal.tenant_id, TIMER_CAPABILITY)?;
        let mut p = principal.clone();
        p.permissions.clear();
        self.verify_identity(&p)
            .map_err(|_| denied(self.plugin_id(), "timer owner identity check failed"))?;
        Ok((principal.tenant_id.clone(), principal.user_id.clone()))
    }

    pub async fn timer_arm(
        &self,
        caller: &JournalCaller,
        req: AbiTimerArmRequest,
    ) -> RuntimeResult<()> {
        let (tenant, user) = self.authenticate_timer_owner(caller)?;
        if !valid_id(&req.timer_id) {
            return Err(RuntimeError::Other("invalid timer_id".into()));
        }
        if !valid_callback_topic(&req.callback_topic) {
            return Err(RuntimeError::Other("invalid timer callback_topic".into()));
        }
        if let Some(sid) = req.session_id.as_deref() {
            if !valid_id(sid) {
                return Err(RuntimeError::Other("invalid timer session_id".into()));
            }
        }
        let payload_len = serde_json::to_vec(&req.payload)
            .map_err(|_| RuntimeError::Other("invalid timer payload".into()))?
            .len();
        if payload_len > MAX_TIMER_PAYLOAD_BYTES {
            return Err(RuntimeError::Other(
                "timer payload exceeds 4096 byte limit".into(),
            ));
        }
        if !self
            .manifest
            .events
            .handles
            .iter()
            .any(|h| h.topic == req.callback_topic)
        {
            return Err(denied(
                self.plugin_id(),
                format!(
                    "timer callback_topic '{}' is not declared in events.handles",
                    req.callback_topic
                ),
            ));
        }
        self.require_capability(&tenant, &format!("event:handle:{}", req.callback_topic))?;
        let port = self.timer_port_or_err()?;
        port.arm(self.plugin_id(), &tenant, &user, req).await
    }

    pub async fn timer_cancel(
        &self,
        caller: &JournalCaller,
        timer_id: &str,
    ) -> RuntimeResult<bool> {
        let (tenant, user) = self.authenticate_timer_owner(caller)?;
        if !valid_id(timer_id) {
            return Err(RuntimeError::Other("invalid timer_id".into()));
        }
        let port = self.timer_port_or_err()?;
        port.cancel(self.plugin_id(), &tenant, &user, timer_id)
            .await
    }

    pub async fn timer_cancel_by_session(
        &self,
        caller: &JournalCaller,
        session_id: &str,
    ) -> RuntimeResult<usize> {
        if !valid_id(session_id) {
            return Err(RuntimeError::Other("invalid timer session_id".into()));
        }
        let Some((origin_tenant, origin_sid)) = caller.session_deleted_origin() else {
            return Err(denied(
                self.plugin_id(),
                "timer_cancel_by_session requires an agent.session.deleted origin from agistack.agent-runtime",
            ));
        };
        if origin_sid != session_id {
            return Err(denied(
                self.plugin_id(),
                "timer_cancel_by_session session_id does not match origin event",
            ));
        }
        self.require_capability(origin_tenant, TIMER_CAPABILITY)?;
        let port = self.timer_port_or_err()?;
        port.cancel_by_session(self.plugin_id(), origin_tenant, origin_sid)
            .await
    }

    pub async fn timer_list(&self, caller: &JournalCaller) -> RuntimeResult<Vec<AbiTimerEntry>> {
        let (tenant, user) = self.authenticate_timer_owner(caller)?;
        let port = self.timer_port_or_err()?;
        port.list(self.plugin_id(), &tenant, &user).await
    }

    pub async fn timer_mint_id(&self, principal: &PrincipalContext) -> RuntimeResult<String> {
        self.require_capability(&principal.tenant_id, TIMER_CAPABILITY)?;
        let port = self.timer_port_or_err()?;
        port.mint_id(self.plugin_id()).await
    }

    /// Dispatch one Host-managed declarative `[[runtime.intervals]]` tick under
    /// `PrincipalContext::system()` strictly while this activation is current.
    pub async fn dispatch_declared_interval(
        &self,
        interval_id: &str,
        topic: &str,
    ) -> RuntimeResult<Value> {
        if !self.is_current() {
            return Err(RuntimeError::Other(
                "plugin instance is no longer active".into(),
            ));
        }
        if !self
            .manifest
            .runtime
            .intervals
            .iter()
            .any(|spec| spec.id == interval_id && spec.topic == topic)
        {
            return Err(RuntimeError::PermissionDenied {
                plugin: self.plugin_id.clone(),
                capability: format!("event:handle:{topic}"),
                reason: "undeclared runtime interval".into(),
            });
        }
        self.require_capability(self.mount_tenant(), &format!("event:handle:{topic}"))?;
        let env = EventEnvelope::new(
            topic,
            "host",
            &PrincipalContext::system(),
            json!({ "interval_id": interval_id }),
        );
        self.kernel
            .events()
            .request_to_in(self.scope(), &self.plugin_id, env)
            .await
    }
}
