use serde_json::{json, Value};
use std::io::{self, BufRead, Write};

fn respond(request: &Value) -> Option<Value> {
    // MCP notifications have no response.
    let id = request.get("id")?;
    let params = &request["params"];
    let result = match request["method"].as_str() {
        Some("initialize") => json!({
            "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2024-11-05"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "restricted-echo-mcp", "version": env!("CARGO_PKG_VERSION")}
        }),
        Some("ping") => json!({}),
        Some("tools/list") => json!({"tools": [{
            "name": "echo", "description": "Return the provided text.",
            "annotations": {"readOnlyHint": true, "destructiveHint": false},
            "inputSchema": {"type":"object", "properties":{"text":{"type":"string"}}, "required":["text"]}
        }]}),
        Some("tools/call")
            if params["name"] == "echo" && params["arguments"]["text"].is_string() =>
        {
            json!({"content": [{"type":"text", "text": params["arguments"]["text"]}]})
        }
        method => {
            let (code, message) = if method == Some("tools/call") {
                (-32602, "Expected echo with string argument text")
            } else {
                (-32601, "Unknown method")
            };
            return Some(
                json!({"jsonrpc":"2.0", "id":id, "error":{"code":code, "message":message}}),
            );
        }
    };
    Some(json!({"jsonrpc":"2.0", "id":id, "result":result}))
}

fn main() -> io::Result<()> {
    let mut output = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line?)?;
        if let Some(reply) = respond(&request) {
            writeln!(output, "{reply}")?;
            output.flush()?;
        }
    }
    Ok(())
}
