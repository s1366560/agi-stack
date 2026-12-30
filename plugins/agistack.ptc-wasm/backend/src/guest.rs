//! Stateless standalone Wasm guest for `agistack.ptc-wasm`.
//!
//! Routes QuickJS-NG program evaluation through the fail-closed generic Host
//! port `host.ptc.eval`, preserving `policy.rs` normalization and strict
//! `allowed_tools` narrowing with zero `host.service.*` adapter coupling.
use std::collections::BTreeSet;

use agistack_agent_runtime_contracts::{
    tool_invoke_topic, AGENT_RUNTIME_PLUGIN_ID, TOPIC_TOOLS_CATALOG,
};
use agistack_plugin_sdk::{
    agistack_plugin, async_trait, AgiStackPlugin, EventEnvelope, GuestHostApi, PluginError,
    PluginHttpRequest, PluginHttpResponse, PluginManifestV2,
};
use agistack_ptc_wasm_contracts::RUN_CODE_TOOL;
use serde_json::{json, Value};

const PTC_PLUGIN_ID: &str = "agistack.ptc-wasm";
const HOST_PTC_EVAL: &str = "host.ptc.eval";

#[agistack_plugin(PtcWasmGuestFactory)]
#[derive(Default)]
pub struct PtcWasmGuest;

fn json_response(status: u16, body: Value) -> PluginHttpResponse {
    PluginHttpResponse {
        status,
        headers: [
            ("content-type".into(), "application/json".into()),
            ("cache-control".into(), "no-store".into()),
        ]
        .into(),
        body: body.to_string().into_bytes(),
    }
}

fn valid_callback_topic(topic: &str) -> bool {
    topic.strip_prefix("ptc.callback.").is_some_and(|hex| {
        hex.len() == 32
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn resolve_effective_allowed_tools(
    callback_topic: Option<&str>,
    host_allowed: Option<&Value>,
    args_allowed: Option<&Value>,
) -> Vec<String> {
    if callback_topic.is_none() {
        return Vec::new();
    }
    let Some(host_arr) = host_allowed.and_then(Value::as_array) else {
        return Vec::new();
    };
    let host_set: BTreeSet<&str> = host_arr
        .iter()
        .filter_map(Value::as_str)
        .filter(|name| *name != RUN_CODE_TOOL)
        .collect();
    if host_set.is_empty() {
        return Vec::new();
    }
    match args_allowed {
        None | Some(Value::Null) => host_set.into_iter().map(str::to_string).collect(),
        Some(Value::Array(req_arr)) => {
            let mut seen = BTreeSet::new();
            req_arr
                .iter()
                .filter_map(Value::as_str)
                .filter(|name| *name != RUN_CODE_TOOL && host_set.contains(name))
                .filter(|name| seen.insert(*name))
                .map(str::to_string)
                .collect()
        }
        Some(_) => Vec::new(),
    }
}

fn narrow_tools(maximum: &[String], selected: &Value) -> Result<Vec<String>, PluginError> {
    let mut remaining: BTreeSet<&str> = maximum.iter().map(String::as_str).collect();
    selected
        .as_array()
        .ok_or_else(|| PluginError::new("invalid_request", "invalid PTC policy result"))?
        .iter()
        .map(|v| {
            v.as_str()
                .filter(|tool| remaining.remove(*tool))
                .map(str::to_owned)
                .ok_or_else(|| PluginError::new("invalid_request", "invalid PTC policy result"))
        })
        .collect()
}

#[async_trait(?Send)]
impl AgiStackPlugin for PtcWasmGuest {
    fn manifest() -> PluginManifestV2 {
        Self::build_manifest()
    }

    async fn activate(&mut self, _: &GuestHostApi) -> Result<(), PluginError> {
        Ok(())
    }

    async fn handle_route(
        &self,
        req: PluginHttpRequest,
        _: &GuestHostApi,
    ) -> Result<PluginHttpResponse, PluginError> {
        let path = req.relative_path.trim_end_matches('/');
        if req.method == "GET" && path == "/status" {
            return Ok(json_response(
                200,
                json!({ "ready": true, "engine": "wasmtime+quickjs-ng" }),
            ));
        }
        Ok(json_response(
            404,
            json!({ "error": "unknown ptc-wasm route" }),
        ))
    }

    async fn handle_event(
        &self,
        mut env: EventEnvelope,
        host: &GuestHostApi,
    ) -> Result<Value, PluginError> {
        if env.topic == TOPIC_TOOLS_CATALOG {
            let mut tools = env
                .payload
                .get("tools")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if !tools
                .iter()
                .any(|t| t.get("name").and_then(Value::as_str) == Some(RUN_CODE_TOOL))
            {
                let def = crate::policy::dispatch("ptc.catalog", Value::Null)
                    .ok_or_else(|| PluginError::new("internal", "invalid PTC catalog policy"))?;
                let description = def["description"]
                    .as_str()
                    .ok_or_else(|| PluginError::new("internal", "missing run_code description"))?;
                let schema = def["input_schema"]
                    .as_object()
                    .ok_or_else(|| PluginError::new("internal", "missing run_code schema"))?;
                tools.push(json!({
                    "plugin_id": PTC_PLUGIN_ID,
                    "name": RUN_CODE_TOOL,
                    "description": description,
                    "input_schema": schema,
                    "read_only": false,
                    "mutating": true,
                    "elevated": true,
                }));
            }
            env.payload["tools"] = Value::Array(tools);
            return Ok(json!({ "payload": env.payload }));
        }

        if env.topic != tool_invoke_topic(RUN_CODE_TOOL) {
            return Err(PluginError::new(
                "invalid_operation",
                format!("unsupported ptc-wasm topic '{}'", env.topic),
            ));
        }

        let args = env
            .payload
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| env.payload.clone());
        let source = args
            .get("source")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                PluginError::new("tool_rejected", "run_code requires non-empty 'source'")
            })?
            .to_owned();
        let program_id = args
            .get("program_id")
            .or_else(|| env.payload.get("program_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned);

        let callback_topic = env
            .payload
            .get("callback_topic")
            .and_then(Value::as_str)
            .filter(|s| env.source_plugin == AGENT_RUNTIME_PLUGIN_ID && valid_callback_topic(s))
            .map(str::to_owned);

        let maximum = resolve_effective_allowed_tools(
            callback_topic.as_deref(),
            env.payload.get("host_allowed_tools"),
            args.get("allowed_tools"),
        );

        let plan = crate::policy::dispatch(
            "ptc.prepare",
            json!({ "arguments": args, "tools": maximum }),
        )
        .ok_or_else(|| PluginError::new("tool_rejected", "invalid PTC policy input"))?;
        if plan["source"] != source {
            return Err(PluginError::new(
                "invalid_request",
                "invalid PTC policy result",
            ));
        }
        let input = plan["input"].clone();
        let allowed_tools = narrow_tools(&maximum, &plan["tools"])?;
        let max_tool_calls = env
            .payload
            .get("max_tool_calls")
            .or_else(|| args.get("max_tool_calls"))
            .and_then(Value::as_u64);

        let eval_payload = json!({
            "program_id": program_id,
            "source": source,
            "input": input,
            "allowed_tools": allowed_tools,
            "max_tool_calls": max_tool_calls,
            "callback_topic": callback_topic,
        });
        let outcome = host
            .events_request_to("host", HOST_PTC_EVAL, eval_payload)
            .await?;
        let output = crate::policy::dispatch("ptc.output", outcome["output"].clone())
            .ok_or_else(|| PluginError::new("internal", "invalid PTC output policy"))?;
        let tool_records = outcome["tool_records"].clone();

        Ok(json!({
            "output": output,
            "output_truncated": outcome["output_truncated"],
            "tool_calls_used": outcome["tool_calls_used"],
            "fuel_used": outcome["fuel_used"],
            "tool_records": tool_records,
            "ptc_records": outcome["tool_records"],
            "spill_id": outcome["spill_id"],
        }))
    }
}
