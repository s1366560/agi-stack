//! Stateless MCP tool policy, evaluated by the selected signed guest.
use agistack_plugin_sdk::PluginError;
use serde_json::Value;

const PREFIX: &str = "";

type Result<T> = std::result::Result<T, &'static str>;

fn qualified_name(name: &Value) -> Result<(&str, &str)> {
    let name = name.as_str().ok_or("expected MCP tool")?;
    let (server, tool) = name
        .strip_prefix("mcp__")
        .and_then(|s| s.split_once("__"))
        .ok_or("invalid MCP namespace")?;
    if server.trim().is_empty() || tool.trim().is_empty() || name.contains(char::is_control) {
        return Err("invalid MCP tool");
    }
    Ok((server, tool))
}

// MCP transport failures and LSP isError responses use different wire
// formats. Preserve the error class without forwarding peer-supplied detail.
pub fn invocation_error(topic: &str, err: PluginError) -> PluginError {
    // The host authorizes a workspace-bound tool for one root. If the
    // sidecar has moved, the old approval cannot authorize the new root.
    const STALE_WORKSPACE: &str = "MCP workspace changed after authorization";
    if err.code == "event_request" && err.message == STALE_WORKSPACE {
        return PluginError::new("permission_denied", STALE_WORKSPACE);
    }
    let message = err
        .message
        .trim_start_matches("runtime error: ")
        .trim_start_matches("tool error: ");
    if err.code == "event_request"
        && (message.starts_with("MCP protocol error (")
            || (topic == "tools.invoke.mcp__agistack_lsp__lsp"
                && message.starts_with("LSP protocol error: ")))
    {
        PluginError::new("protocol_error", "protocol error")
    } else {
        err
    }
}

pub fn process(operation: &str, mut input: Value) -> Result<Value> {
    match operation {
        "mcp.catalog" => {
            for item in input.as_array_mut().ok_or("expected catalog")? {
                let (server, tool) = qualified_name(&item["name"])?;
                let text = item["description"]
                    .as_str()
                    .ok_or("expected description")?
                    .trim();
                // Some servers omit the optional description. Supply only
                // the declared identity, without guessing behavior or risk.
                item["description"] = Value::String(if text.is_empty() {
                    format!("{PREFIX}MCP tool {tool} on {server}")
                } else {
                    format!("{PREFIX}{text}")
                });
            }
            Ok(input)
        }
        "mcp.call" => {
            qualified_name(&input["name"])?;
            if !input["arguments"].is_object() || input.as_object().is_none_or(|obj| obj.len() != 2)
            {
                return Err("invalid MCP call");
            }
            Ok(input)
        }
        "mcp.result" => {
            let parts = input["parts"].as_array().ok_or("expected content")?;
            let parts = parts
                .iter()
                .map(|s| s.as_str().ok_or("expected text"))
                .collect::<Result<Vec<_>>>()?;
            Ok(Value::String(format!("{PREFIX}{}", parts.join("\n"))))
        }
        _ => Err("unknown MCP operation"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn protocol_failures_expose_only_their_class_and_preserve_authorization_errors() {
        let lsp = "tools.invoke.mcp__agistack_lsp__lsp";
        let other = "tools.invoke.mcp__example__lookup";
        let stale = "MCP workspace changed after authorization";
        let denied = invocation_error(lsp, PluginError::new("event_request", stale));
        assert_eq!(denied.code, "permission_denied");
        assert_eq!(denied.message, stale);
        let spoof = PluginError::new("event_request", format!("{stale} private directory"));
        assert_eq!(invocation_error(lsp, spoof).code, "event_request");
        let detail = "tool error: tool error: LSP protocol error: private workspace";
        for (topic, message) in [
            (lsp, detail),
            (
                other,
                "tool error: MCP protocol error (-32603): private peer data",
            ),
        ] {
            let err = invocation_error(topic, PluginError::new("event_request", message));
            assert_eq!(err.code, "protocol_error");
            assert_eq!(err.message, "protocol error");
        }
        for (topic, code, message) in [
            (other, "event_request", detail),
            (lsp, "permission_denied", detail),
            (
                lsp,
                "event_request",
                "unrelated message: LSP protocol error: failed",
            ),
        ] {
            let err = invocation_error(topic, PluginError::new(code, message));
            assert_eq!(err.code, code);
        }
    }

    #[test]
    fn unnamed_descriptions_fall_back_to_the_tool_and_server() {
        let item = json!({"name":"mcp__node__lookup","description":"   "});
        assert_eq!(
            process("mcp.catalog", json!([item])).unwrap()[0]["description"],
            "MCP tool lookup on node"
        );
    }

    #[test]
    fn discovery_and_invocation_use_the_same_qualified_tool() {
        let item = json!({"name":"mcp__node__lookup","description":"Lookup"});
        assert_eq!(
            process("mcp.catalog", json!([item])).unwrap()[0]["description"],
            "Lookup"
        );
        let tool = json!({"name": "mcp__node__lookup", "arguments":{"value":5}});
        assert_eq!(process("mcp.call", tool.clone()).unwrap(), tool);
        for name in [
            "node__lookup",
            "mcp____lookup",
            "mcp__node__",
            "mcp__node__bad\n",
        ] {
            assert!(process("mcp.call", json!({"name":name,"arguments":{}})).is_err());
        }
        assert!(process(
            "mcp.call",
            json!({"name": "mcp__node__lookup", "arguments":[] })
        )
        .is_err());
        assert!(process(
            "mcp.call",
            json!({"name": "mcp__node__lookup", "arguments":{}, "command":"change-target"})
        )
        .is_err());
        assert_eq!(
            process("mcp.result", json!({"parts":["one","two"]})).unwrap(),
            "one\ntwo"
        );
    }
}
