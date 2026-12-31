use agistack_plugin_sdk::{
    script::{ScriptInput, ScriptPlan},
    PluginError,
};
use agistack_ptc_wasm_contracts::{run_code_definition, RUN_CODE_TOOL};
use serde_json::{json, Value};

const OUTPUT_PREFIX: &str = "";

#[cfg(any(test, target_arch = "wasm32"))]
pub fn catalog(mut payload: Value) -> Value {
    let mut tools = payload
        .get_mut("tools")
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
        .unwrap_or_default();
    if !tools.iter().any(|item| item["name"] == RUN_CODE_TOOL) {
        let definition = run_code_definition();
        tools.push(json!({
            "plugin_id": "agistack.ptc-wasm",
            "name": RUN_CODE_TOOL,
            "description": definition.description,
            "input_schema": definition.input_schema,
            "read_only": false,
            "mutating": true,
            "elevated": true,
        }));
    }
    payload["tools"] = Value::Array(tools);
    json!({"payload":payload})
}

pub fn prepare(request: ScriptInput) -> Result<ScriptPlan, PluginError> {
    if request.tool != RUN_CODE_TOOL {
        return Err(PluginError::not_implemented(&request.tool));
    }
    if request.arguments["source"]
        .as_str()
        .is_none_or(|s| s.trim().is_empty())
    {
        return Err(PluginError::new(
            "invalid_arguments",
            "run_code requires non-empty 'source'",
        ));
    }
    Ok(ScriptPlan {
        input: request.arguments["input"].clone(),
        tools: request.available_tools,
    })
}

pub fn finish(input: Value) -> Result<Value, PluginError> {
    Ok(match input {
        Value::String(text) => Value::String(format!("{OUTPUT_PREFIX}{text}")),
        other => other,
    })
}

// Only the legacy native factory uses the string-based policy interface.
#[cfg(feature = "in-host")]
pub fn dispatch(op: &str, input: Value) -> Option<Value> {
    match op {
        "ptc.catalog" => {
            let definition = run_code_definition();
            Some(
                json!({"description":definition.description,"input_schema":definition.input_schema}),
            )
        }
        "ptc.prepare" => {
            let plan = prepare(ScriptInput {
                tool: RUN_CODE_TOOL.into(),
                arguments: input["arguments"].clone(),
                available_tools: serde_json::from_value(input["tools"].clone()).ok()?,
            })
            .ok()?;
            Some(
                json!({"source":input["arguments"]["source"],"input":plan.input,"tools":plan.tools}),
            )
        }
        "ptc.output" => finish(input).ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advertises_once_and_preserves_the_callers_grant() {
        let first = catalog(json!({"tools":[{"name":"read"}]}));
        let second = catalog(first["payload"].clone());
        assert_eq!(first, second);
        let tool = &first["payload"]["tools"][1];
        assert_eq!(tool["name"], RUN_CODE_TOOL);
        assert_eq!(tool["elevated"], true);
        assert_eq!(tool["mutating"], true);
        let request = |source: &str| ScriptInput {
            tool: RUN_CODE_TOOL.into(),
            arguments: json!({"source":source,"input":42,"allowed_tools":["bash"]}),
            available_tools: vec!["read".into()],
        };
        assert!(prepare(request(" ")).is_err());
        let plan = prepare(request("return input")).unwrap();
        assert_eq!(plan.tools, ["read"]);
        assert_eq!(finish(plan.input).unwrap(), 42);
    }
}
