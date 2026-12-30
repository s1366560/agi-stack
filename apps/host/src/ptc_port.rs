//! Fail-closed Host EventBus port (`host.ptc.eval`) exposing `WasmtimePtcRuntime`
//! to zero-privilege standalone plugins without coupling plugin logic into `agistack-host`.
use std::collections::BTreeSet;
use std::sync::Arc;

use agistack_agent_runtime_contracts::AGENT_RUNTIME_PLUGIN_ID;
use agistack_core::agent::ptc::{
    PtcQuota, PtcRequest, PtcRuntimePort, PtcToolCallRecord, PtcToolInvoker,
};
use agistack_core::ports::{CoreError, CoreResult};
use agistack_runtime::{
    EventEnvelope, HostKernel, PermissionGrantTable, PrincipalContext, RuntimeError, RuntimeResult,
    ScopePath, ScopedIdentityPort, CAP_HOST_PORT_PTC_EVAL, HOST_PTC_EVAL,
};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

const CAP_PTC_EVAL: &str = "event:request:host.ptc.eval";
const CAP_PTC_CALLBACK: &str = "event:request:ptc.callback.*";
const RUN_CODE_TOOL: &str = "run_code";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PtcEvalRequest {
    #[serde(default)]
    program_id: Option<String>,
    source: String,
    #[serde(default)]
    input: Value,
    #[serde(default)]
    allowed_tools: Vec<String>,
    #[serde(default)]
    max_tool_calls: Option<usize>,
    #[serde(default)]
    callback_topic: Option<String>,
}

struct PtcAuthority {
    kernel: HostKernel,
    ptc: Arc<dyn PtcRuntimePort>,
    permissions: PermissionGrantTable,
    identity: Option<Arc<dyn ScopedIdentityPort>>,
}

struct HostPtcCallbackInvoker {
    kernel: HostKernel,
    permissions: PermissionGrantTable,
    source_plugin: String,
    principal: PrincipalContext,
    scope: ScopePath,
    callback_topic: Option<String>,
}

#[async_trait]
impl PtcToolInvoker for HostPtcCallbackInvoker {
    async fn invoke_tool(
        &self,
        call_id: &str,
        tool: &str,
        arguments: Value,
    ) -> CoreResult<PtcToolCallRecord> {
        let Some(topic) = self.callback_topic.as_deref() else {
            return Err(CoreError::Tool(format!(
                "PTC_CALLBACK_REQUIRED: nested tool '{tool}' requires an authorized Host callback topic"
            )));
        };
        self.permissions
            .check_plugin_capability(&self.source_plugin, &self.principal.tenant_id, CAP_PTC_EVAL)
            .map_err(|e| CoreError::Tool(format!("PTC capability revoked: {e}")))?;
        self.permissions
            .check_plugin_capability(
                &self.source_plugin,
                &self.principal.tenant_id,
                CAP_PTC_CALLBACK,
            )
            .map_err(|e| CoreError::Tool(format!("PTC callback capability revoked: {e}")))?;
        let env = EventEnvelope::new(
            topic,
            &self.source_plugin,
            &self.principal,
            json!({
                "call_id": call_id,
                "tool": tool,
                "arguments": arguments,
            }),
        );
        let reply = self
            .kernel
            .events()
            .request_to_in(&self.scope, AGENT_RUNTIME_PLUGIN_ID, env)
            .await
            .map_err(|e| CoreError::Tool(e.to_string()))?;
        serde_json::from_value::<PtcToolCallRecord>(reply)
            .map_err(|e| CoreError::Tool(format!("malformed PTC callback record: {e}")))
    }
}

pub(crate) fn register(
    kernel: &HostKernel,
    ptc: Arc<dyn PtcRuntimePort>,
    identity: Option<Arc<dyn ScopedIdentityPort>>,
) -> RuntimeResult<()> {
    let authority = Arc::new(PtcAuthority {
        kernel: kernel.clone(),
        ptc,
        permissions: kernel.permissions().clone(),
        identity,
    });
    let bus = kernel.events();
    let effects = kernel.context().effects();
    bus.register_metadata_only("host", &[HOST_PTC_EVAL.to_owned()], effects);
    bus.handle(
        "host",
        HOST_PTC_EVAL,
        Arc::new(move |env| {
            let authority = Arc::clone(&authority);
            Box::pin(async move { authority.execute(env).await })
        }),
        effects,
    )?;
    kernel.register_host_capability(CAP_HOST_PORT_PTC_EVAL);
    Ok(())
}

fn valid_callback_topic(topic: &str) -> bool {
    topic.strip_prefix("ptc.callback.").is_some_and(|hex| {
        hex.len() == 32
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn event_principal(env: &EventEnvelope) -> PrincipalContext {
    let mut principal = env.to_principal();
    if !env.caller_superadmin && env.caller_auth_method == "session_tool" {
        principal.auth_method = "session_tool".into();
    }
    principal
}

impl PtcAuthority {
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
                capability: CAP_PTC_EVAL.into(),
                reason: "invalid PTC caller identity".into(),
            });
        }
        self.permissions
            .check_plugin_capability(plugin, &p.tenant_id, CAP_PTC_EVAL)
            .map_err(|reason| RuntimeError::PermissionDenied {
                plugin: plugin.to_owned(),
                capability: CAP_PTC_EVAL.into(),
                reason,
            })?;
        if p.auth_method == "session_tool" {
            let valid_session = p
                .user_id
                .strip_prefix("session:")
                .is_some_and(|sid| !sid.is_empty())
                && p.role == "member"
                && !p.is_platform_superadmin();
            if !valid_session {
                return Err(RuntimeError::PermissionDenied {
                    plugin: plugin.to_owned(),
                    capability: CAP_PTC_EVAL.into(),
                    reason: "invalid session tool principal".into(),
                });
            }
        } else if !matches!(p.auth_method.as_str(), "system" | "local_ipc" | "local_dev") {
            if let Some(authority) = &self.identity {
                let current = authority
                    .principal_for(&p.tenant_id, &p.user_id)
                    .ok_or_else(|| RuntimeError::PermissionDenied {
                        plugin: plugin.to_owned(),
                        capability: CAP_PTC_EVAL.into(),
                        reason: "caller identity no longer active".into(),
                    })?;
                if current.tenant_id != p.tenant_id
                    || current.user_id != p.user_id
                    || current.role != p.role
                {
                    return Err(RuntimeError::PermissionDenied {
                        plugin: plugin.to_owned(),
                        capability: CAP_PTC_EVAL.into(),
                        reason: "caller role changed".into(),
                    });
                }
            }
        }
        Ok(())
    }

    async fn execute(&self, env: EventEnvelope) -> RuntimeResult<Value> {
        let principal = event_principal(&env);
        self.authorize_caller(&env, &principal)?;
        let scope = env.request_scope().cloned().unwrap_or(ScopePath::Global);
        let source_plugin = env.source_plugin.clone();
        let req: PtcEvalRequest = serde_json::from_value(env.payload)
            .map_err(|e| RuntimeError::Other(format!("invalid host.ptc.eval payload: {e}")))?;
        if req.source.trim().is_empty() {
            return Err(RuntimeError::Other(
                "host.ptc.eval requires non-empty 'source'".into(),
            ));
        }

        let callback_topic = match req.callback_topic {
            Some(topic) => {
                if !valid_callback_topic(&topic) {
                    return Err(RuntimeError::PermissionDenied {
                        plugin: source_plugin.clone(),
                        capability: CAP_PTC_CALLBACK.into(),
                        reason: "invalid PTC callback topic format".into(),
                    });
                }
                self.permissions
                    .check_plugin_capability(&source_plugin, &principal.tenant_id, CAP_PTC_CALLBACK)
                    .map_err(|reason| RuntimeError::PermissionDenied {
                        plugin: source_plugin.clone(),
                        capability: CAP_PTC_CALLBACK.into(),
                        reason,
                    })?;
                Some(topic)
            }
            None => None,
        };

        // Strip `run_code` unconditionally to prevent recursive PTC evaluation
        // and deduplicate preserving caller order.
        let mut seen = BTreeSet::new();
        let allowed_tools: Vec<String> = if callback_topic.is_some() {
            req.allowed_tools
                .into_iter()
                .filter(|tool| tool != RUN_CODE_TOOL && seen.insert(tool.clone()))
                .collect()
        } else {
            Vec::new()
        };

        let mut quota = PtcQuota::default();
        if callback_topic.is_none() || allowed_tools.is_empty() {
            quota.max_tool_calls = 0;
        } else if let Some(max_calls) = req.max_tool_calls {
            quota.max_tool_calls = max_calls.clamp(1, 64);
        } else {
            quota.max_tool_calls = quota.max_tool_calls.clamp(1, 64);
        }

        let program_id = req
            .program_id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("ptc-{}", uuid::Uuid::new_v4()));
        let ptc_req = PtcRequest {
            program_id,
            source: req.source,
            input: req.input,
            allowed_tools,
            quota,
        };
        let invoker = HostPtcCallbackInvoker {
            kernel: self.kernel.clone(),
            permissions: self.permissions.clone(),
            source_plugin,
            principal,
            scope,
            callback_topic,
        };
        let outcome = self
            .ptc
            .execute(&ptc_req, &invoker)
            .await
            .map_err(|e| RuntimeError::Other(e.to_string()))?;
        Ok(json!({
            "output": outcome.output,
            "output_truncated": outcome.output_truncated,
            "tool_calls_used": outcome.tool_calls_used,
            "fuel_used": outcome.fuel_used,
            "tool_records": outcome.tool_records,
            "spill_id": outcome.spill_id,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agistack_ptc_wasm::WasmtimePtcRuntime;

    #[tokio::test]
    async fn ptc_port_enforces_grants_strips_run_code_and_rejects_forged_callbacks() {
        let kernel = HostKernel::new("desktop");
        let ptc = Arc::new(WasmtimePtcRuntime::new());
        register(&kernel, ptc, None).unwrap();
        assert!(kernel
            .host_capabilities()
            .contains(&CAP_HOST_PORT_PTC_EVAL.to_owned()));

        let caller = PrincipalContext::local_desktop();
        // 1. Unauthorized plugin fails closed.
        let unauth = kernel
            .events()
            .request_to_in(
                &ScopePath::Global,
                "host",
                EventEnvelope::new(
                    HOST_PTC_EVAL,
                    "rogue.plugin",
                    &caller,
                    json!({ "source": "return 1 + 1;" }),
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(unauth, RuntimeError::PermissionDenied { .. }));

        // 2. Authorized plugin can evaluate pure JS; unknown fields fail closed.
        kernel
            .permissions()
            .set_plugin_grants("agistack.ptc-wasm", [CAP_PTC_EVAL.into()]);
        let ok = kernel
            .events()
            .request_to_in(
                &ScopePath::Global,
                "host",
                EventEnvelope::new(
                    HOST_PTC_EVAL,
                    "agistack.ptc-wasm",
                    &caller,
                    json!({
                        "source": "return input.a + input.b;",
                        "input": { "a": 20, "b": 22 },
                        "allowed_tools": ["run_code"],
                        "max_tool_calls": 999
                    }),
                ),
            )
            .await
            .unwrap();
        assert_eq!(ok["output"], json!(42));

        let unknown = kernel
            .events()
            .request_to_in(
                &ScopePath::Global,
                "host",
                EventEnvelope::new(
                    HOST_PTC_EVAL,
                    "agistack.ptc-wasm",
                    &caller,
                    json!({ "source": "return 1;", "forged_field": true }),
                ),
            )
            .await;
        assert!(unknown.is_err());

        // 3. Forged callback_topic format fails closed.
        let bad_cb = kernel
            .events()
            .request_to_in(
                &ScopePath::Global,
                "host",
                EventEnvelope::new(
                    HOST_PTC_EVAL,
                    "agistack.ptc-wasm",
                    &caller,
                    json!({
                        "source": "return 1;",
                        "callback_topic": "agent.command.authorize"
                    }),
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(bad_cb, RuntimeError::PermissionDenied { .. }));

        // 4. Valid hex callback_topic without `event:request:ptc.callback.*` grant fails closed.
        let valid_topic = format!("ptc.callback.{}", "a".repeat(32));
        let no_cb_grant = kernel
            .events()
            .request_to_in(
                &ScopePath::Global,
                "host",
                EventEnvelope::new(
                    HOST_PTC_EVAL,
                    "agistack.ptc-wasm",
                    &caller,
                    json!({
                        "source": "return 1;",
                        "callback_topic": valid_topic
                    }),
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(no_cb_grant, RuntimeError::PermissionDenied { .. }));

        // 5. Even with callback grant, `run_code` is stripped so nested `tools.run_code` is denied.
        kernel.permissions().set_plugin_grants(
            "agistack.ptc-wasm",
            [CAP_PTC_EVAL.into(), CAP_PTC_CALLBACK.into()],
        );
        let stripped = kernel
            .events()
            .request_to_in(
                &ScopePath::Global,
                "host",
                EventEnvelope::new(
                    HOST_PTC_EVAL,
                    "agistack.ptc-wasm",
                    &caller,
                    json!({
                        "source": "try { await tools.run_code({}); return 'allowed'; } catch (e) { return 'denied:' + String(e); }",
                        "allowed_tools": ["run_code"],
                        "callback_topic": valid_topic
                    }),
                ),
            )
            .await
            .unwrap();
        assert!(
            stripped["output"]
                .as_str()
                .is_some_and(|s| s.starts_with("denied:")),
            "expected run_code to be stripped and rejected, got: {stripped:?}"
        );
    }
}
