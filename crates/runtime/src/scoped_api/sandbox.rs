//! Sandbox ports and provider lifetimes within a single plugin scope.
use super::*;

/// Maximum accepted raw path length for confined `/workspace` reads.
pub const MAX_CONFINED_WORKSPACE_PATH_LEN: usize = 1024;

/// Strictly validate and normalize a path confined inside `/workspace`.
///
/// Rejects empty paths, length > 1024, NUL/backslash/control characters, `..` traversal
/// components, any absolute path outside `/workspace`, and reading `/workspace` root itself
/// when `allow_root` is `false`. Normalizes `/workspace/foo` -> `foo`.
pub fn sanitize_confined_workspace_path(
    plugin_id: &str,
    raw: &str,
    allow_root: bool,
) -> RuntimeResult<String> {
    let deny = |reason: String| RuntimeError::PermissionDenied {
        plugin: plugin_id.to_string(),
        capability: "workspace:confined_path".into(),
        reason,
    };
    if raw.len() > MAX_CONFINED_WORKSPACE_PATH_LEN {
        return Err(deny(format!(
            "confined workspace path exceeds {MAX_CONFINED_WORKSPACE_PATH_LEN} bytes"
        )));
    }
    if raw.contains('\0') || raw.contains('\\') || raw.chars().any(char::is_control) {
        return Err(deny(
            "confined workspace path contains forbidden control, NUL, or backslash characters"
                .into(),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(deny("confined workspace path must not be empty".into()));
    }
    let rel = if trimmed.starts_with('/') {
        if trimmed == "/workspace" {
            if allow_root {
                return Ok(".".into());
            }
            return Err(deny(
                "cannot read '/workspace' root directory as a file".into(),
            ));
        }
        trimmed.strip_prefix("/workspace/").ok_or_else(|| {
            deny(format!(
                "absolute path '{trimmed}' escapes '/workspace' confinement"
            ))
        })?
    } else {
        trimmed
    };

    let mut clean = Vec::new();
    for seg in rel.split('/') {
        match seg {
            "" | "." => continue,
            ".." => {
                return Err(deny(
                    "parent directory traversal ('..') is forbidden in confined workspace paths"
                        .into(),
                ));
            }
            other => clean.push(other),
        }
    }
    if clean.is_empty() {
        if allow_root {
            return Ok(".".into());
        }
        return Err(deny(
            "confined workspace file path cannot resolve to '/workspace' root".into(),
        ));
    }
    Ok(clean.join("/"))
}

impl ScopedHostApi {
    pub async fn sandbox_exec(
        &self,
        principal: &PrincipalContext,
        request: SandboxExecRequest,
    ) -> RuntimeResult<SandboxExecResult> {
        self.require_capability(&principal.tenant_id, "sandbox:exec")?;
        let port = self
            .kernel
            .sandbox_port()
            .ok_or_else(|| RuntimeError::Other("host sandbox engine is not attached".into()))?;
        port.exec(principal, &self.plugin_id, request).await
    }

    pub async fn sandbox_fs(
        &self,
        principal: &PrincipalContext,
        mut request: crate::host_ports::SandboxFsRequest,
    ) -> RuntimeResult<crate::host_ports::SandboxFsResult> {
        let is_read_only = matches!(
            request.op,
            crate::host_ports::SandboxFsOp::Stat
                | crate::host_ports::SandboxFsOp::ReadFile
                | crate::host_ports::SandboxFsOp::ListDir
                | crate::host_ports::SandboxFsOp::Exists
        );
        if is_read_only {
            let has_exec = self
                .require_capability(&principal.tenant_id, "sandbox:exec")
                .is_ok();
            if !has_exec {
                self.require_capability(&principal.tenant_id, "event:request:workspace.snapshot")?;
                let allow_root = !matches!(request.op, crate::host_ports::SandboxFsOp::ReadFile);
                request.path =
                    sanitize_confined_workspace_path(&self.plugin_id, &request.path, allow_root)?;
            }
        } else {
            self.require_capability(&principal.tenant_id, "sandbox:exec")?;
        }
        let port = self
            .kernel
            .sandbox_port()
            .ok_or_else(|| RuntimeError::Other("host sandbox engine is not attached".into()))?;
        port.fs_op(principal, &self.plugin_id, request).await
    }

    pub fn sandbox_uses_remote_fs(&self, session_id: Option<&str>) -> bool {
        self.kernel
            .sandbox_port()
            .is_some_and(|port| port.uses_remote_fs(session_id))
    }

    /// Confined, session-authorized, non-provisioning, RAM-bounded remote `/workspace`
    /// file read shared by both in-process Wasm guests and Process v2 workers.
    pub async fn guest_sandbox_fs_read_file(
        &self,
        principal: &PrincipalContext,
        session_id: Option<&str>,
        path: &str,
    ) -> std::result::Result<serde_json::Value, agistack_plugin_abi::PluginError> {
        const MAX_GUEST_SANDBOX_READ_BYTES: u64 = 768 * 1024;
        const MAX_GUEST_SANDBOX_BASE64_BYTES: usize = 1024 * 1024;
        let map_fs_err = |err: RuntimeError| match err {
            RuntimeError::PermissionDenied { .. } => {
                agistack_plugin_abi::PluginError::new("permission_denied", "host operation failed")
            }
            other => {
                agistack_plugin_abi::PluginError::new("sandbox_fs_read_file", other.to_string())
            }
        };
        let Some(req_sid) = session_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return Err(agistack_plugin_abi::PluginError::new(
                "permission_denied",
                "sandbox_fs_read_file requires an explicit non-empty session_id",
            ));
        };
        let bound_session = principal.user_id.strip_prefix("session:");
        if let Some(bound_sid) = bound_session {
            if bound_sid.is_empty() || req_sid != bound_sid {
                return Err(agistack_plugin_abi::PluginError::new(
                    "permission_denied",
                    "sandbox_fs_read_file session_id does not match caller session",
                ));
            }
        }
        let active_inv = crate::current_session_invocation();
        if let Some(ref inv) = active_inv {
            if !principal.is_platform_superadmin() && req_sid != inv.session_id {
                return Err(agistack_plugin_abi::PluginError::new(
                    "permission_denied",
                    "sandbox_fs_read_file session_id does not match active session invocation",
                ));
            }
        }
        if bound_session.is_none() && active_inv.is_none() && !principal.is_platform_superadmin() {
            return Err(agistack_plugin_abi::PluginError::new(
                "permission_denied",
                "sandbox_fs_read_file requires an active session binding or platform superadmin",
            ));
        }

        let confined_path =
            sanitize_confined_workspace_path(self.plugin_id(), path, false).map_err(map_fs_err)?;
        let stat = self
            .sandbox_fs(
                principal,
                crate::host_ports::SandboxFsRequest {
                    op: crate::host_ports::SandboxFsOp::Stat,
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
            .await
            .map_err(map_fs_err)?;
        if !stat.ok || !stat.exists {
            return Ok(serde_json::json!({
                "ok": false,
                "exists": false,
                "content_base64": serde_json::Value::Null,
                "error": stat.error.unwrap_or_else(|| format!("file not found: {confined_path}")),
            }));
        }
        if stat.is_dir {
            return Ok(serde_json::json!({
                "ok": false,
                "exists": true,
                "content_base64": serde_json::Value::Null,
                "error": format!("path is a directory: {confined_path}"),
            }));
        }
        if stat.size_bytes > MAX_GUEST_SANDBOX_READ_BYTES {
            return Err(agistack_plugin_abi::PluginError::new(
                "too_large",
                format!(
                    "remote sandbox file ({} bytes) exceeds guest read limit ({MAX_GUEST_SANDBOX_READ_BYTES} bytes)",
                    stat.size_bytes
                ),
            ));
        }

        let out = self
            .sandbox_fs(
                principal,
                crate::host_ports::SandboxFsRequest {
                    op: crate::host_ports::SandboxFsOp::ReadFile,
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
            .await
            .map_err(map_fs_err)?;
        if out
            .content_base64
            .as_ref()
            .is_some_and(|b64| b64.len() > MAX_GUEST_SANDBOX_BASE64_BYTES)
        {
            return Err(agistack_plugin_abi::PluginError::new(
                "too_large",
                "remote sandbox file exceeds guest response budget",
            ));
        }
        Ok(serde_json::json!({
            "ok": out.ok,
            "exists": out.exists,
            "content_base64": out.content_base64,
            "error": out.error,
        }))
    }

    /// Bind the active zero-copy cloud sandbox provider handle inside the Host kernel
    /// (requires `"sandbox:provider:bind"`). Automatically cleared when this plugin unloads.
    pub fn sandbox_provider_bind<T: Send + Sync + 'static>(
        &self,
        provider_id: impl Into<String>,
        display_name: impl Into<String>,
        remote_fs_enabled: bool,
        handle: Arc<T>,
    ) -> RuntimeResult<()> {
        if self.effects.state() != EffectState::Active {
            return Err(RuntimeError::Other(format!(
                "plugin '{}' is disposing or disposed; cannot bind active sandbox provider",
                self.plugin_id
            )));
        }
        self.require_capability(self.mount_tenant(), "sandbox:provider:bind")?;
        let mut binding = crate::host_ports::HostSandboxProviderBinding::new(
            self.plugin_id.clone(),
            provider_id,
            display_name,
            remote_fs_enabled,
            handle,
        );
        binding.generation = self.generation;
        self.kernel
            .set_active_sandbox_provider(&self.effects, binding)
    }

    /// Read the currently bound active cloud sandbox provider handle (requires `"sandbox:exec"`).
    pub fn sandbox_provider_current<T: Send + Sync + 'static>(
        &self,
    ) -> RuntimeResult<Option<(crate::host_ports::HostSandboxProviderMetadata, Arc<T>)>> {
        self.require_capability(self.mount_tenant(), "sandbox:exec")?;
        let Some(binding) = self.kernel.active_sandbox_provider_binding() else {
            return Ok(None);
        };
        let handle = binding.downcast::<T>().ok_or_else(|| {
            RuntimeError::Other(format!(
                "bound sandbox provider owned by '{}' does not match requested type",
                binding.metadata.owner_plugin
            ))
        })?;
        Ok(Some((binding.metadata, handle)))
    }

    pub async fn sandbox_image_available(
        &self,
        principal: &PrincipalContext,
        image: &str,
    ) -> RuntimeResult<bool> {
        self.require_capability(&principal.tenant_id, "sandbox:exec")?;
        let Some(port) = self.kernel.sandbox_port() else {
            return Ok(false);
        };
        port.docker_image_available(image).await
    }

    pub async fn sandbox_availability(
        &self,
        principal: &PrincipalContext,
    ) -> RuntimeResult<SandboxAvailability> {
        self.require_capability(&principal.tenant_id, "sandbox:exec")?;
        let Some(port) = self.kernel.sandbox_port() else {
            return Ok(SandboxAvailability::default());
        };
        port.availability().await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;

    use super::sanitize_confined_workspace_path;

    use crate::context::{RuntimeError, RuntimeResult};
    use crate::host_api::HostKernel;
    use crate::host_ports::{
        SandboxExecRequest, SandboxExecResult, SandboxFsOp, SandboxFsRequest, SandboxFsResult,
        ScopedSandboxPort,
    };
    use crate::manifest::{PluginManifestV2, PluginRuntimeKind};
    use crate::security::PrincipalContext;

    struct StubSandboxPort;

    #[async_trait]
    impl ScopedSandboxPort for StubSandboxPort {
        async fn exec(
            &self,
            _principal: &PrincipalContext,
            _plugin_id: &str,
            _request: SandboxExecRequest,
        ) -> RuntimeResult<SandboxExecResult> {
            Ok(SandboxExecResult {
                exit_code: 0,
                stdout: "ok".into(),
                backend: Some("cubesandbox".into()),
                ..Default::default()
            })
        }

        async fn fs_op(
            &self,
            _principal: &PrincipalContext,
            _plugin_id: &str,
            _request: SandboxFsRequest,
        ) -> RuntimeResult<SandboxFsResult> {
            Ok(SandboxFsResult {
                ok: true,
                exists: true,
                size_bytes: 2,
                content_base64: Some("b2s=".into()),
                ..Default::default()
            })
        }

        fn uses_remote_fs(&self, _session_id: Option<&str>) -> bool {
            true
        }
    }

    fn fs_req(op: SandboxFsOp) -> SandboxFsRequest {
        fs_req_with_path(op, "AGENTS.md")
    }

    fn fs_req_with_path(op: SandboxFsOp, path: &str) -> SandboxFsRequest {
        SandboxFsRequest {
            op,
            path: path.into(),
            session_id: Some("s1".into()),
            sandbox_id: None,
            provider: None,
            content_base64: None,
            recursive: false,
            no_auto_provision: false,
            max_bytes: None,
        }
    }

    struct CaptureApiPlugin {
        manifest: PluginManifestV2,
        slot: Arc<std::sync::Mutex<Option<crate::scoped_api::ScopedHostApi>>>,
    }

    #[async_trait]
    impl crate::host_api::ZeroPrivilegePlugin for CaptureApiPlugin {
        fn manifest(&self) -> PluginManifestV2 {
            self.manifest.clone()
        }

        async fn activate(&self, host: &crate::scoped_api::ScopedHostApi) -> RuntimeResult<()> {
            *self.slot.lock().unwrap() = Some(host.clone());
            Ok(())
        }
    }

    async fn mount_scoped_api(
        kernel: &HostKernel,
        id: &str,
        caps: &[&str],
    ) -> crate::scoped_api::ScopedHostApi {
        let mut manifest = PluginManifestV2::new(id, id, "1.0.0", PluginRuntimeKind::NativeModule);
        manifest.permissions.required = caps.iter().map(|s| (*s).to_string()).collect();
        let slot = Arc::new(std::sync::Mutex::new(None));
        kernel
            .mount_plugin(
                Arc::new(CaptureApiPlugin {
                    manifest,
                    slot: Arc::clone(&slot),
                }),
                None,
                None,
            )
            .await
            .unwrap();
        let api = slot.lock().unwrap().take().unwrap();
        api
    }

    #[test]
    fn sandbox_fs_enforces_least_privilege_between_readonly_workspace_and_exec() {
        futures::executor::block_on(async {
            let kernel = HostKernel::new("cloud");
            kernel.attach_sandbox_port(Arc::new(StubSandboxPort));
            let principal = PrincipalContext::system();

            // 1. Read-only workspace reader (`event:request:workspace.snapshot` only).
            let reader_api = mount_scoped_api(
                &kernel,
                "test.reader",
                &["event:request:workspace.snapshot"],
            )
            .await;
            assert!(reader_api.sandbox_uses_remote_fs(Some("s1")));
            for op in [
                SandboxFsOp::Stat,
                SandboxFsOp::ReadFile,
                SandboxFsOp::ListDir,
                SandboxFsOp::Exists,
            ] {
                assert!(reader_api.sandbox_fs(&principal, fs_req(op)).await.is_ok());
            }
            for bad_path in [
                "/etc/passwd",
                "/proc/self/environ",
                "../secret",
                "../../etc/passwd",
                "/workspace/../etc/passwd",
                "/workspace2/escape.txt",
                "/workspace",
                ".",
                "",
                "bad\\path.txt",
                "bad\0path.txt",
            ] {
                let err = reader_api
                    .sandbox_fs(
                        &principal,
                        fs_req_with_path(SandboxFsOp::ReadFile, bad_path),
                    )
                    .await
                    .unwrap_err();
                assert!(
                    matches!(err, RuntimeError::PermissionDenied { .. }),
                    "expected PermissionDenied for bad_path={bad_path:?}, got {err:?}"
                );
            }
            // `/workspace/foo` normalizes cleanly for ReadFile; `/workspace` root allowed for ListDir.
            assert!(reader_api
                .sandbox_fs(
                    &principal,
                    fs_req_with_path(SandboxFsOp::ReadFile, "/workspace/reports/a.md")
                )
                .await
                .is_ok());
            assert!(reader_api
                .sandbox_fs(
                    &principal,
                    fs_req_with_path(SandboxFsOp::ListDir, "/workspace")
                )
                .await
                .is_ok());
            for op in [
                SandboxFsOp::WriteFile,
                SandboxFsOp::Delete,
                SandboxFsOp::Mkdir,
            ] {
                let err = reader_api
                    .sandbox_fs(&principal, fs_req(op))
                    .await
                    .unwrap_err();
                assert!(matches!(err, RuntimeError::PermissionDenied { .. }));
            }

            // 2. Unprivileged plugin with neither capability is denied fail-closed on read and write.
            let unpriv_api = mount_scoped_api(&kernel, "test.unpriv", &[]).await;
            assert!(matches!(
                unpriv_api
                    .sandbox_fs(&principal, fs_req(SandboxFsOp::ReadFile))
                    .await,
                Err(RuntimeError::PermissionDenied { .. })
            ));
            assert!(matches!(
                unpriv_api
                    .sandbox_fs(&principal, fs_req(SandboxFsOp::WriteFile))
                    .await,
                Err(RuntimeError::PermissionDenied { .. })
            ));

            // 3. Full `sandbox:exec` plugin can read and mutate.
            let exec_api = mount_scoped_api(&kernel, "test.exec", &["sandbox:exec"]).await;
            assert!(exec_api
                .sandbox_fs(&principal, fs_req(SandboxFsOp::ReadFile))
                .await
                .is_ok());
            assert!(exec_api
                .sandbox_fs(&principal, fs_req(SandboxFsOp::WriteFile))
                .await
                .is_ok());
        });
    }

    #[test]
    fn sanitize_confined_workspace_path_normalizes_and_rejects_escapes() {
        assert_eq!(
            sanitize_confined_workspace_path("p", "/workspace/reports/q1.md", false).unwrap(),
            "reports/q1.md"
        );
        assert_eq!(
            sanitize_confined_workspace_path("p", "./reports/q1.md", false).unwrap(),
            "reports/q1.md"
        );
        assert_eq!(
            sanitize_confined_workspace_path("p", "/workspace", true).unwrap(),
            "."
        );
        assert!(sanitize_confined_workspace_path("p", "/workspace", false).is_err());
        assert!(sanitize_confined_workspace_path("p", &"a".repeat(1025), false).is_err());
        assert!(sanitize_confined_workspace_path("p", "ok\nnewline", false).is_err());
    }
}
