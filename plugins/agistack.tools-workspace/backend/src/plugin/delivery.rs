//! Attach the exact bytes read under this turn's existing local or remote grant.
//! The read runs through the normal pipeline. No raw bytes enter the transcript.
use super::*;
use agistack_core::fs_port::{
    workspace::{route, workspace_root_labels},
    FileSystemPort,
};
use agistack_harness::attachments::{capture_expected, confined_delivery_path, provide_capture};
use agistack_plugin_sdk::native::{EventEnvelope, SandboxFsOp, SandboxFsRequest};
use base64::Engine;
use sha2::{Digest, Sha256};
use std::path::{Component, Path};

fn denied() -> RuntimeError {
    RuntimeError::Other("deliverable file unavailable".into())
}

pub(super) async fn capture(
    api: &ScopedHostApi,
    tools: &BuiltinToolsHost,
    env: &EventEnvelope,
    path: &str,
) -> RuntimeResult<Value> {
    let sid = env.payload["session_id"].as_str().ok_or_else(denied)?;
    let id = env.payload["call_id"].as_str().ok_or_else(denied)?;
    if env.source_plugin != "agistack.agent-runtime"
        || env.caller_auth_method != "session_tool"
        || env.user_id.strip_prefix("session:") != Some(sid)
        || !capture_expected(sid, id, path)
        || Path::new(path)
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(denied());
    }
    api.require_capability(&env.tenant_id, "event:handle:tools.invoke.read")?;
    let bytes = if api.sandbox_uses_remote_fs(Some(sid)) {
        let file = api
            .sandbox_fs(
                &env.to_principal(),
                SandboxFsRequest {
                    op: SandboxFsOp::ReadFile,
                    path: confined_delivery_path(path)?,
                    session_id: Some(sid.into()),
                    sandbox_id: None,
                    provider: None,
                    content_base64: None,
                    recursive: false,
                    no_auto_provision: true,
                    max_bytes: Some(16 * 1024 * 1024),
                },
            )
            .await?;
        let encoded = file
            .content_base64
            .filter(|s| file.ok && file.exists && s.len() <= 22_369_624)
            .ok_or_else(denied)?;
        base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| denied())?
    } else {
        let (_, roots) = resolve_tool_roots(
            env.clone(),
            tools.workspace_roots(),
            api.runtime_profile() == "cloud",
        )
        .await?;
        let mut args = json!({"path":path});
        policy::plan(api, &env.to_principal(), "read", &mut args).await?;
        local_file(tools, &roots, path).await?
    };
    api.require_capability(&env.tenant_id, "event:handle:tools.invoke.read")?;
    let sha256 = format!("{:x}", Sha256::digest(&bytes));
    if !provide_capture(sid, id, path, bytes, sha256) {
        return Err(denied());
    }
    Ok(json!({"output": "{\"captured\":true}"}))
}

async fn local_file(
    tools: &BuiltinToolsHost,
    roots: &[PathBuf],
    path: &str,
) -> RuntimeResult<Vec<u8>> {
    let labeled = workspace_root_labels(roots);
    let (idx, raw) = route(&labeled, path).map_err(|_| denied())?;
    if roots.len() > 1 && !Path::new(path).is_absolute() && raw == path {
        return Err(denied());
    }
    let root = &roots[idx];
    let fs = tools.fs_adapter_for(root);
    let target = fs.resolve(raw, None).await.map_err(|_| denied())?;
    // Reject symlink aliases even if the current target is in the same mount.
    if Path::new(&target.target_key) != root.join(raw) {
        return Err(denied());
    }
    let (bytes, _) = fs.read(&target).await.map_err(|_| denied())?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn captures_binary_content_only_with_an_unambiguous_grant() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let a = root.join("first");
        let b = root.join("second");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("sample.docx"), b"first").unwrap();
        std::fs::write(b.join("sample.docx"), b"PK\0second").unwrap();
        let tools = BuiltinToolsHost::new(&a, "default");
        let roots = vec![a.clone(), b.clone()];
        assert!(local_file(&tools, &roots, "sample.docx").await.is_err());
        assert_eq!(
            local_file(&tools, &roots, "second/sample.docx")
                .await
                .unwrap(),
            b"PK\0second"
        );
        assert!(local_file(&tools, &roots[..1], "../second/sample.docx")
            .await
            .is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(b.join("sample.docx"), a.join("link")).unwrap();
            assert!(local_file(&tools, &roots[..1], "link").await.is_err());
        }
    }
}
