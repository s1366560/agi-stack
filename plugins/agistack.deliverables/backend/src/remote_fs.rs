//! Remote `/workspace` file reading over `ScopedHostApi::sandbox_fs` for `present_deliverable`.
//!
//! When a session executes inside a remote cloud sandbox (`sandbox_uses_remote_fs == true`),
//! deliverables referencing a workspace `path` without inline `content` (or with
//! `read_from_workspace: true`) read strictly from the session's remote `/workspace` volume
//! rather than the Host Pod's local `--workspace` directory (RFC 0002 Stage 4).

use agistack_plugin_sdk::native::{
    PrincipalContext, RuntimeError, RuntimeResult, SandboxFsOp, SandboxFsRequest, ScopedHostApi,
};
use serde_json::Value;

const REMOTE_WORKSPACE_ROOT: &str = "/workspace";
const MAX_REMOTE_DELIVERABLE_BYTES: usize = 512 * 1024;

/// Pure-Rust standard RFC 4648 base64 decoder (zero extra Cargo dependencies).
pub(crate) fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let mut vals = Vec::with_capacity(input.len());
    let mut pad = 0usize;
    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            pad += 1;
            continue;
        }
        if pad > 0 {
            return Err("unexpected data after base64 padding".into());
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(format!("invalid base64 byte 0x{b:02x}")),
        };
        vals.push(v);
    }
    let total_symbols = vals.len() + pad;
    if !total_symbols.is_multiple_of(4) || pad > 2 {
        return Err("invalid base64 length".into());
    }
    let mut out = Vec::with_capacity((vals.len() * 3) / 4);
    let mut i = 0;
    while i + 4 <= vals.len() {
        let n = ((vals[i] as u32) << 18)
            | ((vals[i + 1] as u32) << 12)
            | ((vals[i + 2] as u32) << 6)
            | (vals[i + 3] as u32);
        out.push(((n >> 16) & 0xff) as u8);
        out.push(((n >> 8) & 0xff) as u8);
        out.push((n & 0xff) as u8);
        i += 4;
    }
    let rem = vals.len() - i;
    if rem == 2 {
        let n = ((vals[i] as u32) << 18) | ((vals[i + 1] as u32) << 12);
        out.push(((n >> 16) & 0xff) as u8);
    } else if rem == 3 {
        let n =
            ((vals[i] as u32) << 18) | ((vals[i + 1] as u32) << 12) | ((vals[i + 2] as u32) << 6);
        out.push(((n >> 16) & 0xff) as u8);
        out.push(((n >> 8) & 0xff) as u8);
    } else if rem == 1 {
        return Err("invalid base64 quantum".into());
    }
    Ok(out)
}

/// Validate a path targeting a file inside the remote `/workspace` volume.
pub(crate) fn validate_remote_deliverable_path(raw: &str) -> RuntimeResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_control)
    {
        return Err(RuntimeError::Other(format!(
            "invalid deliverable workspace path '{raw}'"
        )));
    }
    let rel = if let Some(stripped) = trimmed.strip_prefix(REMOTE_WORKSPACE_ROOT) {
        if !stripped.is_empty() && !stripped.starts_with('/') {
            return Err(RuntimeError::Other(format!(
                "deliverable path '{raw}' escapes remote /workspace"
            )));
        }
        stripped.trim_start_matches('/')
    } else if trimmed.starts_with('/') {
        return Err(RuntimeError::Other(format!(
            "absolute deliverable path '{raw}' outside remote /workspace is forbidden"
        )));
    } else {
        trimmed
    };
    let mut parts = Vec::new();
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(RuntimeError::Other(format!(
                "path traversal '..' is forbidden in deliverable path '{raw}'"
            )));
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return Err(RuntimeError::Other(format!(
            "deliverable path '{raw}' must target a file inside /workspace"
        )));
    }
    Ok(parts.join("/"))
}

/// Resolve deliverable content, loading from the session's remote `/workspace` via `sandbox_fs`
/// when `sandbox_uses_remote_fs(Some(session_id))` is `true` and a `path` is supplied with
/// empty/omitted `content` (or `read_from_workspace: true`).
pub(crate) async fn resolve_deliverable_content(
    host: &ScopedHostApi,
    principal: &PrincipalContext,
    session_id: &str,
    args: &Value,
) -> RuntimeResult<String> {
    let explicit_content = args.get("content").and_then(Value::as_str);
    let path = args
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let force_remote_read = args
        .get("read_from_workspace")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let content_is_empty = explicit_content.is_none_or(str::is_empty);

    if host.sandbox_uses_remote_fs(Some(session_id))
        && path.is_some()
        && (force_remote_read || content_is_empty)
    {
        let raw_path = path.unwrap_or_default();
        let safe_path = validate_remote_deliverable_path(raw_path)?;
        let res = host
            .sandbox_fs(
                principal,
                SandboxFsRequest {
                    op: SandboxFsOp::ReadFile,
                    path: safe_path.clone(),
                    session_id: Some(session_id.to_string()),
                    sandbox_id: None,
                    provider: None,
                    content_base64: None,
                    recursive: false,
                },
            )
            .await?;
        if !res.ok || !res.exists {
            return Err(RuntimeError::Other(res.error.unwrap_or_else(|| {
                format!("deliverable file not found in remote sandbox: '{safe_path}'")
            })));
        }
        let bytes = decode_base64(res.content_base64.as_deref().unwrap_or("")).map_err(|e| {
            RuntimeError::Other(format!("invalid sandbox deliverable encoding: {e}"))
        })?;
        if bytes.len() > MAX_REMOTE_DELIVERABLE_BYTES {
            return Err(RuntimeError::Other(format!(
                "deliverable file '{safe_path}' exceeds {MAX_REMOTE_DELIVERABLE_BYTES} byte limit"
            )));
        }
        return Ok(String::from_utf8_lossy(&bytes).into_owned());
    }

    explicit_content.map(str::to_string).ok_or_else(|| {
        RuntimeError::Other("invalid present_deliverable args: missing content".into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deliverable_remote_path_validator_and_base64_decoder_work() {
        assert_eq!(
            validate_remote_deliverable_path("reports/summary.md").unwrap(),
            "reports/summary.md"
        );
        assert_eq!(
            validate_remote_deliverable_path("/workspace/reports/summary.md").unwrap(),
            "reports/summary.md"
        );
        assert!(validate_remote_deliverable_path("../../etc/passwd").is_err());
        assert!(validate_remote_deliverable_path("/etc/passwd").is_err());
        assert!(validate_remote_deliverable_path("/workspace").is_err());

        let decoded = decode_base64("IyBSZW1vdGUgUmVwb3J0CkFsbCBjaGVja3MgcGFzc2VkLgo=").unwrap();
        assert_eq!(
            String::from_utf8(decoded).unwrap(),
            "# Remote Report\nAll checks passed.\n"
        );
        assert!(decode_base64("not!valid!b64").is_err());
    }
}
