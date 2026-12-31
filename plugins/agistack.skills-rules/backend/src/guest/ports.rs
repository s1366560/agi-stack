//! Typed clients over Host ports (`host.workspace_fs`, `host.plugin_assets`),
//! tenant KV overrides, and `agent.command.authorize` for standalone Wasm.
use std::collections::BTreeMap;

use agistack_agent_runtime_contracts::{AGENT_RUNTIME_PLUGIN_ID, TOPIC_AGENT_CMD_AUTHORIZE};
use agistack_plugin_sdk::{GuestHostApi, PluginError, PluginHttpResponse};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub(super) const HOST_WORKSPACE_FS: &str = "host.workspace_fs";
pub(super) const HOST_PLUGIN_ASSETS: &str = "host.plugin_assets";
pub(super) const OVERRIDES_KEY: &str = "skill-overrides-v1";
pub(super) const NS_RUNTIME_SKILLS: &str = "skills.runtime";
pub(super) const NS_SKILL_PROVIDERS: &str = "skills.providers";
pub(super) const MAX_SKILL_BYTES: usize = 256 * 1024;
pub(super) const MAX_RULE_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone, Deserialize)]
pub(super) struct RootDescriptor {
    pub root_index: usize,
    pub name: String,
    pub display_path: String,
    #[serde(default)]
    pub workspace_token: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct RootsReply {
    #[serde(default)]
    pub roots: Vec<RootDescriptor>,
    #[serde(default)]
    pub revision: u32,
    #[serde(default)]
    pub dynamic: bool,
    #[serde(default)]
    pub is_cloud: bool,
    #[serde(default)]
    pub is_primary_active: bool,
    #[serde(default)]
    pub caller_superadmin: bool,
    #[serde(default)]
    pub check_roots_match_active: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct DirEntry {
    pub name: String,
    pub rel_path: String,
    pub is_dir: bool,
    pub is_file: bool,
    pub canonical_path: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct ListDirReply {
    #[serde(default)]
    pub exists: bool,
    #[serde(default)]
    pub entries: Vec<DirEntry>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct ReadTextReply {
    #[serde(default)]
    pub exists: bool,
    #[serde(default)]
    pub file_too_large: bool,
    #[serde(default)]
    pub read_error: bool,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub canonical_path: String,
    #[serde(default)]
    pub canonical_key: String,
    #[serde(default)]
    pub file_version: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct AssetMount {
    pub mount_id: String,
    pub owner_plugin: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct ProviderMeta {
    pub provider_key: String,
    pub provider_id: String,
    pub rank: i32,
    pub order: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct TenantOverrides {
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub toggles: BTreeMap<String, bool>,
}

#[derive(Debug, Clone)]
pub(super) struct FsTarget {
    pub scope: &'static str,
    pub session_id: Option<String>,
    pub selection: Option<Value>,
}

impl FsTarget {
    pub fn active() -> Self {
        Self {
            scope: "active_workspace",
            session_id: None,
            selection: None,
        }
    }

    pub fn session_call() -> Self {
        Self {
            scope: "session_call",
            session_id: None,
            selection: None,
        }
    }

    pub fn session(sid: String) -> Self {
        Self {
            scope: "session",
            session_id: Some(sid),
            selection: None,
        }
    }

    pub fn selection(sel: Value) -> Self {
        Self {
            scope: "selection",
            session_id: None,
            selection: Some(sel),
        }
    }

    pub fn user_home() -> Self {
        Self {
            scope: "user_home",
            session_id: None,
            selection: None,
        }
    }

    fn apply(&self, body: &mut Value) {
        body["scope"] = json!(self.scope);
        if let Some(sid) = &self.session_id {
            body["session_id"] = json!(sid);
        }
        if let Some(sel) = &self.selection {
            body["selection"] = sel.clone();
        }
    }
}

pub(super) fn json_response(status: u16, body: Value) -> PluginHttpResponse {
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

pub(super) fn error_response(status: u16, message: impl Into<String>) -> PluginHttpResponse {
    json_response(status, json!({ "error": message.into() }))
}

pub(super) fn map_err_to_http(err: PluginError) -> PluginHttpResponse {
    if err.code == "permission_denied" {
        return error_response(403, err.message);
    }
    let lower = err.message.to_ascii_lowercase();
    if lower.contains("not found") {
        error_response(404, err.message)
    } else if lower.contains("invalid workspace selection") || lower.contains("does not exist") {
        error_response(400, err.message)
    } else {
        error_response(503, err.message)
    }
}

pub(super) async fn authorize_existing_session(
    host: &GuestHostApi,
    sid: &str,
) -> Result<(), PluginHttpResponse> {
    host.events_request_to(
        AGENT_RUNTIME_PLUGIN_ID,
        TOPIC_AGENT_CMD_AUTHORIZE,
        json!({ "session_id": sid, "create_if_missing": false }),
    )
    .await
    .map(|_| ())
    .map_err(map_err_to_http)
}

pub(super) async fn fs_roots(
    host: &GuestHostApi,
    target: &FsTarget,
    check_roots: Vec<String>,
) -> Result<RootsReply, PluginError> {
    let mut body = json!({ "op": "roots" });
    target.apply(&mut body);
    if !check_roots.is_empty() {
        body["check_roots"] = json!(check_roots);
    }
    let reply = host.events_request(HOST_WORKSPACE_FS, body).await?;
    serde_json::from_value(reply)
        .map_err(|e| PluginError::new("invalid_reply", format!("invalid roots reply: {e}")))
}

pub(super) async fn fs_list_dir(
    host: &GuestHostApi,
    target: &FsTarget,
    root_index: usize,
    rel_path: &str,
    symlink_policy: &str,
) -> Result<ListDirReply, PluginError> {
    let mut body = json!({
        "op": "list_dir",
        "root_index": root_index,
        "rel_path": rel_path,
        "symlink_policy": symlink_policy,
    });
    target.apply(&mut body);
    let reply = host.events_request(HOST_WORKSPACE_FS, body).await?;
    serde_json::from_value(reply)
        .map_err(|e| PluginError::new("invalid_reply", format!("invalid list_dir reply: {e}")))
}

pub(super) async fn fs_list_tree(
    host: &GuestHostApi,
    target: &FsTarget,
    root_index: usize,
    rel_path: &str,
) -> Result<ListDirReply, PluginError> {
    let mut body = json!({
        "op": "list_tree",
        "root_index": root_index,
        "rel_path": rel_path,
        "symlink_policy": "reject",
    });
    target.apply(&mut body);
    let reply = host.events_request(HOST_WORKSPACE_FS, body).await?;
    serde_json::from_value(reply)
        .map_err(|e| PluginError::new("invalid_reply", format!("invalid list_tree reply: {e}")))
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ReadBatchOpts<'a> {
    pub max_bytes: usize,
    pub truncate: bool,
    pub include_file_version: bool,
    pub symlink_policy: &'a str,
}

pub(super) async fn fs_read_text(
    host: &GuestHostApi,
    target: &FsTarget,
    root_index: usize,
    rel_path: &str,
    opts: ReadBatchOpts<'_>,
) -> Result<ReadTextReply, PluginError> {
    let mut body = json!({
        "op": "read_text",
        "root_index": root_index,
        "rel_path": rel_path,
        "max_bytes": opts.max_bytes,
        "truncate": opts.truncate,
        "include_file_version": opts.include_file_version,
        "symlink_policy": opts.symlink_policy,
    });
    target.apply(&mut body);
    let reply = host.events_request(HOST_WORKSPACE_FS, body).await?;
    serde_json::from_value(reply)
        .map_err(|e| PluginError::new("invalid_reply", format!("invalid read_text reply: {e}")))
}

#[derive(Debug, Clone, Deserialize)]
struct ReadTextBatchReply {
    #[serde(default)]
    results: Vec<ReadTextReply>,
    #[serde(default)]
    next_index: usize,
}

pub(super) async fn fs_read_text_batch(
    host: &GuestHostApi,
    target: &FsTarget,
    root_index: usize,
    rel_paths: &[String],
    opts: ReadBatchOpts<'_>,
) -> Result<Vec<ReadTextReply>, PluginError> {
    const CHUNK_SIZE: usize = 256;
    let mut out = Vec::with_capacity(rel_paths.len());
    let mut offset = 0usize;
    while offset < rel_paths.len() {
        let end = (offset + CHUNK_SIZE).min(rel_paths.len());
        let chunk = &rel_paths[offset..end];
        let mut body = json!({
            "op": "read_text_batch",
            "root_index": root_index,
            "rel_paths": chunk,
            "max_bytes": opts.max_bytes,
            "truncate": opts.truncate,
            "include_file_version": opts.include_file_version,
            "symlink_policy": opts.symlink_policy,
        });
        target.apply(&mut body);
        let reply = host.events_request(HOST_WORKSPACE_FS, body).await?;
        let parsed: ReadTextBatchReply = serde_json::from_value(reply).map_err(|e| {
            PluginError::new(
                "invalid_reply",
                format!("invalid read_text_batch reply: {e}"),
            )
        })?;
        if parsed.next_index == 0
            || parsed.next_index > chunk.len()
            || parsed.results.len() != parsed.next_index
        {
            return Err(PluginError::new(
                "invalid_reply",
                "read_text_batch returned invalid progress",
            ));
        }
        out.extend(parsed.results);
        offset += parsed.next_index;
    }
    Ok(out)
}

pub(super) async fn assets_list_mounts(host: &GuestHostApi, kind: &str) -> Vec<AssetMount> {
    let Ok(reply) = host
        .events_request(
            HOST_PLUGIN_ASSETS,
            json!({ "op": "list_mounts", "kind": kind }),
        )
        .await
    else {
        return Vec::new();
    };
    serde_json::from_value(reply["mounts"].clone()).unwrap_or_default()
}

pub(super) async fn assets_list_dir(
    host: &GuestHostApi,
    mount_id: &str,
    rel_path: &str,
) -> Result<ListDirReply, PluginError> {
    let reply = host
        .events_request(
            HOST_PLUGIN_ASSETS,
            json!({ "op": "list_dir", "mount_id": mount_id, "rel_path": rel_path }),
        )
        .await?;
    serde_json::from_value(reply)
        .map_err(|e| PluginError::new("invalid_reply", format!("invalid asset list_dir: {e}")))
}

pub(super) async fn assets_list_tree(
    host: &GuestHostApi,
    mount_id: &str,
    rel_path: &str,
) -> Result<ListDirReply, PluginError> {
    let reply = host
        .events_request(
            HOST_PLUGIN_ASSETS,
            json!({ "op": "list_tree", "mount_id": mount_id, "rel_path": rel_path }),
        )
        .await?;
    serde_json::from_value(reply)
        .map_err(|e| PluginError::new("invalid_reply", format!("invalid asset list_tree: {e}")))
}

pub(super) async fn assets_read_text(
    host: &GuestHostApi,
    mount_id: &str,
    rel_path: &str,
    max_bytes: usize,
    truncate: bool,
) -> Result<ReadTextReply, PluginError> {
    let reply = host
        .events_request(
            HOST_PLUGIN_ASSETS,
            json!({
                "op": "read_text",
                "mount_id": mount_id,
                "rel_path": rel_path,
                "max_bytes": max_bytes,
                "truncate": truncate,
            }),
        )
        .await?;
    serde_json::from_value(reply)
        .map_err(|e| PluginError::new("invalid_reply", format!("invalid asset read_text: {e}")))
}

pub(super) async fn load_overrides(host: &GuestHostApi) -> TenantOverrides {
    match host.storage_get(OVERRIDES_KEY).await {
        Ok(Some(val)) => serde_json::from_value(val).unwrap_or_default(),
        _ => TenantOverrides::default(),
    }
}
