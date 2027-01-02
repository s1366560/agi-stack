//! Runtime resilience tests: tampered S3 rejection, single-flight bounded data-plane catch-up,
//! `DeclarativeOnly` mode, crashed worker lease takeover, single-replica first-boot bootstrap,
//! pin-aware S3 GC release-lease-on-error, and `LocalFsBackend` zero regression.

use std::sync::Arc;
use std::time::Duration;

use agistack_runtime::HostKernel;
use serde_json::json;

use super::test_support::*;
use super::test_support_mocks::*;
use crate::agipkg;
use crate::cluster_backend::*;
use crate::cluster_sync::CatchUpOutcome;
use crate::manager::PluginManager;

#[tokio::test]
async fn tampered_s3_blob_is_rejected_and_marks_replica_degraded_and_catchup_coalesces() {
    let tmp = tempfile::tempdir().unwrap();
    let key_path = tmp.path().join("pub.key");
    agipkg::keygen(&key_path).unwrap();
    let pub_b64 = std::fs::read_to_string(tmp.path().join("pub.pub")).unwrap();
    let pkg_v1 =
        build_signed_declarative_agipkg(tmp.path(), "test.tamper", "1.0.0", "good", &key_path);
    let archive_sha = agipkg::sha256(&std::fs::read(&pkg_v1).unwrap());

    let state = MockStateStore::new("proj-test", "cloud");
    let blobs = Arc::new(MockBlobStore::default());
    let broker = MockSyncBroker::new();
    let shared_kv = Arc::new(InMemKvAndSecrets::default());

    let pod_a = make_cluster_manager(
        &tmp.path().join("pod-a"),
        "pod-a",
        state.clone(),
        blobs.clone(),
        broker.clone(),
        shared_kv.clone(),
    );
    let pod_b = make_cluster_manager(
        &tmp.path().join("pod-b"),
        "pod-b",
        state.clone(),
        blobs.clone(),
        broker.clone(),
        shared_kv.clone(),
    );

    pod_a
        .add_trusted_publisher_cluster(&pub_b64, None)
        .await
        .unwrap();
    pod_a
        .enqueue_install_cluster(
            install_req(pkg_v1.display().to_string()),
            crate::ClusterInstallOptions::default(),
        )
        .await
        .unwrap();
    assert!(pod_a.run_cluster_task_once().await.unwrap());

    // Tamper with the stored S3 blob bytes BEFORE Pod B syncs!
    blobs.tamper(&archive_sha, 1, b"corrupted-malicious-bytes".to_vec());
    let err = pod_b.reconcile_from_cluster_once().await.unwrap_err();
    assert!(err.contains("SHA-256 mismatch"), "got {err}");
    let r_bad = pod_b.cluster_readiness().unwrap();
    assert!(r_bad.degraded);
    assert_eq!(r_bad.phase, ClusterSyncPhase::Degraded);
    assert!(!r_bad.boot_synced);
    assert!(pod_b.manifest_for("test.tamper").is_none());
    assert_eq!(
        pod_b
            .catch_up_for_data_plane(Duration::from_secs(1))
            .await
            .unwrap(),
        CatchUpOutcome::Degraded
    );

    // Restore authentic bytes and verify single-flight coalesced data-plane catch-up on a fresh Pod C.
    blobs.tamper(&archive_sha, 1, std::fs::read(&pkg_v1).unwrap());
    blobs.set_delay_ms(60);
    let pod_c = make_cluster_manager(
        &tmp.path().join("pod-c"),
        "pod-c",
        state.clone(),
        blobs.clone(),
        broker.clone(),
        shared_kv.clone(),
    );
    // Timeout shorter than blob delay -> TimedOut (API maps to 503 PLUGIN_SYNCING).
    let timed_out = pod_c
        .catch_up_for_data_plane(Duration::from_millis(15))
        .await
        .unwrap();
    assert_eq!(timed_out, CatchUpOutcome::TimedOut);

    // Wait for in-flight leader to clear, then fire 3 concurrent callers -> coalesced into 1 catch-up!
    tokio::time::sleep(Duration::from_millis(90)).await;
    let pod_d = make_cluster_manager(
        &tmp.path().join("pod-d"),
        "pod-d",
        state.clone(),
        blobs.clone(),
        broker.clone(),
        shared_kv,
    );
    let (r1, r2, r3) = tokio::join!(
        pod_d.catch_up_for_data_plane(Duration::from_secs(2)),
        pod_d.catch_up_for_data_plane(Duration::from_secs(2)),
        pod_d.catch_up_for_data_plane(Duration::from_secs(2)),
    );
    assert_eq!(r1.unwrap(), CatchUpOutcome::Converged);
    assert_eq!(r2.unwrap(), CatchUpOutcome::Converged);
    assert_eq!(r3.unwrap(), CatchUpOutcome::Converged);
    assert_eq!(
        pod_d.cluster_readiness().unwrap().catchup_total,
        1,
        "concurrent callers must coalesce into a single catch-up flight"
    );
}

#[tokio::test]
async fn declarative_only_mode_blocks_all_runtime_writes_and_crashed_worker_lease_is_reclaimed() {
    let tmp = tempfile::tempdir().unwrap();
    let state = MockStateStore::new("proj-test", "cloud");
    let blobs = Arc::new(MockBlobStore::default());
    let broker = MockSyncBroker::new();
    let shared_kv = Arc::new(InMemKvAndSecrets::default());
    let pod = make_cluster_manager(
        &tmp.path().join("pod"),
        "pod-a",
        state.clone(),
        blobs,
        broker,
        shared_kv,
    );

    // DeclarativeOnly mode fails closed with PLUGIN_MANAGEMENT_DECLARATIVE_ONLY on writes, allows reads.
    pod.set_management_mode(PluginManagementMode::DeclarativeOnly);
    assert!(pod.list_plugins_versioned().await.is_ok());
    assert_eq!(
        pod.delete_retained_data("test.demo", "generation", 1, 1)
            .await
            .unwrap_err(),
        ERR_DECLARATIVE_ONLY
    );
    assert_eq!(
        pod.retry_retirement("test.demo", "generation")
            .await
            .unwrap_err(),
        ERR_DECLARATIVE_ONLY
    );
    assert_eq!(
        pod.toggle_plugin("any", true, false).await.unwrap_err(),
        ERR_DECLARATIVE_ONLY
    );
    assert_eq!(
        pod.add_trusted_publisher_cluster("abc", None)
            .await
            .unwrap_err(),
        ERR_DECLARATIVE_ONLY
    );
    assert_eq!(
        pod.enqueue_install_cluster(install_req("demo"), crate::ClusterInstallOptions::default())
            .await
            .unwrap_err(),
        ERR_DECLARATIVE_ONLY
    );

    // Crashed worker lease expiry takeover: Pod A claims -> clock advances past lease -> Pod B reclaims!
    pod.set_management_mode(PluginManagementMode::Dynamic);
    state
        .enqueue_task(&ClusterEnqueueTaskInput {
            task_id: "task-takeover".into(),
            batch_id: None,
            plugin_id: "test.takeover".into(),
            operation: ClusterTaskOperation::Install,
            idempotency_key: None,
            expected_patch_revision: None,
            request_json: json!({}),
        })
        .await
        .unwrap();
    let c1 = state
        .claim_next_task("pod-a", 1_000, 2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(c1.lease_epoch, 1);
    assert!(state
        .claim_next_task("pod-b", 1_000, 2)
        .await
        .unwrap()
        .is_none());
    state.advance_clock_ms(2_000);
    let c2 = state
        .claim_next_task("pod-b", 1_000, 2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(c2.lease_epoch, 2);
    assert_eq!(c2.claimed_by_replica.as_deref(), Some("pod-b"));

    // LocalFsBackend (unattached) zero regression check.
    let local_pm = PluginManager::new(
        "desktop",
        &tmp.path().join("local"),
        HostKernel::new("local"),
        Arc::new(DummyPtc),
    );
    assert!(!local_pm.is_cluster_mode());
    assert!(local_pm.cluster_readiness().is_none());
    assert_eq!(
        local_pm
            .catch_up_for_data_plane(Duration::from_secs(1))
            .await
            .unwrap(),
        CatchUpOutcome::AlreadyCurrent
    );
}

#[tokio::test]
async fn single_replica_first_boot_bootstrap_contention_provisions_once_and_converges_both_pods() {
    let tmp = tempfile::tempdir().unwrap();
    let key_path = tmp.path().join("pub.key");
    let key_id = agipkg::keygen(&key_path).unwrap();
    let pub_b64 = std::fs::read_to_string(tmp.path().join("pub.pub")).unwrap();
    let pkg = build_signed_declarative_agipkg(tmp.path(), "test.boot", "1.0.0", "boot", &key_path);

    let state = MockStateStore::new("proj-boot", "cloud");
    state.seed_trusted_publisher(&key_id, &pub_b64);
    let blobs = Arc::new(MockBlobStore::default());
    let broker = MockSyncBroker::new();
    let shared_kv = Arc::new(InMemKvAndSecrets::default());

    let pod_a = make_cluster_manager(
        &tmp.path().join("pod-a"),
        "pod-a",
        state.clone(),
        blobs.clone(),
        broker.clone(),
        shared_kv.clone(),
    );
    let pod_b = make_cluster_manager(
        &tmp.path().join("pod-b"),
        "pod-b",
        state.clone(),
        blobs,
        broker,
        shared_kv,
    );

    let defaults = vec![pkg.display().to_string()];
    *pod_a
        .cluster_runtime()
        .unwrap()
        .boot_default_plugins
        .write()
        .unwrap() = defaults.clone();
    *pod_b
        .cluster_runtime()
        .unwrap()
        .boot_default_plugins
        .write()
        .unwrap() = defaults.clone();

    // Both replicas enqueue bootstrap concurrently (deduplicated via Idempotency-Key).
    let (e1, e2) = tokio::join!(
        pod_a.enqueue_cluster_bootstrap_task(&defaults),
        pod_b.enqueue_cluster_bootstrap_task(&defaults),
    );
    e1.unwrap();
    e2.unwrap();
    assert_eq!(state.list_tasks(10).await.unwrap().len(), 1);

    // Before bootstrap runs, neither replica is ready (`boot_synced == false`).
    let ra0 = pod_a.reconcile_from_cluster_once().await.unwrap();
    let rb0 = pod_b.reconcile_from_cluster_once().await.unwrap();
    assert!(!ra0.boot_synced);
    assert!(!rb0.boot_synced);

    // Only ONE replica claims & executes the single Bootstrap task.
    let claimed_a = pod_a.run_cluster_task_once().await.unwrap();
    let claimed_b = pod_b.run_cluster_task_once().await.unwrap();
    assert!(
        claimed_a ^ claimed_b,
        "exactly one replica must execute the single cluster bootstrap task"
    );
    let head = state.get_head().await.unwrap().unwrap();
    assert_eq!(head.bootstrap_status, ClusterBootstrapStatus::Completed);
    assert_eq!(head.desired_revision, 1);

    // Both replicas converge and mount `test.boot` v1.0.0.
    let ra2 = pod_a.reconcile_from_cluster_once().await.unwrap();
    let rb2 = pod_b.reconcile_from_cluster_once().await.unwrap();
    assert!(ra2.boot_synced);
    assert!(rb2.boot_synced);
    assert_eq!(pod_a.manifest_for("test.boot").unwrap().version, "1.0.0");
    assert_eq!(pod_b.manifest_for("test.boot").unwrap().version, "1.0.0");
}
