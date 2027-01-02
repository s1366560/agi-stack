use super::*;
use agistack_runtime::{PluginManifestV2, PluginRuntimeKind, SandboxFsOp, ZeroPrivilegePlugin};
use agistack_sandbox_provider::{
    CloudSandboxProvider, MockCloudSandboxProvider, SessionSandboxManager,
};

struct Provider(Arc<MockCloudSandboxProvider>);

#[async_trait]
impl ZeroPrivilegePlugin for Provider {
    fn manifest(&self) -> PluginManifestV2 {
        let mut manifest = PluginManifestV2::new(
            "test.sandbox",
            "Test sandbox",
            "0.1.0",
            PluginRuntimeKind::NativeModule,
        );
        manifest.permissions.required = vec!["sandbox:provider:bind".into()];
        manifest
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        let manager =
            SessionSandboxManager::new(Default::default(), self.0.clone(), Default::default());
        host.sandbox_provider_bind(
            self.0.provider_id(),
            self.0.display_name(),
            true,
            Arc::new(BoundCloudSandboxHandle(Arc::new(manager))),
        )
    }
}

async fn mount_provider(kernel: &HostKernel, root: PathBuf) -> Arc<MockCloudSandboxProvider> {
    let provider = Arc::new(MockCloudSandboxProvider::new(root));
    kernel
        .mount_plugin(Arc::new(Provider(provider.clone())), None, None)
        .await
        .unwrap();
    assert!(
        kernel
            .active_sandbox_provider_metadata()
            .unwrap()
            .remote_fs_enabled
    );
    provider
}

fn write_probe() -> SandboxExecRequest {
    SandboxExecRequest {
        command: "/bin/sh".into(),
        args: vec!["-c".into(), "printf written > probe".into()],
        session_id: Some("test-session".into()),
        ..Default::default()
    }
}

fn check_probe() -> SandboxFsRequest {
    SandboxFsRequest {
        op: SandboxFsOp::Exists,
        path: "probe".into(),
        session_id: Some("test-session".into()),
        sandbox_id: None,
        provider: None,
        content_base64: None,
        recursive: false,
        no_auto_provision: false,
        max_bytes: None,
    }
}

#[tokio::test]
async fn desktop_sandbox_stays_local_across_provider_activation() {
    let ws = tempfile::tempdir().unwrap();
    let kernel = HostKernel::new("desktop");
    let adapter = HostScopedSandboxAdapter::with_config_and_kernel(
        HostSandboxConfig::local_default(ws.path().to_owned()),
        kernel.clone(),
    );
    let provider = mount_provider(&kernel, ws.path().join("remote")).await;
    let actor = PrincipalContext::local_desktop();
    assert!(!adapter.uses_remote_fs(None));
    assert!(!adapter.uses_remote_fs(Some("test-session")));
    assert!(adapter
        .fs_op(&actor, "test.tools", check_probe())
        .await
        .is_err());
    let targeted = SandboxExecRequest {
        provider: Some("mock".into()),
        ..write_probe()
    };
    let error = adapter
        .exec(&actor, "test.tools", targeted)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("SANDBOX_REJECTED"));
    assert!(!ws.path().join("probe").exists());

    for backend in [None, Some("local".into())] {
        let request = SandboxExecRequest {
            backend,
            ..write_probe()
        };
        let result = adapter.exec(&actor, "test.tools", request).await;
        if os_confinement_available() {
            let result = result.unwrap();
            assert_eq!(result.exit_code, 0, "{}", result.stderr);
            assert_eq!(
                result.backend.as_deref(),
                Some(agistack_sandbox_local::detect_best_backend().as_str())
            );
            assert_eq!(std::fs::read(ws.path().join("probe")).unwrap(), b"written");
        } else {
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("OS confinement is unavailable"));
        }
    }
    assert!(provider.list_sandboxes(None).await.unwrap().is_empty());
}

#[tokio::test]
async fn cloud_sandbox_uses_bound_provider_for_commands_and_files() {
    let ws = tempfile::tempdir().unwrap();
    let kernel = HostKernel::new("cloud");
    let adapter = HostScopedSandboxAdapter::with_config_and_kernel(
        HostSandboxConfig {
            default_backend: SandboxBackendMode::Docker,
            forbid_local_backend: true,
            ..HostSandboxConfig::local_default(ws.path().to_owned())
        },
        kernel.clone(),
    );
    let provider = mount_provider(&kernel, ws.path().join("remote")).await;
    let actor = PrincipalContext::system();
    assert!(adapter.uses_remote_fs(Some("test-session")));
    let result = adapter
        .exec(&actor, "test.tools", write_probe())
        .await
        .unwrap();
    assert_eq!(result.backend.as_deref(), Some("mock"));
    assert!(
        adapter
            .fs_op(&actor, "test.tools", check_probe())
            .await
            .unwrap()
            .exists
    );
    assert!(!ws.path().join("probe").exists());
    assert_eq!(provider.list_sandboxes(None).await.unwrap().len(), 1);

    // The real adapter must keep its admission across provider I/O. The mock
    // executes the shell command in its own workspace. Release it only after a
    // second command and a filesystem request have both been turned away.
    use futures::FutureExt;
    let release = ws.path().join("release");
    let mut pending = write_probe();
    pending
        .extra_env
        .insert("RELEASE".into(), release.display().to_string());
    pending.args[1] = r#"i=0
        until [ -f "$RELEASE" ]; do
            i=$((i+1))
            [ "$i" -lt 200 ] || exit 1
            sleep 0.05
        done"#
        .into();
    let mut command = adapter.exec(&actor, "test.tools", pending);
    assert!(command.as_mut().now_or_never().is_none());
    let mut drain = Box::pin(kernel.drain_plugin("test.sandbox"));
    assert!(drain.as_mut().now_or_never().is_none());
    assert!(adapter.uses_remote_fs(Some("test-session")));
    let err = adapter
        .exec(&actor, "test.tools", write_probe())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("replacement pending"), "{err}");
    let err = adapter
        .fs_op(&actor, "test.tools", check_probe())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("replacement pending"), "{err}");
    std::fs::write(release, b"done").unwrap();
    assert_eq!(command.await.unwrap().exit_code, 0);
    drop(drain.await.unwrap());
    let result = adapter
        .exec(&actor, "test.tools", write_probe())
        .await
        .unwrap();
    assert_eq!(result.backend.as_deref(), Some("mock"));
}
