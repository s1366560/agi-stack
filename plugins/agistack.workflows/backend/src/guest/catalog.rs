//! Workflow definition discovery across `storage:shared_catalog:self`,
//! `host.plugin_assets` (`kind = "workflows"`), and `host.workspace_fs`
//! (`.agents/workflows/*.{yaml,yml,json}`), plus session authorization.
use std::collections::BTreeMap;

use agistack_agent_runtime_contracts::{
    validate_session_id, AGENT_RUNTIME_PLUGIN_ID, TOPIC_AGENT_CMD_AUTHORIZE,
};
use agistack_plugin_sdk::{
    AbiHostRuntimeInfo, GuestHostApi, PluginError, PluginHttpRequest, PluginHttpResponse,
};
use agistack_workflows_contracts::{WorkflowDefinition, WorkflowSummaryDto};
use serde::Deserialize;
use serde_json::{json, Value};

pub(super) const HOST_WORKSPACE_FS: &str = "host.workspace_fs";
pub(super) const HOST_PLUGIN_ASSETS: &str = "host.plugin_assets";
pub(super) const HOST_TASK: &str = "host.task";
pub(super) const CATALOG_PREFIX: &str = "wf:def:";
const MAX_WORKFLOW_FILE_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone)]
pub(super) struct SessionAuth {
    pub tenant_id: String,
    pub session_identity: String,
    pub session_generation: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
struct RootDescriptor {
    root_index: usize,
    display_path: String,
}

#[derive(Debug, Clone, Deserialize)]
struct RootsReply {
    #[serde(default)]
    roots: Vec<RootDescriptor>,
}

#[derive(Debug, Clone, Deserialize)]
struct DirEntry {
    name: String,
    rel_path: String,
    is_file: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct ListDirReply {
    #[serde(default)]
    exists: bool,
    #[serde(default)]
    entries: Vec<DirEntry>,
}

#[derive(Debug, Clone, Deserialize)]
struct ReadTextReply {
    #[serde(default)]
    exists: bool,
    #[serde(default)]
    file_too_large: bool,
    #[serde(default)]
    content: String,
}

#[derive(Debug, Clone, Deserialize)]
struct AssetMount {
    mount_id: String,
}

pub(super) fn summary(def: WorkflowDefinition) -> WorkflowSummaryDto {
    WorkflowSummaryDto {
        id: def.id,
        name: def.name,
        description: def.description,
        step_count: def.steps.len(),
        steps: def.steps.iter().map(|s| json!(s)).collect(),
    }
}

pub(super) fn json_response(status: u16, value: Value) -> PluginHttpResponse {
    PluginHttpResponse {
        status,
        headers: [
            ("content-type".to_owned(), "application/json".to_owned()),
            ("cache-control".to_owned(), "no-store".to_owned()),
        ]
        .into(),
        body: serde_json::to_vec(&value).unwrap_or_default(),
    }
}

pub(super) fn error_response(status: u16, message: impl Into<String>) -> PluginHttpResponse {
    json_response(status, json!({ "error": message.into() }))
}

pub(super) fn map_err_to_http(err: &PluginError) -> PluginHttpResponse {
    let lower = err.message.to_ascii_lowercase();
    if err.code == "permission_denied" || lower.contains("forbidden") || lower.contains("denied") {
        error_response(403, err.message.clone())
    } else if err.code == "not_found" || lower.contains("not found") {
        error_response(404, err.message.clone())
    } else if err.code == "conflict" {
        error_response(409, err.message.clone())
    } else if err.code == "invalid_request" || lower.contains("invalid") {
        error_response(400, err.message.clone())
    } else {
        error_response(503, err.message.clone())
    }
}

pub(super) async fn is_superadmin(host: &GuestHostApi, req: &PluginHttpRequest) -> bool {
    req.principal.role.eq_ignore_ascii_case("superadmin")
        || host
            .check_principal_permission("platform:superadmin")
            .await
            .unwrap_or(false)
}

pub(super) async fn authorize_session(
    host: &GuestHostApi,
    sid: &str,
    create_if_missing: bool,
) -> Result<SessionAuth, PluginError> {
    if validate_session_id(sid).is_err() {
        return Err(PluginError::new("invalid_request", "invalid session_id"));
    }
    let reply = host
        .events_request_to(
            AGENT_RUNTIME_PLUGIN_ID,
            TOPIC_AGENT_CMD_AUTHORIZE,
            json!({
                "session_id": sid,
                "create_if_missing": create_if_missing,
            }),
        )
        .await?;
    let returned_sid = reply["session_id"].as_str().unwrap_or("");
    let tenant_id = reply["tenant_id"].as_str().unwrap_or("").to_owned();
    let session_identity = reply["session_identity"].as_str().unwrap_or("").to_owned();
    if returned_sid != sid || tenant_id.is_empty() || session_identity.is_empty() {
        return Err(PluginError::new("conflict", "workflow session unavailable"));
    }
    let session_generation = reply["session_generation"].as_i64().filter(|&g| g > 0);
    Ok(SessionAuth {
        tenant_id,
        session_identity,
        session_generation,
    })
}

pub(super) async fn resolve_session_roots(
    host: &GuestHostApi,
    sid: &str,
    info: &AbiHostRuntimeInfo,
    admin: bool,
) -> Result<Vec<(usize, String)>, PluginError> {
    if info.profile == "cloud" && !admin {
        return Ok(Vec::new());
    }
    let reply = host
        .events_request(
            HOST_WORKSPACE_FS,
            json!({
                "op": "roots",
                "scope": "session",
                "session_id": sid,
                "create_if_missing": false,
            }),
        )
        .await;
    match reply {
        Ok(val) => {
            let parsed: RootsReply =
                serde_json::from_value(val).unwrap_or(RootsReply { roots: Vec::new() });
            Ok(parsed
                .roots
                .into_iter()
                .map(|r| (r.root_index, r.display_path))
                .collect())
        }
        // Fail open to empty workspace roots only if host.workspace_fs is unavailable
        // (e.g. minimal standalone test harness), never on explicit permission denial.
        Err(err) if err.code == "permission_denied" => Err(err),
        Err(_) => Ok(Vec::new()),
    }
}

fn parse_workflow_file(name: &str, content: &str) -> Option<WorkflowDefinition> {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".json") {
        serde_json::from_str(content).ok()
    } else if lower.ends_with(".yaml") || lower.ends_with(".yml") {
        serde_yaml::from_str(content).ok()
    } else {
        None
    }
}

async fn load_workspace_defs(
    host: &GuestHostApi,
    scope: &str,
    sid: Option<&str>,
    roots: &[(usize, String)],
) -> Vec<WorkflowDefinition> {
    let mut out = Vec::new();
    // Additional folders first, primary folder (index 0) last so primary wins on duplicate ID.
    for &(root_index, _) in roots.iter().rev() {
        let mut list_req = json!({
            "op": "list_dir",
            "scope": scope,
            "root_index": root_index,
            "rel_path": ".agents/workflows",
            "symlink_policy": "reject",
        });
        if let Some(s) = sid {
            list_req["session_id"] = json!(s);
        }
        let Ok(list_val) = host.events_request(HOST_WORKSPACE_FS, list_req).await else {
            continue;
        };
        let Ok(list) = serde_json::from_value::<ListDirReply>(list_val) else {
            continue;
        };
        if !list.exists {
            continue;
        }
        let mut entries: Vec<DirEntry> = list.entries.into_iter().filter(|e| e.is_file).collect();
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        for entry in entries {
            let lower = entry.name.to_ascii_lowercase();
            if !(lower.ends_with(".yaml") || lower.ends_with(".yml") || lower.ends_with(".json")) {
                continue;
            }
            let mut read_req = json!({
                "op": "read_text",
                "scope": scope,
                "root_index": root_index,
                "rel_path": entry.rel_path,
                "max_bytes": MAX_WORKFLOW_FILE_BYTES,
                "truncate": false,
                "include_file_version": false,
                "symlink_policy": "reject",
            });
            if let Some(s) = sid {
                read_req["session_id"] = json!(s);
            }
            let Ok(read_val) = host.events_request(HOST_WORKSPACE_FS, read_req).await else {
                continue;
            };
            let Ok(read) = serde_json::from_value::<ReadTextReply>(read_val) else {
                continue;
            };
            if read.exists && !read.file_too_large {
                if let Some(def) = parse_workflow_file(&entry.name, &read.content) {
                    out.push(def);
                }
            }
        }
    }
    out
}

async fn load_plugin_asset_defs(host: &GuestHostApi) -> Vec<WorkflowDefinition> {
    let Ok(mounts_val) = host
        .events_request(
            HOST_PLUGIN_ASSETS,
            json!({ "op": "list_mounts", "kind": "workflows" }),
        )
        .await
    else {
        return Vec::new();
    };
    let mounts: Vec<AssetMount> =
        serde_json::from_value(mounts_val["mounts"].clone()).unwrap_or_default();
    let mut out = Vec::new();
    for mount in mounts {
        let Ok(list_val) = host
            .events_request(
                HOST_PLUGIN_ASSETS,
                json!({ "op": "list_dir", "mount_id": mount.mount_id, "rel_path": "" }),
            )
            .await
        else {
            continue;
        };
        let Ok(list) = serde_json::from_value::<ListDirReply>(list_val) else {
            continue;
        };
        if !list.exists {
            continue;
        }
        let mut entries: Vec<DirEntry> = list.entries.into_iter().filter(|e| e.is_file).collect();
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        for entry in entries {
            let lower = entry.name.to_ascii_lowercase();
            if !(lower.ends_with(".yaml") || lower.ends_with(".yml") || lower.ends_with(".json")) {
                continue;
            }
            let Ok(read_val) = host
                .events_request(
                    HOST_PLUGIN_ASSETS,
                    json!({
                        "op": "read_text",
                        "mount_id": mount.mount_id,
                        "rel_path": entry.rel_path,
                        "max_bytes": MAX_WORKFLOW_FILE_BYTES,
                    }),
                )
                .await
            else {
                continue;
            };
            let Ok(read) = serde_json::from_value::<ReadTextReply>(read_val) else {
                continue;
            };
            if read.exists && !read.file_too_large {
                if let Some(def) = parse_workflow_file(&entry.name, &read.content) {
                    out.push(def);
                }
            }
        }
    }
    out
}

async fn load_shared_catalog_defs(host: &GuestHostApi) -> Vec<WorkflowDefinition> {
    let Ok(keys) = host.shared_catalog_list(CATALOG_PREFIX).await else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for key in keys {
        if let Ok(Some(val)) = host.shared_catalog_get(&key).await {
            if let Ok(def) = serde_json::from_value::<WorkflowDefinition>(val) {
                out.push(def);
            }
        }
    }
    out
}

/// Resolve all workflow definitions visible to this request, merging
/// shared_catalog -> plugin_assets -> workspace `.agents/workflows/*`.
pub(super) async fn load_scoped_definitions(
    host: &GuestHostApi,
    sid: Option<&str>,
    roots: &[(usize, String)],
    include_active_workspace: bool,
) -> BTreeMap<String, WorkflowDefinition> {
    let mut defs = BTreeMap::new();
    for def in load_shared_catalog_defs(host).await {
        defs.insert(def.id.clone(), def);
    }
    for def in load_plugin_asset_defs(host).await {
        defs.insert(def.id.clone(), def);
    }
    if let Some(session_id) = sid {
        for def in load_workspace_defs(host, "session", Some(session_id), roots).await {
            defs.insert(def.id.clone(), def);
        }
    } else if include_active_workspace {
        if let Ok(val) = host
            .events_request(
                HOST_WORKSPACE_FS,
                json!({ "op": "roots", "scope": "active_workspace" }),
            )
            .await
        {
            let parsed: RootsReply =
                serde_json::from_value(val).unwrap_or(RootsReply { roots: Vec::new() });
            let active: Vec<(usize, String)> = parsed
                .roots
                .into_iter()
                .map(|r| (r.root_index, r.display_path))
                .collect();
            for def in load_workspace_defs(host, "active_workspace", None, &active).await {
                defs.insert(def.id.clone(), def);
            }
        }
    }
    defs
}

pub(super) async fn create_global_workflow(
    host: &GuestHostApi,
    def: &WorkflowDefinition,
) -> Result<(), PluginHttpResponse> {
    // Never shadow a mounted plugin or workspace workflow definition.
    let existing = load_scoped_definitions(host, None, &[], true).await;
    if existing.contains_key(&def.id) {
        return Err(error_response(409, "workflow ID already exists"));
    }
    let key = format!("{CATALOG_PREFIX}{}", def.id);
    match host.shared_catalog_create_if_absent(&key, json!(def)).await {
        Ok(()) => Ok(()),
        Err(err) if err.code == "conflict" => {
            Err(error_response(409, "workflow ID already exists"))
        }
        Err(err) => Err(map_err_to_http(&err)),
    }
}
