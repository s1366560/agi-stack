//! Sandbox ports and provider lifetimes within a single plugin scope.
use super::*;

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
        request: crate::host_ports::SandboxFsRequest,
    ) -> RuntimeResult<crate::host_ports::SandboxFsResult> {
        let is_read_only = matches!(
            request.op,
            crate::host_ports::SandboxFsOp::Stat
                | crate::host_ports::SandboxFsOp::ReadFile
                | crate::host_ports::SandboxFsOp::ListDir
                | crate::host_ports::SandboxFsOp::Exists
        );
        if is_read_only {
            if self
                .require_capability(&principal.tenant_id, "sandbox:exec")
                .is_err()
            {
                self.require_capability(&principal.tenant_id, "event:request:workspace.snapshot")?;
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
        let binding = crate::host_ports::HostSandboxProviderBinding::new(
            self.plugin_id.clone(),
            provider_id,
            display_name,
            remote_fs_enabled,
            handle,
        );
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
        SandboxFsRequest {
            op,
            path: "AGENTS.md".into(),
            session_id: Some("s1".into()),
            sandbox_id: None,
            provider: None,
            content_base64: None,
            recursive: false,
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
}
