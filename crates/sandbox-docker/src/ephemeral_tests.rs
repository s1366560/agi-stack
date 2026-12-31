//! Unit tests for ephemeral container hardening, Cloud profile defaults, and cwd containment.

use super::*;

#[test]
fn ephemeral_config_enforces_hardening_and_sandbox_modes() {
    let ws = tempfile::tempdir().unwrap();
    let ws_canon = std::fs::canonicalize(ws.path()).unwrap();

    let ro_spec = EphemeralCommandSpec {
        mode: SandboxMode::ReadOnly,
        allow_network: false,
        ..EphemeralCommandSpec::new("agistack/execd:latest", &ws_canon, vec!["ls".into()])
    };
    let ro_cfg = build_ephemeral_container_config(&ro_spec, &ws_canon).unwrap();
    assert_eq!(ro_cfg.image.as_deref(), Some("agistack/execd:latest"));
    assert_eq!(ro_cfg.working_dir.as_deref(), Some("/workspace"));
    assert_eq!(ro_cfg.network_disabled, Some(true));
    let labels = ro_cfg.labels.as_ref().unwrap();
    assert_eq!(
        labels.get("agistack.managed").map(String::as_str),
        Some("true")
    );
    assert_eq!(
        labels.get("agistack.ephemeral").map(String::as_str),
        Some("true")
    );
    let hc = ro_cfg.host_config.as_ref().unwrap();
    assert_eq!(hc.cap_drop.as_deref(), Some(&["ALL".to_string()][..]));
    assert_eq!(
        hc.security_opt.as_deref(),
        Some(&["no-new-privileges:true".to_string()][..])
    );
    assert_eq!(hc.pids_limit, Some(512));
    assert_eq!(hc.network_mode.as_deref(), Some("none"));
    assert_eq!(hc.readonly_rootfs, Some(true));
    assert_eq!(hc.memory, Some(DEFAULT_EPHEMERAL_MEMORY_BYTES));
    assert_eq!(hc.memory_swap, Some(DEFAULT_EPHEMERAL_MEMORY_BYTES));
    assert_eq!(hc.nano_cpus, Some(DEFAULT_EPHEMERAL_NANO_CPUS));
    assert!(
        hc.tmpfs.as_ref().and_then(|m| m.get("/tmp")).is_some(),
        "readonly rootfs must provide bounded /tmp tmpfs"
    );
    let mounts = hc.mounts.as_ref().unwrap();
    assert_eq!(mounts.len(), 1);
    assert_eq!(mounts[0].typ, Some(MountTypeEnum::BIND));
    assert_eq!(mounts[0].target.as_deref(), Some("/workspace"));
    assert_eq!(mounts[0].read_only, Some(true));

    let rw_spec = EphemeralCommandSpec {
        mode: SandboxMode::WorkspaceWrite,
        allow_network: true,
        cwd: Some("sub/dir".into()),
        ..EphemeralCommandSpec::new("alpine:3.20", &ws_canon, vec!["sh".into()])
    };
    let rw_cfg = build_ephemeral_container_config(&rw_spec, &ws_canon).unwrap();
    assert_eq!(rw_cfg.working_dir.as_deref(), Some("/workspace/sub/dir"));
    assert_eq!(rw_cfg.network_disabled, Some(false));
    let rw_hc = rw_cfg.host_config.as_ref().unwrap();
    assert_eq!(rw_hc.network_mode.as_deref(), Some("bridge"));
    assert_eq!(rw_hc.memory, Some(DEFAULT_EPHEMERAL_MEMORY_BYTES));
    assert_eq!(rw_hc.memory_swap, Some(DEFAULT_EPHEMERAL_MEMORY_BYTES));
    assert_eq!(rw_hc.readonly_rootfs, Some(true));
    let rw_tmpfs = rw_hc
        .tmpfs
        .as_ref()
        .and_then(|m| m.get("/tmp"))
        .expect("WorkspaceWrite must mount bounded /tmp tmpfs with readonly_rootfs");
    assert!(rw_tmpfs.contains("size=64m"));
    assert!(rw_tmpfs.contains("nosuid"));
    assert!(rw_tmpfs.contains("nodev"));
    assert_eq!(rw_hc.mounts.as_ref().unwrap()[0].read_only, Some(false));
}

#[test]
fn ephemeral_config_applies_custom_docker_hardening_policy_and_egress_network() {
    let ws = tempfile::tempdir().unwrap();
    let ws_canon = std::fs::canonicalize(ws.path()).unwrap();

    let policy = DockerHardeningPolicy {
        cap_drop: vec!["ALL".into(), "NET_RAW".into()],
        no_new_privileges: true,
        pids_limit: 512,
        bind_loopback_only: true,
        egress_network: Some("agistack-egress".into()),
    };
    policy.validate().unwrap();

    // When allow_network == false, network_mode MUST stay "none" even when egress_network is set.
    let spec_offline =
        EphemeralCommandSpec::new("agistack/execd:latest", &ws_canon, vec!["echo".into()])
            .with_hardening(&policy);
    let cfg_offline = build_ephemeral_container_config(&spec_offline, &ws_canon).unwrap();
    let hc_offline = cfg_offline.host_config.as_ref().unwrap();
    assert_eq!(
        hc_offline.cap_drop.as_deref(),
        Some(&["ALL".to_string(), "NET_RAW".to_string()][..])
    );
    assert_eq!(
        hc_offline.security_opt.as_deref(),
        Some(&["no-new-privileges:true".to_string()][..])
    );
    assert_eq!(hc_offline.pids_limit, Some(512));
    assert_eq!(hc_offline.network_mode.as_deref(), Some("none"));

    // When allow_network == true, configured egress_network overrides default "bridge".
    let mut spec_online = spec_offline;
    spec_online.allow_network = true;
    let cfg_online = build_ephemeral_container_config(&spec_online, &ws_canon).unwrap();
    let hc_online = cfg_online.host_config.as_ref().unwrap();
    assert_eq!(hc_online.network_mode.as_deref(), Some("agistack-egress"));

    // Privileged network namespaces ("host", "container:*") must be rejected fail-closed.
    for forbidden in ["host", "HOST", "container:other", "bad net"] {
        let bad_policy = DockerHardeningPolicy {
            egress_network: Some(forbidden.into()),
            ..DockerHardeningPolicy::default()
        };
        assert!(
            bad_policy.validate().is_err(),
            "expected egress_network '{forbidden}' to be rejected"
        );
    }
}

#[tokio::test]
async fn ping_with_timeout_bounds_hanging_docker_daemon_within_one_second() {
    use tokio::net::TcpListener;

    // Accept TCP connections and never reply so Docker ping hangs unless bounded.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _server = tokio::spawn(async move {
        let mut sockets = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            sockets.push(stream);
        }
    });

    let rt = DockerContainerRuntime::from_http_endpoint(&format!("http://{addr}"), 30).unwrap();
    let started = Instant::now();
    let err = rt
        .ping_with_timeout(Duration::from_millis(250))
        .await
        .unwrap_err();
    let elapsed = started.elapsed();
    assert!(
        err.to_string().contains("timed out"),
        "expected timeout error, got: {err}"
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "ping_with_timeout took too long: {elapsed:?}"
    );
}

#[test]
fn ephemeral_config_rejects_cwd_traversal_outside_workspace() {
    let ws = tempfile::tempdir().unwrap();
    let ws_canon = std::fs::canonicalize(ws.path()).unwrap();

    for bad_cwd in ["../etc", "sub/../../escape", "/etc"] {
        let mut spec = EphemeralCommandSpec::new("alpine:3.20", &ws_canon, vec!["pwd".into()]);
        spec.cwd = Some(bad_cwd.to_string());
        let err = build_ephemeral_container_config(&spec, &ws_canon).unwrap_err();
        assert!(
            err.to_string().contains("must stay within workspace"),
            "expected traversal rejection for {bad_cwd}, got {err}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn ephemeral_config_rejects_relative_symlink_cwd_escape_with_zero_container_creates() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::net::TcpListener;

    let ws = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ws.path().join("real_sub")).unwrap();
    let ws_canon = std::fs::canonicalize(ws.path()).unwrap();

    std::os::unix::fs::symlink(outside.path(), ws_canon.join("link_out")).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("missing"),
        ws_canon.join("dangling_link"),
    )
    .unwrap();
    std::os::unix::fs::symlink(ws_canon.join("real_sub"), ws_canon.join("link_in")).unwrap();

    let mut ok_spec = EphemeralCommandSpec::new("alpine:3.20", &ws_canon, vec!["pwd".into()]);
    ok_spec.cwd = Some("link_in".into());
    let ok_cfg = build_ephemeral_container_config(&ok_spec, &ws_canon).unwrap();
    assert_eq!(ok_cfg.working_dir.as_deref(), Some("/workspace/real_sub"));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);
    let server_task = tokio::spawn(async move {
        while let Ok((_stream, _)) = listener.accept().await {
            hits_bg.fetch_add(1, Ordering::SeqCst);
        }
    });

    let docker =
        Docker::connect_with_http(&format!("http://{addr}"), 5, bollard::API_DEFAULT_VERSION)
            .unwrap();
    let runtime = DockerContainerRuntime {
        docker,
        image_pull_policy: crate::ImagePullPolicy::Never,
        hardening: DockerHardeningPolicy::default(),
    };

    for bad_cwd in ["link_out", "link_out/nested", "dangling_link"] {
        let mut spec = EphemeralCommandSpec::new("alpine:3.20", &ws_canon, vec!["pwd".into()]);
        spec.cwd = Some(bad_cwd.to_string());
        let err = runtime.run_ephemeral_command(&spec).await.unwrap_err();
        assert!(
            err.to_string().contains("must stay within workspace"),
            "expected cwd escape rejection for {bad_cwd}, got {err}"
        );
    }
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "rejected relative symlink cwds must trigger 0 docker daemon connections"
    );
    server_task.abort();
}

#[test]
fn ephemeral_multi_folder_cwd_uses_hardened_unique_mounts() {
    let ws = tempfile::tempdir().unwrap();
    let extra = tempfile::tempdir().unwrap();
    let shared = extra.path().join("api");
    let second = extra.path().join("other/api");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::create_dir_all(second.join("src")).unwrap();
    let primary = ws.path().canonicalize().unwrap();
    let mut spec = EphemeralCommandSpec::new("alpine:3.20", &primary, vec!["ls".into()]);
    spec.mode = SandboxMode::ReadOnly;
    spec.writable_paths = vec![shared.clone(), second.clone(), shared];
    spec.cwd = Some(second.join("src").display().to_string());
    let cfg = build_ephemeral_container_config(&spec, &primary).unwrap();
    assert_eq!(
        cfg.working_dir.as_deref(),
        Some("/workspace-folders/api-2/src")
    );
    let host = cfg.host_config.unwrap();
    let mounts = host.mounts.unwrap();
    assert_eq!(mounts.len(), 3);
    assert!(mounts.iter().all(|m| m.read_only == Some(true)));
    assert_eq!(host.network_mode.as_deref(), Some("none"));
    spec.cwd = Some(extra.path().display().to_string());
    assert!(build_ephemeral_container_config(&spec, &primary).is_err());
}
