//! Unit tests for `cloud_bootstrap`: CubeSandbox env seeding, vault sync policy,
//! Decision 2A shutdown drain configuration, and `AGISTACK_SKIP_AUTO_MIGRATE`.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};

use agistack_runtime::{
    HostKernel, PluginManifestV2, PluginRuntimeKind, RuntimeResult, ScopedSecretPort,
};
use async_trait::async_trait;
use serde_json::json;

use super::*;

#[derive(Default)]
struct InMemorySecretPort {
    records: RwLock<BTreeMap<(String, String, String), String>>,
}

#[async_trait]
impl ScopedSecretPort for InMemorySecretPort {
    async fn get_secret(
        &self,
        tenant_id: &str,
        plugin_id: &str,
        key: &str,
    ) -> RuntimeResult<Option<String>> {
        Ok(self
            .records
            .read()
            .unwrap()
            .get(&(tenant_id.into(), plugin_id.into(), key.into()))
            .cloned())
    }

    async fn set_secret(
        &self,
        tenant_id: &str,
        plugin_id: &str,
        key: &str,
        value: &str,
    ) -> RuntimeResult<()> {
        self.records.write().unwrap().insert(
            (tenant_id.into(), plugin_id.into(), key.into()),
            value.into(),
        );
        Ok(())
    }

    async fn delete_secret(
        &self,
        tenant_id: &str,
        plugin_id: &str,
        key: &str,
    ) -> RuntimeResult<bool> {
        Ok(self
            .records
            .write()
            .unwrap()
            .remove(&(tenant_id.into(), plugin_id.into(), key.into()))
            .is_some())
    }
}

#[test]
fn cubesandbox_env_seeding_disables_docker_fallback_when_requested() {
    let env = CubeSandboxEnvConfig {
        active_provider: Some("cubesandbox".into()),
        persistence_mode: Some("durable_volume".into()),
        fallback_enabled: Some(false),
        cubesandbox_api_url: Some("http://cubesandbox.sandbox.svc:3000".into()),
        cubesandbox_domain: Some("sandbox.internal".into()),
        cubesandbox_template_id: Some("agistack-py312".into()),
        cubesandbox_proxy_node_ip: Some("10.0.0.15".into()),
        cubesandbox_proxy_port: Some(8080),
        cubesandbox_api_key: Some("super-secret-cube-key".into()),
        sync_secrets: false,
        ..Default::default()
    };
    let overlay = build_cubesandbox_settings_overlay(&env)
        .expect("non-empty cubesandbox env must produce settings overlay");
    assert_eq!(overlay["active_provider"], "cubesandbox");
    assert_eq!(overlay["persistence_mode"], "durable_volume");
    assert_eq!(overlay["fallback_enabled"], false);
    assert_eq!(
        overlay["cubesandbox_api_url"],
        "http://cubesandbox.sandbox.svc:3000"
    );
    assert_eq!(overlay["cubesandbox_domain"], "sandbox.internal");
    assert_eq!(overlay["cubesandbox_template_id"], "agistack-py312");
    assert_eq!(overlay["cubesandbox_proxy_node_ip"], "10.0.0.15");
    assert_eq!(overlay["cubesandbox_proxy_port"], 8080);
    // Secret API key MUST NEVER appear in non-secret settings overlay.
    assert!(overlay.get("cubesandbox_api_key").is_none());

    // Empty env yields None.
    assert!(build_cubesandbox_settings_overlay(&CubeSandboxEnvConfig::default()).is_none());

    // Decision D-5 Cloud PG+S3 defaults vs loopback SQLite/Docker defaults.
    let d5_durable = CubeSandboxEnvConfig::default().with_d5_cloud_defaults(true, true);
    let durable_overlay = build_cubesandbox_settings_overlay(&d5_durable).unwrap();
    assert_eq!(durable_overlay["active_provider"], "cubesandbox");
    assert_eq!(durable_overlay["persistence_mode"], "durable_volume");
    assert_eq!(durable_overlay["fallback_enabled"], false);

    let d5_docker = CubeSandboxEnvConfig::default().with_d5_cloud_defaults(true, false);
    let docker_overlay = build_cubesandbox_settings_overlay(&d5_docker).unwrap();
    assert_eq!(docker_overlay["active_provider"], "docker");
    assert_eq!(docker_overlay["persistence_mode"], "ephemeral_local_dev");
}

#[test]
fn cubesandbox_env_validates_volume_driver_and_require_durable_workspace_fail_closed() {
    let valid = CubeSandboxEnvConfig {
        cubesandbox_volume_driver: Some("juicefs".into()),
        require_durable_workspace: true,
        persistence_mode: Some("durable_volume".into()),
        active_provider: Some("cubesandbox".into()),
        fallback_enabled: Some(false),
        ..Default::default()
    };
    assert!(valid.validate().is_ok());

    let bad_driver = CubeSandboxEnvConfig {
        cubesandbox_volume_driver: Some("JuiceFS/bad!".into()),
        ..Default::default()
    };
    assert!(bad_driver.validate().is_err());

    let ephemeral_conflict = CubeSandboxEnvConfig {
        require_durable_workspace: true,
        persistence_mode: Some("ephemeral_local_dev".into()),
        ..Default::default()
    };
    assert!(ephemeral_conflict.validate().is_err());

    let docker_conflict = CubeSandboxEnvConfig {
        require_durable_workspace: true,
        active_provider: Some("docker".into()),
        ..Default::default()
    };
    assert!(docker_conflict.validate().is_err());

    let fallback_conflict = CubeSandboxEnvConfig {
        require_durable_workspace: true,
        fallback_enabled: Some(true),
        ..Default::default()
    };
    assert!(fallback_conflict.validate().is_err());
}

#[tokio::test]
async fn cubesandbox_env_seeding_populates_kernel_defaults_and_respects_sync_secrets() {
    let kernel = HostKernel::new("cloud");
    let secrets = Arc::new(InMemorySecretPort::default());
    kernel.attach_secret_port(secrets);

    let initial_env = CubeSandboxEnvConfig {
        active_provider: Some("cubesandbox".into()),
        fallback_enabled: Some(false),
        cubesandbox_api_url: Some("http://cube.svc:3000".into()),
        cubesandbox_api_key: Some("first-secret".into()),
        sync_secrets: false,
        ..Default::default()
    };
    apply_cubesandbox_env_seeding(&kernel, &initial_env).await;

    let mut manifest = PluginManifestV2::new(
        CLOUD_SANDBOX_PLUGIN_ID,
        "Cloud Sandbox",
        "0.2.3",
        PluginRuntimeKind::NativeModule,
    );
    manifest.settings.defaults = json!({
        "active_provider": "cubesandbox",
        "fallback_enabled": true,
        "cubesandbox_api_url": "http://127.0.0.1:3000",
        "docker_image": "agistack/execd:latest"
    });
    let effective = kernel.effective_settings(&manifest);
    assert_eq!(effective.defaults["fallback_enabled"], false);
    assert_eq!(
        effective.defaults["cubesandbox_api_url"],
        "http://cube.svc:3000"
    );
    assert_eq!(effective.defaults["docker_image"], "agistack/execd:latest");

    assert_eq!(
        kernel
            .get_plugin_secret(
                "default",
                CLOUD_SANDBOX_PLUGIN_ID,
                SECRET_CUBESANDBOX_API_KEY
            )
            .await
            .unwrap()
            .as_deref(),
        Some("first-secret")
    );

    // Seed-if-absent preserves existing vault secret when sync_secrets == false.
    let second_env = CubeSandboxEnvConfig {
        cubesandbox_api_key: Some("rotated-secret".into()),
        sync_secrets: false,
        ..Default::default()
    };
    apply_cubesandbox_env_seeding(&kernel, &second_env).await;
    assert_eq!(
        kernel
            .get_plugin_secret(
                "default",
                CLOUD_SANDBOX_PLUGIN_ID,
                SECRET_CUBESANDBOX_API_KEY
            )
            .await
            .unwrap()
            .as_deref(),
        Some("first-secret")
    );

    // Explicit AGISTACK_SANDBOX_SYNC_SECRETS=1 overwrites the vault secret.
    let sync_env = CubeSandboxEnvConfig {
        cubesandbox_api_key: Some("rotated-secret".into()),
        sync_secrets: true,
        ..Default::default()
    };
    apply_cubesandbox_env_seeding(&kernel, &sync_env).await;
    assert_eq!(
        kernel
            .get_plugin_secret(
                "default",
                CLOUD_SANDBOX_PLUGIN_ID,
                SECRET_CUBESANDBOX_API_KEY
            )
            .await
            .unwrap()
            .as_deref(),
        Some("rotated-secret")
    );
}

#[test]
fn shutdown_drain_config_defaults_and_env_overrides() {
    let public: SocketAddr = "0.0.0.0:8000".parse().unwrap();
    let loopback: SocketAddr = "127.0.0.1:8000".parse().unwrap();

    let cloud_pub = resolve_shutdown_drain_config(HostProfile::Cloud, public, false, None, None);
    assert_eq!(cloud_pub.pre_drain_secs, 5);
    assert_eq!(cloud_pub.drain_cap_secs, 30);

    let cloud_local =
        resolve_shutdown_drain_config(HostProfile::Cloud, loopback, false, None, None);
    assert_eq!(cloud_local.pre_drain_secs, 0);
    assert_eq!(cloud_local.drain_cap_secs, 30);

    let desktop = resolve_shutdown_drain_config(HostProfile::Desktop, loopback, true, None, None);
    assert_eq!(desktop.pre_drain_secs, 0);
    assert_eq!(desktop.drain_cap_secs, 3);

    let custom =
        resolve_shutdown_drain_config(HostProfile::Cloud, public, false, Some("12"), Some("45"));
    assert_eq!(custom.pre_drain_secs, 12);
    assert_eq!(custom.drain_cap_secs, 45);
}

#[test]
fn skip_auto_migrate_parses_truthy_and_falsy_values() {
    assert!(!should_skip_auto_migrate(None));
    assert!(!should_skip_auto_migrate(Some("0")));
    assert!(!should_skip_auto_migrate(Some("false")));
    assert!(should_skip_auto_migrate(Some("1")));
    assert!(should_skip_auto_migrate(Some("true")));
    assert!(should_skip_auto_migrate(Some("YES")));
}

#[tokio::test]
async fn decoupled_pre_drain_marks_draining_before_cancelling_shutdown() {
    let dir = std::env::temp_dir().join(format!("agistack-drain-test-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("cloud");
    let ptc = Arc::new(agistack_ptc_wasm::WasmtimePtcRuntime::new());
    let pm = agistack_plugins::PluginManager::new("cloud", &dir, kernel.clone(), ptc);
    let identity = Arc::new(agistack_vault_auth::TenantUserStore::open_in_memory().unwrap());
    let shutdown = ShutdownSignal::new();
    let state = ApiState::new("cloud", kernel, pm, identity).with_shutdown_token(shutdown.clone());

    let trigger = Arc::new(tokio::sync::Notify::new());
    let trigger_wait = Arc::clone(&trigger);
    let drain_task = tokio::spawn(run_decoupled_drain(
        async move { trigger_wait.notified().await },
        state.clone(),
        shutdown.clone(),
        Duration::from_millis(120),
    ));

    tokio::task::yield_now().await;
    assert!(!state.is_draining());
    assert!(!shutdown.is_cancelled());

    trigger.notify_one();
    tokio::time::sleep(Duration::from_millis(30)).await;
    // During pre-drain window: /ready is already draining (503), while listeners stay open.
    assert!(state.is_draining());
    assert!(!shutdown.is_cancelled());

    drain_task.await.unwrap();
    assert!(state.is_draining());
    assert!(shutdown.is_cancelled());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cubesandbox_env_config_debug_redacts_api_key() {
    let secret = "cs_live_super_secret_key_987654321";
    let with_key = CubeSandboxEnvConfig {
        active_provider: Some("cubesandbox".into()),
        cubesandbox_api_url: Some("https://cube.internal:3000".into()),
        cubesandbox_api_key: Some(secret.into()),
        sync_secrets: true,
        ..Default::default()
    };
    let rendered = format!("{with_key:?}");
    assert!(
        !rendered.contains(secret),
        "Debug output must never leak cubesandbox_api_key: {rendered}"
    );
    assert!(
        rendered.contains("[REDACTED]"),
        "Debug output must indicate redaction: {rendered}"
    );
    assert!(rendered.contains("https://cube.internal:3000"));

    let without_key = CubeSandboxEnvConfig::default();
    let rendered_none = format!("{without_key:?}");
    assert!(
        rendered_none.contains("cubesandbox_api_key: None"),
        "Debug output should show None when key absent: {rendered_none}"
    );
}

#[tokio::test]
async fn serve_http_with_drain_keeps_metrics_alive_until_main_drain_finishes() {
    use agistack_api::state::ReadinessCheck;
    use axum::routing::get;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct OkReady;
    #[async_trait]
    impl ReadinessCheck for OkReady {
        async fn check(&self) -> Result<(), String> {
            Ok(())
        }
    }

    let dir = std::env::temp_dir().join(format!("agistack-drain-order-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("cloud");
    let ptc = Arc::new(agistack_ptc_wasm::WasmtimePtcRuntime::new());
    let pm = agistack_plugins::PluginManager::new("cloud", &dir, kernel.clone(), ptc);
    let identity = Arc::new(agistack_vault_auth::TenantUserStore::open_in_memory().unwrap());
    let shutdown = ShutdownSignal::new();
    let state = ApiState::new("cloud", kernel.clone(), pm, identity)
        .with_readiness_check(Arc::new(OkReady))
        .with_shutdown_token(shutdown.clone());

    let in_flight_started = Arc::new(tokio::sync::Notify::new());
    let release_in_flight = Arc::new(tokio::sync::Notify::new());
    let started_clone = Arc::clone(&in_flight_started);
    let release_clone = Arc::clone(&release_in_flight);
    let app = axum::Router::new().route(
        "/slow",
        get(move || {
            let s = Arc::clone(&started_clone);
            let r = Arc::clone(&release_clone);
            async move {
                s.notify_waiters();
                r.notified().await;
                "done"
            }
        }),
    );

    let main_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let main_addr = main_listener.local_addr().unwrap();
    let metrics_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let metrics_addr = metrics_listener.local_addr().unwrap();
    let trigger = Arc::new(tokio::sync::Notify::new());
    let trigger_wait = Arc::clone(&trigger);

    let server_task = tokio::spawn(async move {
        serve_http_with_drain_trigger(
            HttpDrainContext {
                listener: main_listener,
                app,
                state,
                metrics_listener: Some(metrics_listener),
                shutdown_token: shutdown,
                desktop_watchdog: None,
                harness: None,
                drain_cfg: ShutdownDrainConfig {
                    pre_drain_secs: 0,
                    drain_cap_secs: 5,
                },
            },
            async move { trigger_wait.notified().await },
        )
        .await
        .expect("serve_http_with_drain_trigger ok");
    });

    // Open a slow HTTP request to hold the main Axum graceful drain open.
    let started_wait = in_flight_started.notified();
    let slow_client = tokio::spawn(async move {
        let mut stream = tokio::net::TcpStream::connect(main_addr).await.unwrap();
        stream
            .write_all(b"GET /slow HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await.unwrap();
        String::from_utf8_lossy(&resp).into_owned()
    });
    tokio::time::timeout(Duration::from_secs(2), started_wait)
        .await
        .expect("slow request must enter handler");

    // Fire shutdown: main server enters draining phase, but /metrics MUST STAY UP!
    trigger.notify_one();
    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut metrics_stream = tokio::net::TcpStream::connect(metrics_addr)
        .await
        .expect("/metrics must remain reachable during active main HTTP drain");
    metrics_stream
        .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut metrics_buf = Vec::new();
    metrics_stream.read_to_end(&mut metrics_buf).await.unwrap();
    let metrics_text = String::from_utf8_lossy(&metrics_buf);
    assert!(
        metrics_text.contains("200 OK") && metrics_text.contains("agistack_ready 0\n"),
        "expected live 200 /metrics with agistack_ready 0 during drain, got:\n{metrics_text}"
    );

    // Release the slow request so main drain finishes, then metrics server stops cleanly.
    release_in_flight.notify_one();
    let slow_resp = tokio::time::timeout(Duration::from_secs(2), slow_client)
        .await
        .expect("slow request timeout")
        .expect("slow client ok");
    assert!(slow_resp.contains("done"));
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("server task must finish cleanly")
        .expect("server join ok");

    // After server exits, metrics listener must be closed.
    assert!(
        tokio::net::TcpStream::connect(metrics_addr).await.is_err(),
        "/metrics listener must stop after main drain finishes"
    );

    kernel.dispose().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn dispose_future_bounded_caps_cloud_profile_at_four_seconds() {
    assert_eq!(
        dispose_timeout_for_profile(HostProfile::Cloud, false),
        Some(Duration::from_secs(4))
    );
    assert_eq!(
        dispose_timeout_for_profile(HostProfile::Desktop, true),
        Some(Duration::from_secs(1))
    );
    assert_eq!(
        dispose_timeout_for_profile(HostProfile::Desktop, false),
        None
    );

    let completed =
        dispose_future_with_cap(Some(Duration::from_millis(40)), std::future::pending()).await;
    assert!(!completed, "hanging dispose must time out when cap expires");

    let completed_fast = dispose_future_with_cap(Some(Duration::from_secs(4)), async {}).await;
    assert!(completed_fast, "fast Cloud dispose must report completed");
}

#[tokio::test]
async fn cached_s3_readiness_probe_caches_within_ttl_and_surfaces_failure() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let calls = Arc::new(AtomicUsize::new(0));
    let healthy = Arc::new(AtomicBool::new(true));
    let calls_ref = Arc::clone(&calls);
    let healthy_ref = Arc::clone(&healthy);

    let probe = CachedS3ReadinessProbe::with_probe(
        Duration::from_millis(60),
        Duration::from_secs(2),
        Arc::new(move || {
            let c = Arc::clone(&calls_ref);
            let h = Arc::clone(&healthy_ref);
            Box::pin(async move {
                c.fetch_add(1, Ordering::SeqCst);
                if h.load(Ordering::Acquire) {
                    Ok(())
                } else {
                    Err("s3 head_bucket failed".to_string())
                }
            })
        }),
    );

    // 3 probes within TTL hit S3 exactly once.
    probe.check().await.expect("initial healthy");
    probe.check().await.expect("cached healthy 1");
    probe.check().await.expect("cached healthy 2");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Flip S3 unhealthy and wait past TTL -> surfaces failure and caches it within next TTL.
    healthy.store(false, Ordering::Release);
    tokio::time::sleep(Duration::from_millis(80)).await;
    let err = probe.check().await.expect_err("must surface S3 failure");
    assert!(err.contains("s3"), "unexpected S3 error: {err}");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(probe.check().await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // Recover S3 and wait past TTL -> healthy again.
    healthy.store(true, Ordering::Release);
    tokio::time::sleep(Duration::from_millis(80)).await;
    probe.check().await.expect("must recover after TTL");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[test]
fn cubesandbox_env_overlay_canonicalizes_provider_aliases() {
    for (raw, expected) in [
        ("dind", "docker"),
        ("CONTAINER", "docker"),
        ("docker", "docker"),
        ("cube", "cubesandbox"),
        ("cube_sandbox", "cubesandbox"),
        ("CubeSandbox", "cubesandbox"),
    ] {
        assert_eq!(canonicalize_active_sandbox_provider(raw), expected);
        let cfg = CubeSandboxEnvConfig {
            active_provider: Some(raw.into()),
            ..Default::default()
        };
        let overlay = build_cubesandbox_settings_overlay(&cfg).expect("overlay");
        assert_eq!(overlay["active_provider"], expected);
    }
}
