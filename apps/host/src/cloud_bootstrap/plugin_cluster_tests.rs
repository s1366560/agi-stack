//! Unit and live PostgreSQL 16 + loopback HTTP S3 multi-replica Cloud plugin sync tests
//! (RFC 0001 Phases 2–3).

#[path = "plugin_cluster_test_harness.rs"]
mod harness;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use agistack_plugins::agipkg;
use agistack_plugins::cluster_backend::{
    ClusterSyncConfig, ClusterSyncPhase, PluginArtifactBlobStore, PluginManagementMode,
};
use agistack_plugins::PluginInstallRequest;
use agistack_storage_pg::plugin_registry::PluginSyncPhase;
use agistack_storage_pg::PgStore;
use agistack_storage_s3::S3PluginArtifactStore;
use serde_json::{json, Value};

use super::*;
use harness::{
    build_signed_echo_pkg, http_get, s3_test_config, LoopbackS3Server, SpawnPodParams, TestPod,
};

#[test]
fn management_mode_and_sync_config_env_parsers_validate_and_clamp() {
    assert_eq!(
        resolve_plugin_management_mode_from(None).unwrap(),
        PluginManagementMode::Dynamic
    );
    assert_eq!(
        resolve_plugin_management_mode_from(Some("dynamic")).unwrap(),
        PluginManagementMode::Dynamic
    );
    assert_eq!(
        resolve_plugin_management_mode_from(Some("declarative_only")).unwrap(),
        PluginManagementMode::DeclarativeOnly
    );
    assert_eq!(
        resolve_plugin_management_mode_from(Some("declarative-only")).unwrap(),
        PluginManagementMode::DeclarativeOnly
    );
    assert!(resolve_plugin_management_mode_from(Some("bogus")).is_err());

    let cfg = resolve_cluster_sync_config_from(Some("1"), Some("999999"), Some("1"), Some("1"));
    assert_eq!(cfg.periodic_reconcile_interval, Duration::from_secs(2));
    assert_eq!(cfg.data_plane_catchup_timeout, Duration::from_millis(3_000));
    assert_eq!(cfg.heartbeat_interval, Duration::from_secs(2));
    assert_eq!(cfg.gc_interval, Duration::from_secs(10));
}

#[tokio::test]
async fn s3_plugin_artifact_blob_adapter_put_get_delete_and_tamper_over_loopback_http_s3() {
    let (s3_srv, endpoint, s3_task) = LoopbackS3Server::start().await;
    let store = S3PluginArtifactStore::connect_with_config(&s3_test_config(endpoint), "proj-s3")
        .await
        .expect("connect loopback S3");
    let adapter = S3PluginArtifactBlobAdapter::new(store);

    let payload = b"immutable-signed-agipkg-payload".to_vec();
    let sha = agistack_plugins::cluster_sync::package_sha256(&payload);
    adapter
        .put_once_expected(&sha, 1, payload.clone())
        .await
        .expect("initial PUT succeeds");
    // Idempotent 412 with identical bytes succeeds.
    adapter
        .put_once_expected(&sha, 1, payload.clone())
        .await
        .expect("identical 412 retry succeeds");
    assert_eq!(adapter.get_verified(&sha, 1).await.unwrap(), payload);

    // Tampered bytes on S3 are rejected by SHA-256 verification.
    assert!(s3_srv.tamper_matching(&sha, b"tampered-corrupt-bytes".to_vec()));
    let err = adapter.get_verified(&sha, 1).await.unwrap_err();
    assert!(
        err.to_ascii_lowercase().contains("digest")
            || err.to_ascii_lowercase().contains("mismatch"),
        "expected digest mismatch, got {err}"
    );

    // Delete succeeds and subsequent GET fails cleanly with not found.
    adapter.delete_unreferenced(&sha, 1).await.unwrap();
    let missing = adapter.get_verified(&sha, 1).await.unwrap_err();
    assert!(missing.contains("not found"), "got {missing}");
    s3_task.abort();
}

fn install_req(path: &std::path::Path) -> PluginInstallRequest {
    PluginInstallRequest {
        spec: path.display().to_string(),
        accept_risk: false,
        risk_reason: None,
        allow_incompatible: false,
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL pointing to PostgreSQL 16"]
async fn pg16_dual_host_plugin_sync_dropped_notify_cold_start_rollback_and_tamper_e2e() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL").or_else(|_| std::env::var("DATABASE_URL"))
    else {
        return;
    };
    let pg = PgStore::connect(&url, 16).await.expect("connect pg16");
    pg.migrate().await.expect("migrate pg16");

    let (s3_srv, s3_endpoint, s3_task) = LoopbackS3Server::start().await;
    let project_id = format!(
        "proj_pr4a_{}",
        &uuid::Uuid::new_v4().simple().to_string()[..10]
    );
    let profile_name = "cloud";
    let s3_store =
        S3PluginArtifactStore::connect_with_config(&s3_test_config(s3_endpoint), &project_id)
            .await
            .expect("connect loopback S3");

    let tmp = tempfile::tempdir().unwrap();
    let market_dir = tmp.path().join("market");
    std::fs::create_dir_all(&market_dir).unwrap();
    let key_path = tmp.path().join("pub.key");
    let _key_id = agipkg::keygen(&key_path).unwrap();
    let pub_b64 = std::fs::read_to_string(tmp.path().join("pub.pub")).unwrap();

    let (pkg_v1, _sha_v1, _dir_v1) =
        build_signed_echo_pkg(&market_dir, "1.0.0", "export const VER = 'v1';", &key_path);
    let (pkg_v2, _sha_v2, dir_v2) =
        build_signed_echo_pkg(&market_dir, "2.0.0", "export const VER = 'v2';", &key_path);
    let (pkg_v3, sha_v3, _dir_v3) =
        build_signed_echo_pkg(&market_dir, "3.0.0", "export const VER = 'v3';", &key_path);

    let fast_cfg = ClusterSyncConfig {
        periodic_reconcile_interval: Duration::from_millis(120),
        periodic_jitter_fraction: 0.0,
        heartbeat_interval: Duration::from_millis(80),
        heartbeat_lease_ttl_ms: 30_000,
        task_poll_interval: Duration::from_millis(60),
        ..Default::default()
    };

    let pod_a = TestPod::spawn(SpawnPodParams {
        root: tmp.path(),
        replica_id: "pod-a",
        project_id: &project_id,
        profile_name,
        pg: &pg,
        s3_artifacts: s3_store.clone(),
        market_dir: &market_dir,
        drop_notify: None,
        fast_sync: fast_cfg.clone(),
    })
    .await;
    let drop_b_notify = Arc::new(AtomicBool::new(false));
    let pod_b = TestPod::spawn(SpawnPodParams {
        root: tmp.path(),
        replica_id: "pod-b",
        project_id: &project_id,
        profile_name,
        pg: &pg,
        s3_artifacts: s3_store.clone(),
        market_dir: &market_dir,
        drop_notify: Some(Arc::clone(&drop_b_notify)),
        fast_sync: fast_cfg.clone(),
    })
    .await;

    let workers_a = pod_a
        .pm
        .start_cluster_workers(Vec::new(), None, true)
        .await
        .unwrap();
    let workers_b = pod_b
        .pm
        .start_cluster_workers(Vec::new(), None, true)
        .await
        .unwrap();

    for _ in 0..40 {
        if pod_a.pm.cluster_readiness().unwrap().boot_synced
            && pod_b.pm.cluster_readiness().unwrap().boot_synced
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(pod_a.pm.cluster_readiness().unwrap().boot_synced);
    assert!(pod_b.pm.cluster_readiness().unwrap().boot_synced);

    // 1. Trust publisher and install test.echo v1 on Pod A -> Pod B converges via real PG NOTIFY.
    pod_a
        .pm
        .add_trusted_publisher_cluster(pub_b64.trim(), Some("PG16 Test Pub".into()))
        .await
        .unwrap();
    let install_v1 = pod_a
        .pm
        .enqueue_install_cluster(
            install_req(&pkg_v1),
            agistack_plugins::ClusterInstallOptions {
                idempotency_key: Some("idem-v1".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(!install_v1.id.is_empty());

    let mut b_got_v1 = false;
    for _ in 0..60 {
        let (st, body) = http_get(pod_b.api_addr, "/api/v1/p/test.echo/version", None).await;
        if st == 200 && body.contains("\"1.0.0\"") {
            b_got_v1 = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    assert!(
        b_got_v1,
        "Pod B must converge to test.echo v1 via PG NOTIFY"
    );

    let (st_list, list_body) =
        http_get(pod_b.api_addr, "/api/v1/plugins", Some(&pod_b.sa_token)).await;
    assert_eq!(st_list, 200);
    assert!(list_body.contains("test.echo") && list_body.contains("1.0.0"));

    let (st_asset1, asset1_body) = http_get(
        pod_b.api_addr,
        "/api/v1/plugins/test.echo/assets/ui/app.js",
        None,
    )
    .await;
    assert_eq!(st_asset1, 200);
    assert_eq!(asset1_body, "export const VER = 'v1';");

    // 2. Dropped-NOTIFY periodic catch-up hard proof (all 4 assertions on Pod B!).
    drop_b_notify.store(true, Ordering::SeqCst);
    pod_a
        .pm
        .enqueue_install_cluster(
            install_req(&pkg_v2),
            agistack_plugins::ClusterInstallOptions {
                idempotency_key: Some("idem-v2".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let mut a_on_v2 = false;
    for _ in 0..60 {
        if pod_a
            .pm
            .kernel()
            .active_manifest("test.echo")
            .is_some_and(|m| m.version == "2.0.0")
        {
            a_on_v2 = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    assert!(a_on_v2, "Pod A must finish upgrading test.echo to 2.0.0");

    let cfg_rev = pod_a.pm.patch_revision().unwrap();
    pod_a
        .pm
        .update_plugin_config_at_revision(
            "test.echo",
            json!({ "greeting": "cloud-v2" }),
            None,
            Some(cfg_rev),
        )
        .await
        .unwrap();

    let pg_reg = pg
        .plugin_registry(&project_id, profile_name, Some("pr4a-cluster"))
        .unwrap();
    let head_v2 = pg_reg.get_head().await.unwrap().unwrap();

    let mut b_periodic_ok = false;
    for _ in 0..60 {
        let (st, body) = http_get(pod_b.api_addr, "/api/v1/p/test.echo/version", None).await;
        let reps = pg_reg.list_live_replicas(0).await.unwrap();
        let rep_b = reps.iter().find(|r| r.replica_id == "pod-b");
        if st == 200
            && body.contains("\"2.0.0\"")
            && body.contains("\"cloud-v2\"")
            && rep_b.is_some_and(|r| {
                r.applied_revision >= head_v2.desired_revision
                    && r.sync_phase == PluginSyncPhase::Synced
            })
        {
            b_periodic_ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    assert!(
        b_periodic_ok,
        "Pod B must converge to v2 + config via periodic reconcile with NOTIFY completely dropped"
    );

    // Hard proof (a): PG plugin_replica_state shows applied_revision >= desired_revision & Synced.
    let live_reps = pg_reg.list_live_replicas(0).await.unwrap();
    let rep_b = live_reps
        .iter()
        .find(|r| r.replica_id == "pod-b")
        .expect("pod-b heartbeat row in PG");
    assert!(rep_b.applied_revision >= head_v2.desired_revision);
    assert_eq!(rep_b.sync_phase, PluginSyncPhase::Synced);

    // Hard proof (b): Pod B mounted plugin version == 2.0.0 and dir_sha256 matches PG/S3.
    let b_manifest = pod_b.pm.kernel().active_manifest("test.echo").unwrap();
    assert_eq!(b_manifest.version, "2.0.0");
    assert_eq!(
        pod_b.pm.installed_artifact_digest("test.echo").unwrap(),
        dir_v2
    );

    // Hard proof (c): Pod B GET /api/v1/plugins/test.echo/assets/ui/app.js returns 200 with v2 digest.
    let (st_asset2, asset2_body) = http_get(
        pod_b.api_addr,
        "/api/v1/plugins/test.echo/assets/ui/app.js",
        None,
    )
    .await;
    assert_eq!(st_asset2, 200);
    assert_eq!(asset2_body, "export const VER = 'v2';");
    assert_eq!(
        agistack_plugins::cluster_sync::package_sha256(asset2_body.as_bytes()),
        agistack_plugins::cluster_sync::package_sha256(b"export const VER = 'v2';")
    );

    // Hard proof (d): Pod B GET /api/v1/p/test.echo/version returns 200 with v2 + updated config.
    let (st_route2, route2_body) =
        http_get(pod_b.api_addr, "/api/v1/p/test.echo/version", None).await;
    assert_eq!(st_route2, 200);
    let route2_json: Value = serde_json::from_str(&route2_body).unwrap();
    assert_eq!(route2_json["version"], "2.0.0");
    assert_eq!(route2_json["greeting"], "cloud-v2");

    // 3. Cold-start empty-dir Pod C: /ready == 503 before sync, /ready == 200 + v2 route after sync.
    let pod_c = TestPod::spawn(SpawnPodParams {
        root: tmp.path(),
        replica_id: "pod-c",
        project_id: &project_id,
        profile_name,
        pg: &pg,
        s3_artifacts: s3_store.clone(),
        market_dir: &market_dir,
        drop_notify: None,
        fast_sync: fast_cfg.clone(),
    })
    .await;
    let (c_ready_before, c_ready_body) = http_get(pod_c.api_addr, "/ready", None).await;
    assert_eq!(
        c_ready_before, 503,
        "cold-start Pod C /ready must be 503: {c_ready_body}"
    );

    let workers_c = pod_c
        .pm
        .start_cluster_workers(Vec::new(), None, true)
        .await
        .unwrap();
    let mut c_ready = false;
    for _ in 0..60 {
        let (st, _) = http_get(pod_c.api_addr, "/ready", None).await;
        if st == 200 {
            c_ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    assert!(c_ready, "Pod C /ready must flip to 200 after boot sync");
    let (st_c_route, c_route_body) =
        http_get(pod_c.api_addr, "/api/v1/p/test.echo/version", None).await;
    assert_eq!(st_c_route, 200);
    let c_route_json: Value = serde_json::from_str(&c_route_body).unwrap();
    assert_eq!(c_route_json["version"], "2.0.0");
    assert_eq!(c_route_json["greeting"], "cloud-v2");

    // 4. Rollback v2 -> v1 increments desired_revision monotonically and converges Pod C to v1.
    drop_b_notify.store(false, Ordering::SeqCst);
    let snap_before_rb = pg_reg.get_desired_snapshot().await.unwrap().unwrap();
    let rev_before_rb = snap_before_rb.head.desired_revision;
    let current_parallel_rev = snap_before_rb
        .packages
        .iter()
        .find(|p| p.plugin_id == "test.echo")
        .unwrap()
        .parallel_revision as u64;
    pod_a
        .pm
        .enqueue_rollback_cluster(
            "test.echo",
            current_parallel_rev,
            None,
            Some("idem-rb".into()),
        )
        .await
        .unwrap();
    let mut c_rolled_back = false;
    for _ in 0..60 {
        let (st, body) = http_get(pod_c.api_addr, "/api/v1/p/test.echo/version", None).await;
        if st == 200 && body.contains("\"1.0.0\"") {
            c_rolled_back = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    assert!(
        c_rolled_back,
        "Pod C must converge back to v1 after rollback"
    );
    assert!(pg_reg.get_head().await.unwrap().unwrap().desired_revision > rev_before_rb);

    // 5. Tampered S3 archive bytes: Pod D rejects tampered v3, marks degraded, exposes metric == 1.
    pod_a
        .pm
        .enqueue_install_cluster(
            install_req(&pkg_v3),
            agistack_plugins::ClusterInstallOptions {
                idempotency_key: Some("idem-v3".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let mut a_on_v3 = false;
    for _ in 0..60 {
        if pod_a
            .pm
            .kernel()
            .active_manifest("test.echo")
            .is_some_and(|m| m.version == "3.0.0")
        {
            a_on_v3 = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    assert!(a_on_v3, "Pod A must finish publishing v3 to S3");

    // Corrupt v3 blob bytes inside S3 BEFORE Pod D boots.
    assert!(s3_srv.tamper_matching(&sha_v3, b"malicious-tampered-v3-archive".to_vec()));
    let pod_d = TestPod::spawn(SpawnPodParams {
        root: tmp.path(),
        replica_id: "pod-d",
        project_id: &project_id,
        profile_name,
        pg: &pg,
        s3_artifacts: s3_store.clone(),
        market_dir: &market_dir,
        drop_notify: None,
        fast_sync: fast_cfg.clone(),
    })
    .await;
    let err_d = pod_d.pm.reconcile_from_cluster_once().await.unwrap_err();
    assert!(!err_d.is_empty());
    let rd = pod_d.pm.cluster_readiness().unwrap();
    assert!(rd.degraded);
    assert_eq!(rd.phase, ClusterSyncPhase::Degraded);
    assert!(!rd.boot_synced);
    assert!(pod_d.pm.kernel().active_manifest("test.echo").is_none());

    let (st_d_ready, _) = http_get(pod_d.api_addr, "/ready", None).await;
    assert_eq!(st_d_ready, 503);
    let (st_d_metrics, d_metrics_text) = http_get(pod_d.metrics_addr, "/metrics", None).await;
    assert_eq!(st_d_metrics, 200);
    assert!(
        d_metrics_text.contains("agistack_plugin_sync_degraded 1"),
        "expected degraded metric 1, got:\n{d_metrics_text}"
    );

    // 6. SIGTERM draining marks Pod B `draining` in PG, and uninstall removes test.echo cleanly.
    pod_b.pm.mark_cluster_draining().await.unwrap();
    let reps_after_drain = pg_reg.list_live_replicas(0).await.unwrap();
    let drained_b = reps_after_drain
        .iter()
        .find(|r| r.replica_id == "pod-b")
        .unwrap();
    assert_eq!(drained_b.sync_phase, PluginSyncPhase::Draining);

    pod_a
        .pm
        .enqueue_uninstall_cluster("test.echo", Some("idem-uninst".into()))
        .await
        .unwrap();
    let mut a_uninstalled = false;
    for _ in 0..60 {
        if pod_a.pm.kernel().active_manifest("test.echo").is_none() {
            a_uninstalled = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    assert!(a_uninstalled, "test.echo must uninstall cleanly");

    workers_a.abort_all();
    workers_b.abort_all();
    workers_c.abort_all();
    pod_a.abort_servers();
    pod_b.abort_servers();
    pod_c.abort_servers();
    pod_d.abort_servers();
    s3_task.abort();
}
