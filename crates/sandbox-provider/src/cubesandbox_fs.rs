//! CubeSandbox `envd` remote filesystem operations (`GET/POST /files`, ConnectRPC `/filesystem.Filesystem/*`)
//! routed strictly through `agistack-net-guard` with bounded response readers.

use std::time::Duration;

use agistack_net_guard::{read_response_bytes_strict, read_response_json_strict};
use agistack_runtime::{SandboxFsEntry, SandboxFsOp, SandboxFsRequest, SandboxFsResult};
use base64::Engine;
use serde_json::{json, Value};

use super::CubeSandboxProvider;
use crate::cubesandbox_client::{send_idempotent_with_retry, validate_cube_path_id};
use crate::cubesandbox_http::{
    classify_cube_http_error, map_net_guard_err, read_bounded_err_text, CubeEndpointScope,
    MAX_CUBE_FILE_BYTES, MAX_CUBE_JSON_BYTES,
};
use crate::provider::{SandboxProviderError, SandboxProviderResult};

const FS_OP_TIMEOUT: Duration = Duration::from_secs(30);

fn invalid_entry() -> SandboxProviderError {
    SandboxProviderError::Execution("invalid envd filesystem entry".into())
}

// ProtoJSON represents int64 sizes as decimal strings and can omit zero.
// Older envd responses and emulators use JSON numbers.
fn entry_size(entry: &Value) -> SandboxProviderResult<u64> {
    match entry.get("size") {
        None => Ok(0),
        Some(Value::String(value)) => value.parse().map_err(|_| invalid_entry()),
        Some(value) => value.as_u64().ok_or_else(invalid_entry),
    }
}

fn directory_entries(value: &Value, path: &str) -> SandboxProviderResult<Vec<SandboxFsEntry>> {
    let entries = match value.get("entries") {
        Some(Value::Array(entries)) => entries,
        None if value.as_object().is_some_and(|object| object.is_empty()) => return Ok(vec![]),
        _ => return Err(invalid_entry()),
    };
    entries
        .iter()
        .map(|entry| {
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(invalid_entry)?;
            let entry_path = entry
                .get("path")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("{}/{}", path.trim_end_matches('/'), name));
            let is_dir = entry
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t.to_ascii_lowercase().contains("dir"))
                || entry.get("isDir").and_then(Value::as_bool).unwrap_or(false);
            Ok(SandboxFsEntry {
                name: name.to_string(),
                path: entry_path,
                is_dir,
                size_bytes: entry_size(entry)?,
                modified_ms: 0,
            })
        })
        .collect()
}

impl CubeSandboxProvider {
    pub(super) async fn envd_fs_op(
        &self,
        sandbox_id: &str,
        req: SandboxFsRequest,
    ) -> SandboxProviderResult<SandboxFsResult> {
        let sandbox_id = validate_cube_path_id("sandbox_id", sandbox_id)?;
        let cfg = self.config();
        let scope = CubeEndpointScope::from_config(&cfg);
        let inst = self
            .cached_instance(sandbox_id)
            .ok_or_else(|| SandboxProviderError::NotFound(sandbox_id.to_string()))?;
        let (envd_base, virtual_host) = self.envd_route(&cfg, sandbox_id, None);
        let headers = self.envd_headers(&cfg, &virtual_host, inst.access_token.as_deref())?;
        let path = self.normalize_sandbox_path(&cfg, &req.path);

        match req.op {
            SandboxFsOp::ReadFile => {
                let file_limit = req
                    .max_bytes
                    .map(|limit| {
                        usize::try_from(limit)
                            .unwrap_or(MAX_CUBE_FILE_BYTES)
                            .min(MAX_CUBE_FILE_BYTES)
                    })
                    .unwrap_or(MAX_CUBE_FILE_BYTES);
                let url = format!("{}/files", envd_base.trim_end_matches('/'));
                let (client, validated_url) =
                    self.prepare_request(&url, &scope, FS_OP_TIMEOUT, file_limit)?;
                let resp = send_idempotent_with_retry(|| {
                    client
                        .get(validated_url.clone())
                        .headers(headers.clone())
                        .query(&[
                            ("path", path.as_str()),
                            ("username", cfg.process_user.as_str()),
                        ])
                        .send()
                })
                .await?;
                if resp.status().as_u16() == 404 {
                    return Ok(SandboxFsResult {
                        ok: false,
                        exists: false,
                        error: Some(format!("file not found: {path}")),
                        ..Default::default()
                    });
                }
                if !resp.status().is_success() {
                    let status = resp.status();
                    let err_body = read_bounded_err_text(resp).await;
                    return Err(classify_cube_http_error(
                        &self.provider_id,
                        "envd GET /files failed",
                        status,
                        Some(&err_body),
                    ));
                }
                let bytes = read_response_bytes_strict(resp, file_limit)
                    .await
                    .map_err(map_net_guard_err)?;
                let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
                Ok(SandboxFsResult {
                    ok: true,
                    exists: true,
                    is_dir: false,
                    size_bytes: bytes.len() as u64,
                    content_base64: Some(encoded),
                    ..Default::default()
                })
            }
            SandboxFsOp::WriteFile => {
                let raw = req.content_base64.as_deref().unwrap_or("");
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(raw)
                    .map_err(|e| SandboxProviderError::Execution(e.to_string()))?;
                let size_bytes = bytes.len() as u64;
                let url = format!("{}/files", envd_base.trim_end_matches('/'));
                let (client, validated_url) =
                    self.prepare_request(&url, &scope, FS_OP_TIMEOUT, MAX_CUBE_JSON_BYTES)?;
                let resp = client
                    .post(validated_url)
                    .headers(headers)
                    .query(&[
                        ("path", path.as_str()),
                        ("username", cfg.process_user.as_str()),
                    ])
                    .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                    .body(bytes)
                    .send()
                    .await
                    .map_err(|e| SandboxProviderError::Transport(e.to_string()))?;
                if !resp.status().is_success() {
                    let status = resp.status();
                    let err_body = read_bounded_err_text(resp).await;
                    return Err(classify_cube_http_error(
                        &self.provider_id,
                        "envd POST /files failed",
                        status,
                        Some(&err_body),
                    ));
                }
                Ok(SandboxFsResult {
                    ok: true,
                    exists: true,
                    is_dir: false,
                    size_bytes,
                    ..Default::default()
                })
            }
            SandboxFsOp::Stat | SandboxFsOp::Exists => {
                let url = format!(
                    "{}/filesystem.Filesystem/Stat",
                    envd_base.trim_end_matches('/')
                );
                let (client, validated_url) =
                    self.prepare_request(&url, &scope, FS_OP_TIMEOUT, MAX_CUBE_JSON_BYTES)?;
                let resp = client
                    .post(validated_url)
                    .headers(headers)
                    .basic_auth(&cfg.process_user, None::<&str>)
                    .json(&json!({ "path": path }))
                    .send()
                    .await
                    .map_err(|e| SandboxProviderError::Transport(e.to_string()))?;
                let status = resp.status();
                if status.as_u16() == 404 {
                    return Ok(SandboxFsResult {
                        ok: true,
                        exists: false,
                        ..Default::default()
                    });
                }
                if !status.is_success() {
                    let err_body = read_bounded_err_text(resp).await;
                    return Err(classify_cube_http_error(
                        &self.provider_id,
                        "envd Stat failed",
                        status,
                        Some(&err_body),
                    ));
                }
                let val: Value = read_response_json_strict(resp, MAX_CUBE_JSON_BYTES)
                    .await
                    .map_err(map_net_guard_err)?;
                let entry = val.get("entry").unwrap_or(&val);
                if !["type", "isDir", "size", "name", "path"]
                    .iter()
                    .any(|key| entry.get(*key).is_some())
                {
                    return Err(invalid_entry());
                }
                let is_dir = entry.get("type").and_then(Value::as_str).is_some_and(|t| {
                    t.eq_ignore_ascii_case("dir") || t.eq_ignore_ascii_case("file_type_directory")
                }) || entry.get("isDir").and_then(Value::as_bool).unwrap_or(false);
                let size_bytes = entry_size(entry)?;
                Ok(SandboxFsResult {
                    ok: true,
                    exists: true,
                    is_dir,
                    size_bytes,
                    ..Default::default()
                })
            }
            SandboxFsOp::ListDir => {
                let url = format!(
                    "{}/filesystem.Filesystem/ListDir",
                    envd_base.trim_end_matches('/')
                );
                let (client, validated_url) =
                    self.prepare_request(&url, &scope, FS_OP_TIMEOUT, MAX_CUBE_JSON_BYTES)?;
                let resp = client
                    .post(validated_url)
                    .headers(headers)
                    .basic_auth(&cfg.process_user, None::<&str>)
                    .json(&json!({ "path": path, "depth": if req.recursive { 8 } else { 1 } }))
                    .send()
                    .await
                    .map_err(|e| SandboxProviderError::Transport(e.to_string()))?;
                if !resp.status().is_success() {
                    let status = resp.status();
                    let err_body = read_bounded_err_text(resp).await;
                    return Err(classify_cube_http_error(
                        &self.provider_id,
                        "envd ListDir failed",
                        status,
                        Some(&err_body),
                    ));
                }
                let val: Value = read_response_json_strict(resp, MAX_CUBE_JSON_BYTES)
                    .await
                    .map_err(map_net_guard_err)?;
                let entries = directory_entries(&val, &path)?;
                Ok(SandboxFsResult {
                    ok: true,
                    exists: true,
                    is_dir: true,
                    entries,
                    ..Default::default()
                })
            }
            SandboxFsOp::Mkdir => {
                let url = format!(
                    "{}/filesystem.Filesystem/MakeDir",
                    envd_base.trim_end_matches('/')
                );
                let (client, validated_url) =
                    self.prepare_request(&url, &scope, FS_OP_TIMEOUT, MAX_CUBE_JSON_BYTES)?;
                let resp = client
                    .post(validated_url)
                    .headers(headers)
                    .basic_auth(&cfg.process_user, None::<&str>)
                    .json(&json!({ "path": path }))
                    .send()
                    .await
                    .map_err(|e| SandboxProviderError::Transport(e.to_string()))?;
                if !resp.status().is_success() {
                    let status = resp.status();
                    let err_body = read_bounded_err_text(resp).await;
                    return Err(classify_cube_http_error(
                        &self.provider_id,
                        "envd MakeDir failed",
                        status,
                        Some(&err_body),
                    ));
                }
                Ok(SandboxFsResult {
                    ok: true,
                    exists: true,
                    is_dir: true,
                    ..Default::default()
                })
            }
            SandboxFsOp::Delete => {
                let url = format!(
                    "{}/filesystem.Filesystem/Remove",
                    envd_base.trim_end_matches('/')
                );
                let (client, validated_url) =
                    self.prepare_request(&url, &scope, FS_OP_TIMEOUT, MAX_CUBE_JSON_BYTES)?;
                let resp = client
                    .post(validated_url)
                    .headers(headers)
                    .basic_auth(&cfg.process_user, None::<&str>)
                    .json(&json!({ "path": path }))
                    .send()
                    .await
                    .map_err(|e| SandboxProviderError::Transport(e.to_string()))?;
                if !resp.status().is_success() && resp.status().as_u16() != 404 {
                    let status = resp.status();
                    let err_body = read_bounded_err_text(resp).await;
                    return Err(classify_cube_http_error(
                        &self.provider_id,
                        "envd Remove failed",
                        status,
                        Some(&err_body),
                    ));
                }
                Ok(SandboxFsResult {
                    ok: true,
                    exists: false,
                    ..Default::default()
                })
            }
        }
    }
}
