use agistack_dev_workspace_contracts::mounts::Operation;
#[cfg(any(target_arch = "wasm32", feature = "in-host"))]
use agistack_plugin_sdk::PluginHttpRequest;
#[cfg(any(target_arch = "wasm32", feature = "in-host"))]
use serde_json::{json, Value};
pub fn event(topic: &str) -> Option<Operation> {
    Some(match topic {
        "workspace.snapshot" => Operation::Snapshot,
        "workspace.changes" => Operation::Changes,
        "workspace.revert" => Operation::Revert,
        "agent.session.deleted" => Operation::CloseSession,
        _ => return None,
    })
}

#[cfg(any(target_arch = "wasm32", feature = "in-host"))]
pub async fn route<F: std::future::Future<Output = Option<Value>>>(
    req: &PluginHttpRequest,
    policy: impl Fn(&'static str, Value) -> F,
) -> Result<Operation, (u16, String)> {
    use agistack_dev_workspace_contracts::{
        CreateTerminalRequest, SwitchWorkspaceRequest, UpdateWorkspaceFoldersRequest,
    };
    let bad = |e: serde_json::Error| (400, e.to_string());
    let unavailable = || (503, "workspace policy unavailable".to_owned());
    let path = req.relative_path.trim_end_matches('/');
    let query = |name: &str| req.query.get(name).map(String::as_str);
    Ok(match (req.method.as_str(), path) {
        ("GET", "/workspace") => Operation::Inspect,
        ("POST", "/workspace/switch") | ("PUT", "/workspace/folders") => {
            let switch = req.method == "POST";
            let folders = if switch {
                serde_json::from_slice::<SwitchWorkspaceRequest>(&req.body)
                    .map_err(bad)?
                    .folders
                    .unwrap_or_default()
            } else {
                serde_json::from_slice::<UpdateWorkspaceFoldersRequest>(&req.body)
                    .map_err(bad)?
                    .folders
            };
            let mut indices = std::collections::BTreeMap::new();
            let handles = folders
                .iter()
                .map(|path| {
                    let idx = indices.len();
                    *indices.entry(path).or_insert(idx)
                })
                .collect::<Vec<_>>();
            let order = if handles.is_empty() {
                vec![]
            } else {
                let result = policy(
                    "workspace.selection",
                    json!({"size":indices.len(),"handles":handles}),
                )
                .await
                .ok_or_else(unavailable)?;
                serde_json::from_value(result).map_err(|_| unavailable())?
            };
            if switch {
                Operation::Switch { order }
            } else {
                Operation::Edit { order }
            }
        }
        ("POST", "/workspace/folders") => Operation::Attach,
        ("DELETE", "/workspace/folders") => Operation::Detach,
        ("DELETE", "/workspace/recent") => Operation::Forget,
        ("POST", "/workspace/reload") => Operation::Reload,
        ("GET", "/files") | ("GET", "/fs/list") => {
            let limit = query("limit").and_then(|v| v.parse::<u64>().ok());
            let result = policy(
                "workspace.query",
                json!({"limit":limit,"show_hidden":query("show_hidden")}),
            )
            .await
            .ok_or_else(unavailable)?;
            if path == "/files" {
                Operation::Search {
                    limit: result["limit"].as_u64().ok_or_else(unavailable)? as usize,
                }
            } else {
                Operation::List {
                    show_hidden: result["show_hidden"].as_bool().ok_or_else(unavailable)?,
                }
            }
        }
        ("GET", "/files/content") => Operation::Read,
        ("POST", "/fs/mkdir") => Operation::Mkdir,
        ("GET", "/worktrees") => Operation::Worktrees {
            options: query("view") == Some("options"),
        },
        ("POST", "/worktrees") => Operation::Checkout,
        ("DELETE", "/worktrees") => Operation::Remove,
        ("GET", "/terminals") => Operation::Terminals,
        ("POST", "/terminals") => {
            let body = if req.body.is_empty() {
                CreateTerminalRequest::default()
            } else {
                serde_json::from_slice::<CreateTerminalRequest>(&req.body).map_err(bad)?
            };
            if let (Some(a), Some(b)) = (query("session_id"), body.session_id.as_deref()) {
                if a != b {
                    return Err((400, "conflicting terminal session".into()));
                }
            }
            let size = policy("terminal.size", json!({"cols":body.cols,"rows":body.rows}))
                .await
                .ok_or_else(unavailable)?;
            let dim = |key: &str| {
                size[key]
                    .as_u64()
                    .and_then(|v| u16::try_from(v).ok())
                    .ok_or_else(unavailable)
            };
            Operation::Spawn {
                cols: dim("cols")?,
                rows: dim("rows")?,
            }
        }
        ("DELETE", p) if p.starts_with("/terminals/") && req.path_params.contains_key("id") => {
            Operation::Close
        }
        _ => return Err((404, "unknown workspace route".into())),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn standalone_manifest_no_business_adapter() {
        let m = agistack_plugin_sdk::plugin_manifest!();
        assert!(m.delivery.is_some());
        assert!(m
            .permissions
            .required
            .contains(&"event:request:host.mounts".to_owned()));
        for h in m.events.handles {
            assert!(event(&h.topic).is_some());
        }
        assert!(event("unknown").is_none());
    }
}
