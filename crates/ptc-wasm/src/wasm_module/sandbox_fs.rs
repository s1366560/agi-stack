//! Host-side confined, session-authorized, non-provisioning, RAM-bounded handler for Wasm
//! guest `sandbox_fs_read_file` host calls (NEW-C1, NEW-I3).

use agistack_plugin_abi as abi;
use agistack_runtime::{
    current_session_invocation, sanitize_confined_workspace_path, PrincipalContext, RuntimeError,
    SandboxFsOp, SandboxFsRequest, ScopedHostApi,
};
use serde::Deserialize;
use serde_json::{json, Value};
use wasmtime::{Error, Result};

use super::MIB;

/// Maximum raw file size readable by a Wasm guest via `sandbox_fs_read_file` (768 KiB raw ->
/// <= 1 MiB base64 payload, preventing Host RAM amplification prior to base64 framing).
pub(super) const MAX_GUEST_SANDBOX_READ_BYTES: u64 = 768 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SandboxReadFileReq {
    #[serde(default)]
    session_id: Option<String>,
    path: String,
}

fn map_fs_err(err: RuntimeError) -> abi::PluginError {
    match err {
        RuntimeError::PermissionDenied { .. } => {
            abi::PluginError::new("permission_denied", "host operation failed")
        }
        other => abi::PluginError::new("sandbox_fs_read_file", other.to_string()),
    }
}

/// Strictly authorize `req_sid` against the active caller principal / session invocation.
fn authorize_guest_session_read(
    principal: &PrincipalContext,
    req_sid: &str,
) -> std::result::Result<(), abi::PluginError> {
    let bound_session = principal.user_id.strip_prefix("session:");
    if let Some(bound_sid) = bound_session {
        if bound_sid.is_empty() || req_sid != bound_sid {
            return Err(abi::PluginError::new(
                "permission_denied",
                "sandbox_fs_read_file session_id does not match caller session",
            ));
        }
    }
    let active_inv = current_session_invocation();
    if let Some(ref inv) = active_inv {
        if !principal.is_platform_superadmin() && req_sid != inv.session_id {
            return Err(abi::PluginError::new(
                "permission_denied",
                "sandbox_fs_read_file session_id does not match active session invocation",
            ));
        }
    }
    if bound_session.is_none() && active_inv.is_none() && !principal.is_platform_superadmin() {
        return Err(abi::PluginError::new(
            "permission_denied",
            "sandbox_fs_read_file requires an active session binding or platform superadmin",
        ));
    }
    Ok(())
}

pub(super) async fn handle_sandbox_fs_read_file(
    host: &ScopedHostApi,
    principal: &PrincipalContext,
    raw: &[u8],
) -> Result<std::result::Result<Value, abi::PluginError>> {
    let req: SandboxReadFileReq = serde_json::from_slice(raw)
        .map_err(|_| Error::msg("invalid sandbox_fs_read_file request"))?;

    let Some(req_sid) = req
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(Err(abi::PluginError::new(
            "permission_denied",
            "sandbox_fs_read_file requires an explicit non-empty session_id",
        )));
    };

    if let Err(err) = authorize_guest_session_read(principal, req_sid) {
        return Ok(Err(err));
    }

    let confined_path = match sanitize_confined_workspace_path(host.plugin_id(), &req.path, false) {
        Ok(p) => p,
        Err(err) => return Ok(Err(map_fs_err(err))),
    };

    // Pre-check file existence, regular-file type, and raw byte size BEFORE reading so oversized
    // files are rejected without allocating Host RAM and non-existent sessions never auto-provision.
    let stat_res = host
        .sandbox_fs(
            principal,
            SandboxFsRequest {
                op: SandboxFsOp::Stat,
                path: confined_path.clone(),
                session_id: Some(req_sid.to_string()),
                sandbox_id: None,
                provider: None,
                content_base64: None,
                recursive: false,
                no_auto_provision: true,
                max_bytes: None,
            },
        )
        .await;
    match stat_res {
        Ok(stat) => {
            if !stat.ok || !stat.exists {
                return Ok(Ok(json!({
                    "ok": false,
                    "exists": false,
                    "content_base64": Value::Null,
                    "error": stat.error.unwrap_or_else(|| format!("file not found: {confined_path}")),
                })));
            }
            if stat.is_dir {
                return Ok(Ok(json!({
                    "ok": false,
                    "exists": true,
                    "content_base64": Value::Null,
                    "error": format!("path is a directory: {confined_path}"),
                })));
            }
            if stat.size_bytes > MAX_GUEST_SANDBOX_READ_BYTES {
                return Ok(Err(abi::PluginError::new(
                    "too_large",
                    format!(
                        "remote sandbox file ({} bytes) exceeds guest read limit ({MAX_GUEST_SANDBOX_READ_BYTES} bytes)",
                        stat.size_bytes
                    ),
                )));
            }
        }
        Err(err) => return Ok(Err(map_fs_err(err))),
    }

    let res = host
        .sandbox_fs(
            principal,
            SandboxFsRequest {
                op: SandboxFsOp::ReadFile,
                path: confined_path,
                session_id: Some(req_sid.to_string()),
                sandbox_id: None,
                provider: None,
                content_base64: None,
                recursive: false,
                no_auto_provision: true,
                max_bytes: Some(MAX_GUEST_SANDBOX_READ_BYTES),
            },
        )
        .await;
    match res {
        Ok(out) => {
            if out
                .content_base64
                .as_ref()
                .is_some_and(|b64| b64.len() > MIB)
            {
                return Ok(Err(abi::PluginError::new(
                    "too_large",
                    "remote sandbox file exceeds guest response budget",
                )));
            }
            Ok(Ok(json!({
                "ok": out.ok,
                "exists": out.exists,
                "content_base64": out.content_base64,
                "error": out.error,
            })))
        }
        Err(err) => Ok(Err(map_fs_err(err))),
    }
}
