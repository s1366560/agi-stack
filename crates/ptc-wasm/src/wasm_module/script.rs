//! Optional protocol for tools that evaluate caller-supplied JavaScript.
//! Wasm selects inputs and presents output. Only the host can bind a private
//! callback, run the original source, narrow quotas or emit execution records.
use super::*;
use abi::script::{ScriptInput, ScriptPlan, EXECUTE, EXPORT, FINISH, PREPARE};
use agistack_core::{
    agent::ptc::{
        cap_ptc_output, PtcQuota, PtcRequest, PtcRuntimePort, PtcToolCallRecord, PtcToolInvoker,
    },
    ports::{CoreError, CoreResult},
};
use agistack_runtime::{scoped_api::guest::ExecutionCallback, EventEnvelope};
use std::collections::BTreeSet;

pub(super) use abi::script::enabled;

pub(super) fn validate(manifest: &PluginManifestV2, module: &Module) -> Result<()> {
    abi::script::validate_manifest(manifest).map_err(Error::msg)?;
    if enabled(manifest) && !matches!(module.get_export(EXPORT), Some(ExternType::Func(_))) {
        return Err(Error::msg("missing script v1 export"));
    }
    Ok(())
}

struct Invoker<'a> {
    callback: Option<ExecutionCallback>,
    host: &'a ScopedHostApi,
    tenant: &'a str,
}

#[async_trait]
impl PtcToolInvoker for Invoker<'_> {
    async fn invoke_tool(
        &self,
        call_id: &str,
        tool: &str,
        arguments: Value,
    ) -> CoreResult<PtcToolCallRecord> {
        let callback = self
            .callback
            .as_ref()
            .ok_or_else(|| CoreError::Tool("script requires a private callback".into()))?;
        self.host
            .require_capability(self.tenant, EXECUTE)
            .map_err(|e| CoreError::Tool(e.to_string()))?;
        let reply = callback
            .request(json!({"call_id":call_id,"tool":tool,"arguments":arguments}))
            .await
            .map_err(|e| CoreError::Tool(e.to_string()))?;
        serde_json::from_value(reply)
            .map_err(|_| CoreError::Tool("invalid script callback record".into()))
    }
}

fn available_tools(tool: &str, host: &Value, requested: &Value) -> Vec<String> {
    let mut allowed: BTreeSet<&str> = host
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|name| *name != tool)
        .collect();
    match requested {
        Value::Null => allowed.into_iter().map(str::to_owned).collect(),
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .filter(|name| allowed.remove(*name))
            .map(str::to_owned)
            .collect(),
        _ => vec![],
    }
}

impl Mount {
    pub(super) async fn execute_script(&self, env: EventEnvelope) -> RuntimeResult<Value> {
        let principal = env.to_principal();
        let check = || self.host.require_capability(&principal.tenant_id, EXECUTE);
        check()?;
        let tool = env
            .topic
            .strip_prefix("tools.invoke.")
            .ok_or_else(|| RuntimeError::Other("invalid script topic".into()))?;
        let callback = match env.payload.get("callback_topic") {
            None | Some(Value::Null) => None,
            Some(Value::String(topic))
                if topic.strip_prefix("ptc.callback.").is_some_and(|id| {
                    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
                }) =>
            {
                Some(self.host.bind_execution_callback(&env, topic)?)
            }
            _ => return Err(RuntimeError::Other("invalid script callback".into())),
        };
        let mut arguments = env.payload.get("arguments").unwrap_or(&env.payload).clone();
        if let Some(fields) = arguments.as_object_mut() {
            fields.remove("callback_topic");
            fields.remove("host_allowed_tools");
        }
        let source = arguments["source"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| RuntimeError::Other(format!("{tool} requires non-empty 'source'")))?
            .to_owned();
        let program_id = arguments
            .get("program_id")
            .or_else(|| env.payload.get("program_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("ptc-{}", env.event_id));
        let mut quota = PtcQuota::default();
        for limit in [&env.payload["max_tool_calls"], &arguments["max_tool_calls"]] {
            if let Some(n) = limit.as_u64() {
                quota.max_tool_calls = n.min(64) as usize;
                break;
            }
        }
        let available_tools = if callback.is_some() {
            available_tools(
                tool,
                &env.payload["host_allowed_tools"],
                &arguments["allowed_tools"],
            )
        } else {
            vec![]
        };
        let input = ScriptInput {
            tool: tool.into(),
            arguments,
            available_tools,
        };
        // Both bounded calls release their Wasm instance before the next step.
        // Nested tool discovery may re-enter the same package.
        let plan: ScriptPlan = self
            .invoke_with_slot(principal.clone(), PREPARE, &input, true)
            .await
            .map_err(|_| RuntimeError::Other("script tool rejected input".into()))?;
        let mut remaining: BTreeSet<_> = input.available_tools.into_iter().collect();
        if !plan.tools.iter().all(|tool| remaining.remove(tool)) {
            return Err(RuntimeError::Other(
                "script tool exceeded its allowlist".into(),
            ));
        }
        if plan.tools.is_empty() {
            quota.max_tool_calls = 0;
        }
        let request = PtcRequest {
            source,
            program_id,
            input: plan.input,
            allowed_tools: plan.tools,
            quota,
        };
        let invoker = Invoker {
            callback,
            host: &self.host,
            tenant: &principal.tenant_id,
        };
        check()?;
        let outcome = crate::WasmtimePtcRuntime::new()
            .execute(&request, &invoker)
            .await
            .map_err(|e| RuntimeError::Other(e.to_string()))?;
        check()?;
        let output: Value = self
            .invoke_with_slot(principal.clone(), FINISH, &outcome.output, true)
            .await
            .map_err(|_| RuntimeError::Other("script tool rejected output".into()))?;
        check()?;
        let (output, truncated) = cap_ptc_output(output, request.quota.max_output_bytes);
        Ok(json!({
            "output":output,
            "output_truncated":outcome.output_truncated || truncated,
            "tool_calls_used":outcome.tool_calls_used,
            "fuel_used":outcome.fuel_used,
            "tool_records":outcome.tool_records,
            "ptc_records":outcome.tool_records,
            "spill_id":outcome.spill_id,
        }))
    }
}
