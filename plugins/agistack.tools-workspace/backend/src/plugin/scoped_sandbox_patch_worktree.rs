//! Remote cloud sandbox `patch` (via `ScopedHostApi::sandbox_fs`) and `worktree`
//! (via `ScopedHostApi::sandbox_exec`) execution helpers for `agistack.tools-workspace`.
//!
//! Ensures that when `sandbox_uses_remote_fs(session_id)` is `true`, neither `patch`
//! nor `worktree` ever reads, writes, or runs `git` against the Host Pod's local
//! `--workspace` directory (RFC 0002 Stage 4).

use std::collections::BTreeMap;

use agistack_core::hardened_git_args;
use agistack_plugin_sdk::native::{
    PrincipalContext, RuntimeError, RuntimeResult, SandboxExecRequest, SandboxFsOp,
    SandboxFsRequest, ScopedHostApi,
};
use agistack_tools_builtin::fs_tools::apply_unified_hunks;
use base64::Engine;
use serde::Deserialize;
use serde_json::{json, Value};

const REMOTE_WORKSPACE_ROOT: &str = "/workspace";

/// Strictly validate a user/tool path targeting the remote `/workspace` volume.
/// Rejects empty paths, NUL/control bytes, backslashes, `..` traversal segments,
/// and absolute paths outside `/workspace`.
pub(crate) fn validate_remote_workspace_path(raw: &str) -> RuntimeResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_control)
    {
        return Err(RuntimeError::Other(format!(
            "invalid remote workspace path '{raw}'"
        )));
    }
    let rel = if let Some(stripped) = trimmed.strip_prefix(REMOTE_WORKSPACE_ROOT) {
        let rest = stripped.trim_start_matches('/');
        if !stripped.is_empty() && !stripped.starts_with('/') {
            return Err(RuntimeError::Other(format!(
                "path '{raw}' escapes remote /workspace boundary"
            )));
        }
        rest
    } else if trimmed.starts_with('/') {
        return Err(RuntimeError::Other(format!(
            "absolute path '{raw}' outside remote /workspace is forbidden"
        )));
    } else {
        trimmed
    };

    let mut clean_parts = Vec::new();
    for part in rel.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err(RuntimeError::Other(format!(
                "path traversal '..' is forbidden in remote workspace path '{raw}'"
            )));
        }
        clean_parts.push(part);
    }
    if clean_parts.is_empty() {
        return Err(RuntimeError::Other(format!(
            "remote workspace file path '{raw}' must target a file or subdirectory inside /workspace"
        )));
    }
    Ok(clean_parts.join("/"))
}

fn validate_git_ref_arg(raw: &str, label: &str) -> RuntimeResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.contains('\0')
        || trimmed.contains("..")
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(RuntimeError::Other(format!("invalid git {label} '{raw}'")));
    }
    Ok(trimmed.to_string())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemotePatchArgs {
    path: String,
    unified_diff: String,
}

pub(crate) async fn invoke_remote_patch(
    host: &ScopedHostApi,
    principal: &PrincipalContext,
    session_id: Option<&str>,
    args: &Value,
) -> RuntimeResult<String> {
    let parsed: RemotePatchArgs = serde_json::from_value(args.clone())
        .map_err(|e| RuntimeError::Other(format!("invalid patch args: {e}")))?;
    let safe_path = validate_remote_workspace_path(&parsed.path)?;
    let sid = session_id.map(str::to_string);

    let read_res = host
        .sandbox_fs(
            principal,
            SandboxFsRequest {
                op: SandboxFsOp::ReadFile,
                path: safe_path.clone(),
                session_id: sid.clone(),
                sandbox_id: None,
                provider: None,
                content_base64: None,
                recursive: false,
                no_auto_provision: false,
                max_bytes: None,
            },
        )
        .await?;
    if !read_res.ok || !read_res.exists {
        return Err(RuntimeError::Other(read_res.error.unwrap_or_else(|| {
            format!("file not found in sandbox for patch: '{safe_path}'")
        })));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(read_res.content_base64.as_deref().unwrap_or(""))
        .map_err(|e| RuntimeError::Other(format!("invalid sandbox file encoding: {e}")))?;
    let original = String::from_utf8(bytes)
        .map_err(|e| RuntimeError::Other(format!("patch target is not valid UTF-8: {e}")))?;
    let trailing_newline = original.ends_with('\n');
    let orig_lines: Vec<&str> = original.lines().collect();

    let (patched_lines, added, removed) = apply_unified_hunks(&orig_lines, &parsed.unified_diff)
        .map_err(|e| RuntimeError::Other(e.to_string()))?;
    let mut rendered = patched_lines.join("\n");
    if trailing_newline && !rendered.is_empty() {
        rendered.push('\n');
    }

    let encoded = base64::engine::general_purpose::STANDARD.encode(rendered.as_bytes());
    let write_res = host
        .sandbox_fs(
            principal,
            SandboxFsRequest {
                op: SandboxFsOp::WriteFile,
                path: safe_path,
                session_id: sid,
                sandbox_id: None,
                provider: None,
                content_base64: Some(encoded),
                recursive: false,
                no_auto_provision: false,
                max_bytes: None,
            },
        )
        .await?;
    if !write_res.ok {
        return Err(RuntimeError::Other(write_res.error.unwrap_or_else(|| {
            format!("failed writing patched file '{}'", parsed.path)
        })));
    }
    Ok(json!({
        "path": parsed.path,
        "added_lines": added,
        "removed_lines": removed,
        "total_lines": patched_lines.len(),
        "sandbox": true
    })
    .to_string())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoteWorktreeArgs {
    action: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    folder_root: Option<String>,
}

pub(crate) async fn invoke_remote_worktree(
    host: &ScopedHostApi,
    principal: &PrincipalContext,
    session_id: Option<&str>,
    args: &Value,
) -> RuntimeResult<String> {
    let parsed: RemoteWorktreeArgs = serde_json::from_value(args.clone())
        .map_err(|e| RuntimeError::Other(format!("invalid worktree args: {e}")))?;
    let mut git_args = hardened_git_args(["--git-dir=.git", "--work-tree=.", "worktree"]);
    match parsed.action.as_str() {
        "list" => {
            git_args.push("list".into());
            git_args.push("--porcelain".into());
        }
        "add" => {
            let raw_path = parsed
                .path
                .as_deref()
                .ok_or_else(|| RuntimeError::Other("worktree add requires path".into()))?;
            let safe_rel = validate_remote_workspace_path(raw_path)?;
            if safe_rel.starts_with('-') {
                return Err(RuntimeError::Other(format!(
                    "worktree path '{raw_path}' must not start with '-'"
                )));
            }
            git_args.push("add".into());
            if let Some(ref branch) = parsed.branch {
                let clean_branch = validate_git_ref_arg(branch, "branch")?;
                git_args.push("-b".into());
                git_args.push(clean_branch);
            }
            git_args.push("--".into());
            git_args.push(format!("{REMOTE_WORKSPACE_ROOT}/{safe_rel}"));
        }
        "remove" => {
            let raw_path = parsed
                .path
                .as_deref()
                .ok_or_else(|| RuntimeError::Other("worktree remove requires path".into()))?;
            let safe_rel = validate_remote_workspace_path(raw_path)?;
            if safe_rel.starts_with('-') {
                return Err(RuntimeError::Other(format!(
                    "worktree path '{raw_path}' must not start with '-'"
                )));
            }
            git_args.push("remove".into());
            git_args.push("--".into());
            git_args.push(format!("{REMOTE_WORKSPACE_ROOT}/{safe_rel}"));
        }
        other => {
            return Err(RuntimeError::Other(format!(
                "unsupported worktree action '{other}' (expected list|add|remove)"
            )));
        }
    }

    let exec_res = host
        .sandbox_exec(
            principal,
            SandboxExecRequest {
                command: "git".into(),
                args: git_args,
                cwd: Some(REMOTE_WORKSPACE_ROOT.into()),
                timeout_ms: Some(30_000),
                allow_network: false,
                workspace_root: Some(REMOTE_WORKSPACE_ROOT.into()),
                sandbox_mode: None,
                backend: None,
                docker_image: None,
                max_output_bytes: None,
                writable_paths: Vec::new(),
                env_allowlist: Vec::new(),
                extra_env: BTreeMap::new(),
                session_id: session_id.map(str::to_string),
                sandbox_id: None,
                provider: None,
                template: None,
            },
        )
        .await?;
    if exec_res.exit_code != 0 {
        return Err(RuntimeError::Other(format!(
            "git worktree exited with {}: {}",
            exec_res.exit_code, exec_res.stderr
        )));
    }
    Ok(json!({
        "action": parsed.action,
        "stdout": exec_res.stdout,
        "sandbox": true
    })
    .to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_workspace_path_validator_blocks_traversal_and_escapes() {
        assert_eq!(
            validate_remote_workspace_path("src/app.rs").unwrap(),
            "src/app.rs"
        );
        assert_eq!(
            validate_remote_workspace_path("/workspace/src/app.rs").unwrap(),
            "src/app.rs"
        );
        assert_eq!(
            validate_remote_workspace_path("./src/./nested/lib.rs").unwrap(),
            "src/nested/lib.rs"
        );
        assert!(validate_remote_workspace_path("").is_err());
        assert!(validate_remote_workspace_path("/workspace").is_err());
        assert!(validate_remote_workspace_path("/workspace-escape/a.rs").is_err());
        assert!(validate_remote_workspace_path("/etc/passwd").is_err());
        assert!(validate_remote_workspace_path("../secret.txt").is_err());
        assert!(validate_remote_workspace_path("src/../../secret.txt").is_err());
        assert!(validate_remote_workspace_path("src\\win.rs").is_err());
    }

    #[test]
    fn git_ref_validator_blocks_flag_injection_and_traversal() {
        assert_eq!(
            validate_git_ref_arg("feat/pr-5a", "branch").unwrap(),
            "feat/pr-5a"
        );
        assert!(validate_git_ref_arg("--exec=bad", "branch").is_err());
        assert!(validate_git_ref_arg("-b", "branch").is_err());
        assert!(validate_git_ref_arg("a..b", "branch").is_err());
        assert!(validate_git_ref_arg("bad branch", "branch").is_err());
    }
}
