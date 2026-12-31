//! `agistack-lsp-mcp`: standalone MCP stdio sidecar exposing `agistack-lsp`
//! (4 closed read-only code intelligence operations) out-of-process.

use std::path::PathBuf;

use agistack_core::ports::{mcp_sidecar::SidecarCaller, ToolHost, ToolResult};
use agistack_lsp::{discovery, LspHost};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const PROTOCOL_VERSION: &str = "2025-03-26";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let instance = std::env::var("AGISTACK_MCP_INSTANCE_ID").ok();
    let workspace = parse_arg("--workspace")
        .or_else(|| std::env::var("AGISTACK_WORKSPACE_ROOT").ok())
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let revision = std::env::var("AGISTACK_WORKSPACE_REVISION")
        .ok()
        .and_then(|r| r.parse::<u64>().ok())
        .filter(|r| *r > 0);
    if instance.is_some() {
        let root = PathBuf::from(std::env::var("AGISTACK_WORKSPACE_ROOT")?);
        if revision.is_none()
            || !root.is_absolute()
            || workspace != root
            || root.canonicalize()? != std::env::current_dir()?.canonicalize()?
        {
            return Err("workspace binding unavailable".into());
        }
    }

    let command = parse_arg("--command")
        .or_else(|| std::env::var("AGISTACK_LSP_COMMAND").ok())
        .filter(|s| !s.trim().is_empty());
    let language = parse_arg("--language")
        .or_else(|| std::env::var("AGISTACK_LSP_LANGUAGE").ok())
        .filter(|s| !s.trim().is_empty());

    let pinned = command.is_some() || language.is_some();
    let choice = discovery::select(&workspace, command.as_deref(), language.as_deref());
    let mut hosts: std::collections::HashMap<String, LspHost> = std::collections::HashMap::new();
    let default_lang = choice.config.and_then(|config| {
        let lang = config.language_id.clone();
        LspHost::new(config).ok().map(|h| {
            hosts.insert(lang.clone(), h);
            lang
        })
    });
    // Only expose the basename, never arguments, working directory or the executable path.
    let status = json!({
        "language": choice.language, "executable":choice.executable,
        "state": if default_lang.is_none() && choice.state=="selected" {"workspace_unavailable"} else {choice.state},
    });

    let mut router = LspRouter {
        workspace: &workspace,
        pinned,
        default_lang: default_lang.as_deref(),
        hosts,
    };

    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut lines = BufReader::new(stdin).lines();

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(req_id) = req.get("id").cloned() else {
            continue;
        };
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        let response = if method == "tools/call"
            && instance.as_deref().is_some_and(|instance| {
                SidecarCaller::checked(&params, instance).is_none()
                    || params["_meta"]["agistack"]["workspace_revision"].as_u64() != revision
            }) {
            json!({"jsonrpc":"2.0","id":req_id,"result":{
                "isError":true,"content":[{"type":"text","text":"LSP workspace binding denied"}]
            }})
        } else {
            handle_rpc(&mut router, &status, req_id, method, params).await
        };
        let out = serde_json::to_string(&response)?;
        stdout.write_all(out.as_bytes()).await?;
        stdout.write_all(b"\n").await?;
        stdout.flush().await?;
    }
    Ok(())
}

fn parse_arg(flag: &str) -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == flag {
            return args.next();
        }
    }
    None
}

struct LspRouter<'a> {
    workspace: &'a std::path::Path,
    pinned: bool,
    default_lang: Option<&'a str>,
    hosts: std::collections::HashMap<String, LspHost>,
}

impl<'a> LspRouter<'a> {
    fn default_host(&self) -> Option<&LspHost> {
        self.default_lang.and_then(|lang| self.hosts.get(lang))
    }

    fn resolve_for_call(&mut self, arguments: &Value) -> Result<&LspHost, String> {
        if self.pinned {
            return self
                .default_host()
                .ok_or_else(|| "configured LSP server unavailable".into());
        }
        let file = arguments
            .get("file_path")
            .and_then(Value::as_str)
            .ok_or("file_path is required for LSP")?;
        let lang = discovery::language_for_file(std::path::Path::new(file))
            .ok_or("unsupported file type for automatic LSP selection")?;
        // The server chosen for tools/list is not a fallback for other languages.
        // Never open a document in the wrong server when its own program is missing.
        let entry = self.hosts.entry(lang.to_owned());
        match entry {
            std::collections::hash_map::Entry::Occupied(host) => Ok(host.into_mut()),
            std::collections::hash_map::Entry::Vacant(slot) => {
                let choice = discovery::select(self.workspace, None, Some(lang));
                let config = choice.config.ok_or_else(|| {
                    format!(
                        "LSP server unavailable for {lang}. Install {} on PATH and reconnect.",
                        choice.executable
                    )
                })?;
                let host = LspHost::new(config).map_err(|_| "LSP workspace unavailable")?;
                Ok(slot.insert(host))
            }
        }
    }
}

async fn handle_rpc(
    router: &mut LspRouter<'_>,
    status: &Value,
    id: Value,
    method: &str,
    params: Value,
) -> Value {
    match method {
        "initialize" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": PROTOCOL_VERSION,
                "_meta": {"agistack/program":status},
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "agistack-lsp-mcp", "version": env!("CARGO_PKG_VERSION") }
            }
        }),
        "tools/list" => {
            let tools: Vec<Value> = router
                .default_host()
                .and_then(|h| h.tool_definitions().ok())
                .unwrap_or_default()
                .into_iter()
                .map(|def| {
                    json!({
                        "name": def.name,
                        "description": def.description,
                        "inputSchema": def.input_schema,
                        "annotations": {
                            "readOnlyHint": true,
                            "destructiveHint": false,
                        }
                    })
                })
                .collect();
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": tools }
            })
        }
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let host = match router.resolve_for_call(&arguments) {
                Ok(host) => host,
                Err(message) => {
                    return json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "isError": true,
                            "content": [{ "type": "text", "text": message }]
                        }
                    })
                }
            };
            let raw_args = arguments.to_string();
            let res: Result<ToolResult, _> = host.call_with_content(name, &raw_args).await;
            match res {
                Ok(tr) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "isError": false,
                        "content": [{ "type": "text", "text": tr.output_json }]
                    }
                }),
                Err(err) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "isError": true,
                        "content": [{ "type": "text", "text": err.to_string() }]
                    }
                }),
            }
        }
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("unsupported method: {method}") }
        }),
    }
}
