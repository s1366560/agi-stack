//! Targeted regression tests for Review Fix Round 1/5 — Part 2 (I4, I5, I6 catch-up loop, I7, M2, M3).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use super::catchup::CatchUpOutcome;
use super::reconciler::run_replica_sync_loop;
use super::test_support::MockStateStore;
use super::test_support_mocks::{
    build_signed_declarative_agipkg, install_req, make_cluster_manager, InMemKvAndSecrets,
    MockBlobStore, MockSyncBroker,
};
use super::tests_review_fixes::{make_profile_manager, NativeRowFactory, ProfileManagerParams};
use crate::agipkg;
use crate::cluster_backend::*;
use crate::fiber_bridge::PluginUpdateRequest;
use crate::market::{MarketIndexConfig, MarketIndexKind};
use crate::{ClusterInstallOptions, ClusterUpdateOptions};

#[tokio::test]
async fn i4_seeded_version_pin_mismatched_update_downgrade_and_safe_mode() {
    let tmp = tempfile::tempdir().unwrap();
    let seed_dir = tmp.path().join("seed");
    std::fs::create_dir_all(&seed_dir).unwrap();
    let key_path = tmp.path().join("pub.key");
    let _key_id = agipkg::keygen(&key_path).unwrap();
    let pub_b64 = std::fs::read_to_string(tmp.path().join("pub.pub")).unwrap();

    let pkg_v1 = build_signed_declarative_agipkg(
        &seed_dir,
        "test.upg",
        "1.0.0",
        "<html>v1</html>",
        &key_path,
    );
    let _pkg_v2 = build_signed_declarative_agipkg(
        &seed_dir,
        "test.upg",
        "2.0.0",
        "<html>v2</html>",
        &key_path,
    );
    let pkg_other = build_signed_declarative_agipkg(
        tmp.path(),
        "test.other",
        "2.0.0",
        "<html>other</html>",
        &key_path,
    );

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
    *pod.seed_plugins_dir.write().unwrap() = Some(seed_dir);
    pod.register_native_plugin(Arc::new(NativeRowFactory));

    pod.add_trusted_publisher_cluster(&pub_b64, None)
        .await
        .unwrap();

    // 1. Seeded version-pinned install: `@2.0.0` MUST pick v2.0.0 even when v1.0.0 is also in seed_dir!
    pod.enqueue_install_cluster(
        install_req("test.upg@2.0.0"),
        ClusterInstallOptions::default(),
    )
    .await
    .unwrap();
    assert!(pod.run_cluster_task_once().await.unwrap());
    assert_eq!(pod.manifest_for("test.upg").unwrap().version, "2.0.0");

    // 2. Mismatched plugin ID on Update MUST fail cleanly!
    let t_mis = pod
        .enqueue_update_cluster(
            "test.upg",
            PluginUpdateRequest {
                local_spec: Some(pkg_other.display().to_string()),
                ..Default::default()
            },
            ClusterUpdateOptions::default(),
        )
        .await
        .unwrap();
    assert!(pod.run_cluster_task_once().await.unwrap());
    let mis_snap = pod.get_task_cluster(&t_mis.id).await.unwrap().unwrap();
    assert_eq!(mis_snap.status, crate::task_queue::PluginTaskStatus::Failed);
    assert!(
        mis_snap.error.unwrap_or_default().contains("plugin_id"),
        "expected mismatched plugin_id error"
    );

    // 3. Downgrade 2.0.0 -> 1.0.0 without allow_downgrade MUST fail, and with allow_downgrade MUST succeed!
    let t_dg_fail = pod
        .enqueue_update_cluster(
            "test.upg",
            PluginUpdateRequest {
                local_spec: Some(pkg_v1.display().to_string()),
                allow_downgrade: false,
                ..Default::default()
            },
            ClusterUpdateOptions::default(),
        )
        .await
        .unwrap();
    assert!(pod.run_cluster_task_once().await.unwrap());
    let dg_fail = pod.get_task_cluster(&t_dg_fail.id).await.unwrap().unwrap();
    assert_eq!(dg_fail.status, crate::task_queue::PluginTaskStatus::Failed);
    assert!(dg_fail.error.unwrap_or_default().contains("downgrade"));

    let t_dg_ok = pod
        .enqueue_update_cluster(
            "test.upg",
            PluginUpdateRequest {
                local_spec: Some(pkg_v1.display().to_string()),
                allow_downgrade: true,
                ..Default::default()
            },
            ClusterUpdateOptions::default(),
        )
        .await
        .unwrap();
    assert!(pod.run_cluster_task_once().await.unwrap());
    let dg_ok = pod.get_task_cluster(&t_dg_ok.id).await.unwrap().unwrap();
    assert_eq!(dg_ok.status, crate::task_queue::PluginTaskStatus::Done);
    assert_eq!(pod.manifest_for("test.upg").unwrap().version, "1.0.0");

    // 4. Safe Mode (`external_plugins_disabled`) blocks install/update enqueue and unloads external plugins!
    pod.external_disabled.store(true, Ordering::Release);
    assert!(pod
        .enqueue_install_cluster(
            install_req("test.upg@2.0.0"),
            ClusterInstallOptions::default()
        )
        .await
        .unwrap_err()
        .contains("external plugins disabled"));
    assert!(pod
        .enqueue_update_cluster(
            "test.upg",
            PluginUpdateRequest::default(),
            ClusterUpdateOptions::default()
        )
        .await
        .unwrap_err()
        .contains("external plugins disabled"));
    state.set_row_enabled("native.row", "native.row", ClusterRowSource::Native, true);
    pod.reconcile_from_cluster_once().await.unwrap();
    assert!(!pod.runtime().plugin_registry().is_active("test.upg"));
    assert!(pod.runtime().plugin_registry().is_active("native.row"));
    assert_eq!(pod.adapter_usage().await.unwrap()["complete"], false);
}

struct FlakyFirstSubscribeBroker {
    attempts: AtomicUsize,
}

struct IdleStream;

#[async_trait]
impl SyncHintStream for IdleStream {
    async fn next_event(&mut self) -> SyncBrokerEvent {
        std::future::pending().await
    }
}

#[async_trait]
impl PluginSyncHintBroker for FlakyFirstSubscribeBroker {
    async fn notify(
        &self,
        _: &str,
        _: &str,
        _: i64,
        _: i64,
        _: ClusterSyncHintKind,
    ) -> Result<(), String> {
        Ok(())
    }

    async fn subscribe(&self) -> Result<Box<dyn SyncHintStream>, String> {
        if self.attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err("transient initial LISTEN failure".into());
        }
        Ok(Box::new(IdleStream))
    }
}

#[tokio::test]
async fn i5_and_i6_initial_subscribe_failure_reconciles_and_coalesced_catchup_loops_to_newer_rev() {
    let tmp = tempfile::tempdir().unwrap();
    let state = MockStateStore::new("proj-test", "cloud");
    let blobs = Arc::new(MockBlobStore::default());
    let shared_kv = Arc::new(InMemKvAndSecrets::default());
    let broker = Arc::new(FlakyFirstSubscribeBroker {
        attempts: AtomicUsize::new(0),
    });
    let np_calls = Arc::new(AtomicUsize::new(0));
    let np_calls_cb = Arc::clone(&np_calls);
    let cb: NetworkPolicyHintCallback = Arc::new(move || {
        let c = Arc::clone(&np_calls_cb);
        Box::pin(async move {
            c.fetch_add(1, Ordering::SeqCst);
        })
    });

    let pod = make_profile_manager(ProfileManagerParams {
        profile_name: "cloud",
        data_dir: &tmp.path().join("pod-i5"),
        replica_id: "pod-i5",
        state: state.clone(),
        blobs,
        broker,
        shared_kv: shared_kv.clone(),
        config: ClusterSyncConfig {
            periodic_reconcile_interval: Duration::from_secs(60),
            reconnect_base_delay: Duration::from_millis(25),
            reconnect_max_delay: Duration::from_millis(50),
            ..Default::default()
        },
        on_network_policy_hint: Some(cb),
    });
    let worker = tokio::spawn(run_replica_sync_loop(Arc::clone(&pod)));
    tokio::time::sleep(Duration::from_millis(10)).await;
    // Advance revision during initial subscribe failure window!
    state.set_row_enabled("native.row", "native.row", ClusterRowSource::Native, false);
    for _ in 0..40 {
        if pod.cluster_readiness().unwrap().applied_revision >= 1
            && np_calls.load(Ordering::SeqCst) >= 1
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    pod.cluster_runtime().unwrap().shutdown();
    let _ = worker.await;
    assert_eq!(pod.cluster_readiness().unwrap().applied_revision, 1);
    assert!(
        np_calls.load(Ordering::SeqCst) >= 1,
        "network policy callback must run unconditionally on connect after initial subscribe error"
    );

    // [I6] Coalesced newer-revision loop: leader runs rev-2 catch-up (with 60ms blob delay),
    // while follower enters needing rev-3 and loops for a follow-up round within deadline!
    let key_path = tmp.path().join("i6.key");
    let _kid = agipkg::keygen(&key_path).unwrap();
    let pub_b64 = std::fs::read_to_string(tmp.path().join("i6.pub")).unwrap();
    let pkg = build_signed_declarative_agipkg(
        tmp.path(),
        "test.i6",
        "1.0.0",
        "<html>1</html>",
        &key_path,
    );

    let state6 = MockStateStore::new("proj-test", "cloud");
    let blobs6 = Arc::new(MockBlobStore::default());
    let broker6 = MockSyncBroker::new();
    let pod_a6 = make_cluster_manager(
        &tmp.path().join("pod-a6"),
        "pod-a6",
        state6.clone(),
        blobs6.clone(),
        broker6.clone(),
        shared_kv.clone(),
    );
    pod_a6
        .add_trusted_publisher_cluster(&pub_b64, None)
        .await
        .unwrap();
    pod_a6
        .enqueue_install_cluster(
            install_req(pkg.display().to_string()),
            ClusterInstallOptions::default(),
        )
        .await
        .unwrap();
    assert!(pod_a6.run_cluster_task_once().await.unwrap());
    let rev_after_install = state6.get_head().await.unwrap().unwrap().desired_revision;

    let pod_b6 = make_cluster_manager(
        &tmp.path().join("pod-b6"),
        "pod-b6",
        state6.clone(),
        blobs6.clone(),
        broker6,
        shared_kv,
    );
    blobs6.set_delay_ms(60);

    let leader_fut = pod_b6.catch_up_for_data_plane(Duration::from_secs(2));
    let state6_bump = state6.clone();
    let pod_b6_follow = pod_b6.clone();
    let follower_fut = async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        // Advance desired_revision while leader is still reconciling rev_after_install!
        state6_bump.set_row_enabled("native.row", "native.row", ClusterRowSource::Native, false);
        pod_b6_follow
            .catch_up_for_data_plane(Duration::from_secs(2))
            .await
    };
    let (r_lead, r_follow) = tokio::join!(leader_fut, follower_fut);
    assert_eq!(r_lead.unwrap(), CatchUpOutcome::Converged);
    assert_eq!(r_follow.unwrap(), CatchUpOutcome::Converged);
    assert_eq!(
        pod_b6.cluster_readiness().unwrap().applied_revision,
        rev_after_install + 1,
        "coalesced follower must loop until its newer target_desired_revision is applied"
    );
}

#[tokio::test]
async fn i7_m2_m3_patch_validation_empty_indexes_sync_and_lease_preemption_abort() {
    let tmp = tempfile::tempdir().unwrap();
    let key_path = tmp.path().join("pub.key");
    let _kid = agipkg::keygen(&key_path).unwrap();
    let pub_b64 = std::fs::read_to_string(tmp.path().join("pub.pub")).unwrap();
    let pkg = build_signed_declarative_agipkg(
        tmp.path(),
        "test.i7",
        "1.0.0",
        "<html>1</html>",
        &key_path,
    );

    let state = MockStateStore::new("proj-test", "cloud");
    let blobs = Arc::new(MockBlobStore::default());
    let broker = MockSyncBroker::new();
    let shared_kv = Arc::new(InMemKvAndSecrets::default());
    let pod_a = make_profile_manager(ProfileManagerParams {
        profile_name: "cloud",
        data_dir: &tmp.path().join("pod-a"),
        replica_id: "pod-a",
        state: state.clone(),
        blobs: blobs.clone(),
        broker: broker.clone(),
        shared_kv: shared_kv.clone(),
        config: ClusterSyncConfig {
            task_lease_renew_interval: Duration::from_millis(50),
            ..Default::default()
        },
        on_network_policy_hint: None,
    });
    let pod_b = make_cluster_manager(
        &tmp.path().join("pod-b"),
        "pod-b",
        state.clone(),
        blobs.clone(),
        broker,
        shared_kv,
    );

    pod_a
        .add_trusted_publisher_cluster(&pub_b64, None)
        .await
        .unwrap();
    pod_a
        .enqueue_install_cluster(
            install_req(pkg.display().to_string()),
            ClusterInstallOptions::default(),
        )
        .await
        .unwrap();
    assert!(pod_a.run_cluster_task_once().await.unwrap());

    // [I7a] patch_plugin_config rejects schema violation BEFORE committing to PG!
    let rev_before = state.get_head().await.unwrap().unwrap().desired_revision;
    let mut bad_changes = serde_json::Map::new();
    bad_changes.insert("greeting".into(), Value::Number(12345.into()));
    assert!(pod_a
        .patch_plugin_config("test.i7", bad_changes, 1, Some(rev_before as u64))
        .await
        .is_err());
    assert_eq!(
        state.get_head().await.unwrap().unwrap().desired_revision,
        rev_before
    );

    // [I7b] replace_indexes_cluster does NOT mutate local market when PG commit fails!
    let idx = MarketIndexConfig {
        id: "custom-idx".into(),
        name: "Custom".into(),
        url: "https://example.invalid/index.json".into(),
        kind: MarketIndexKind::DshV1,
        enabled: true,
        priority: 10,
        public_key: None,
    };
    pod_a
        .replace_indexes_cluster(vec![idx.clone()])
        .await
        .unwrap();
    pod_b.reconcile_from_cluster_once().await.unwrap();
    assert!(pod_b.list_indexes().iter().any(|i| i.id == "custom-idx"));

    state.set_force_commit_error(Some("injected pg failure".into()));
    assert!(pod_a.replace_indexes_cluster(vec![]).await.is_err());
    assert!(
        pod_a.list_indexes().iter().any(|i| i.id == "custom-idx"),
        "local market must remain untouched when PG commit fails"
    );
    state.set_force_commit_error(None);

    // [M2] & [M-R1-3] Empty market_indexes (`[]`) synchronizes across replicas once desired_revision > 0!
    pod_a.replace_indexes_cluster(vec![]).await.unwrap();
    pod_b.reconcile_from_cluster_once().await.unwrap();
    assert!(
        !pod_b.list_indexes().iter().any(|i| i.id == "custom-idx"),
        "replacing with empty indexes must remove custom-idx on Pod B when desired_revision > 0"
    );
    let listed = pod_b.list_indexes_cluster().await.unwrap();
    assert!(
        !listed.iter().any(|i| i.id == "custom-idx"),
        "list_indexes_cluster must not fall back to stale local custom indexes when desired_revision > 0"
    );

    // [M-R1-4] Transient `renew_task_lease` Err retries on next tick instead of falsely aborting!
    let pkg_transient = build_signed_declarative_agipkg(
        tmp.path(),
        "test.transient",
        "1.0.0",
        "<html>transient</html>",
        &key_path,
    );
    let t_tr = pod_a
        .enqueue_install_cluster(
            install_req(pkg_transient.display().to_string()),
            ClusterInstallOptions::default(),
        )
        .await
        .unwrap();
    blobs.set_put_delay_ms(140);
    state.set_force_renew_error_once(true);
    assert!(pod_a.run_cluster_task_once().await.unwrap());
    let tr_after = state.get_task(&t_tr.id).await.unwrap().unwrap();
    assert_eq!(
        tr_after.status,
        ClusterTaskStatus::Succeeded,
        "transient lease renewal error must not abort a healthy cluster task"
    );
    assert!(pod_a.manifest_for("test.transient").is_some());

    // [M3] Lease preemption (`renew_task_lease` -> Ok(false)) aborts execution promptly without committing!
    let pkg_slow = build_signed_declarative_agipkg(
        tmp.path(),
        "test.slow",
        "1.0.0",
        "<html>slow</html>",
        &key_path,
    );
    let t_slow = pod_a
        .enqueue_install_cluster(
            install_req(pkg_slow.display().to_string()),
            ClusterInstallOptions::default(),
        )
        .await
        .unwrap();
    blobs.set_put_delay_ms(400);
    state.set_force_renew_false(true);
    let started = std::time::Instant::now();
    assert!(pod_a.run_cluster_task_once().await.unwrap());
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(320),
        "task must abort promptly on lease preemption, took {elapsed:?}"
    );
    // Task was NOT marked Succeeded or Failed by the preempted worker, and plugin was NOT committed!
    let task_after = state.get_task(&t_slow.id).await.unwrap().unwrap();
    assert_eq!(task_after.status, ClusterTaskStatus::Running);
    assert!(pod_a.manifest_for("test.slow").is_none());

    // [M-R1-1] Bootstrapping replica (`!boot_synced`) MUST report TimedOut (503 PLUGIN_SYNCING),
    // never false Converged (-> 404)!
    let boot_state = MockStateStore::new("proj-test", "cloud");
    let boot_pod = make_cluster_manager(
        &tmp.path().join("pod-boot-catchup"),
        "pod-boot-catchup",
        boot_state,
        Arc::new(MockBlobStore::default()),
        MockSyncBroker::new(),
        Arc::new(InMemKvAndSecrets::default()),
    );
    *boot_pod
        .cluster_runtime()
        .unwrap()
        .boot_default_plugins
        .write()
        .unwrap() = vec!["test.boot".into()];
    let boot_outcome = boot_pod
        .catch_up_for_data_plane(Duration::from_millis(120))
        .await
        .unwrap();
    assert_eq!(
        boot_outcome,
        CatchUpOutcome::TimedOut,
        "bootstrapping replica must return TimedOut (503 PLUGIN_SYNCING), not false Converged"
    );
}
