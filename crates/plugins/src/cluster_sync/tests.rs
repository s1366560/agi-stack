//! Core dual-`PluginManager` cluster lifecycle, rollback, CAS, logical secret scope,
//! and Engineering Call #1 uninstall tests.

use std::sync::Arc;

use agistack_runtime::{
    PluginDependencySpec, PluginManifestV2, PluginRuntimeKind, ScopedSecretPort, ScopedStoragePort,
};
use serde_json::json;

use super::test_support::*;
use super::test_support_mocks::*;
use crate::agipkg;
use crate::cluster_backend::*;
use crate::fiber_bridge::PluginUpdateRequest;

#[path = "tests_notifications.rs"]
mod notifications;

#[tokio::test]
async fn cluster_grants_survive_repeated_sync_and_reload_dependents_on_real_change() {
    let tmp = tempfile::tempdir().unwrap();
    let key = tmp.path().join("pub.key");
    agipkg::keygen(&key).unwrap();
    let state = MockStateStore::new("proj-test", "cloud");
    let blobs = Arc::new(MockBlobStore::default());
    let broker = MockSyncBroker::new();
    let kv = Arc::new(InMemKvAndSecrets::default());
    let replica = |id: &str| {
        make_cluster_manager(
            &tmp.path().join(id),
            id,
            state.clone(),
            blobs.clone(),
            broker.clone(),
            kv.clone(),
        )
    };
    let writer = replica("writer");
    let publisher = std::fs::read_to_string(tmp.path().join("pub.pub")).unwrap();
    writer
        .add_trusted_publisher_cluster(&publisher, None)
        .await
        .unwrap();

    // The consumer sorts before its provider in the desired snapshot.
    let mut provider = PluginManifestV2::new(
        "test.provider",
        "Provider",
        "1.0.0",
        PluginRuntimeKind::Declarative,
    );
    provider.permissions.required =
        vec!["storage:kv:self".into(), "event:publish:test.ready".into()];
    provider.permissions.optional = vec!["event:publish:test.extra".into()];
    let mut consumer = PluginManifestV2::new(
        "test.consumer",
        "Consumer",
        "1.0.0",
        PluginRuntimeKind::Declarative,
    );
    consumer.dependencies.push(PluginDependencySpec {
        target: provider.id.clone(),
        version_range: None,
        optional: false,
    });
    for manifest in [&provider, &consumer] {
        let pkg = sign_test_manifest(tmp.path(), manifest, "v1", &key);
        writer
            .enqueue_install_cluster(
                install_req(pkg.display().to_string()),
                crate::ClusterInstallOptions::default(),
            )
            .await
            .unwrap();
        assert!(writer.run_cluster_task_once().await.unwrap());
    }

    let peer = replica("peer");
    let cold = peer.reconcile_from_cluster_once().await.unwrap();
    let registry = peer.runtime().plugin_registry();
    let generations =
        || [&provider.id, &consumer.id].map(|id| registry.active_generation(id).unwrap());
    let initial = generations();
    let repeated = peer.reconcile_from_cluster_once().await.unwrap();
    assert_eq!(repeated.applied_revision, cold.applied_revision);
    assert_eq!(repeated.phase, ClusterSyncPhase::Synced);
    assert_eq!(generations(), initial);

    let mut grants = provider.permissions.required.clone();
    grants.push(grants[0].clone());
    writer
        .update_plugin_permissions(&provider.id, grants.clone())
        .await
        .unwrap();
    peer.reconcile_from_cluster_once().await.unwrap();
    assert_eq!(generations(), initial);

    grants.extend(provider.permissions.optional.clone());
    writer
        .update_plugin_permissions(&provider.id, grants)
        .await
        .unwrap();
    peer.reconcile_from_cluster_once().await.unwrap();
    let updated = generations();
    assert_ne!(updated[0], initial[0]);
    assert_ne!(updated[1], initial[1]);
    assert!(peer
        .kernel()
        .permissions()
        .plugin_grants(&provider.id)
        .contains(&provider.permissions.optional[0]));
    peer.reconcile_from_cluster_once().await.unwrap();
    assert_eq!(generations(), updated);

    // A broken artifact must never delay revocation of a previously mounted grant.
    writer
        .update_plugin_permissions(&provider.id, provider.permissions.required.clone())
        .await
        .unwrap();
    state.insert_unreachable_package("test.offline");
    assert!(peer.reconcile_from_cluster_once().await.is_err());
    assert!(!registry.is_active(&provider.id));
    assert!(!registry.is_active(&consumer.id));
    assert!(!peer
        .kernel()
        .permissions()
        .plugin_grants(&provider.id)
        .contains(&provider.permissions.optional[0]));
}

#[tokio::test]
async fn cluster_install_upgrade_rollback_revoked_publisher_and_engineering_call_1_uninstall() {
    let tmp = tempfile::tempdir().unwrap();
    let key_path = tmp.path().join("pub.key");
    let key_id = agipkg::keygen(&key_path).unwrap();
    let pub_b64 = std::fs::read_to_string(tmp.path().join("pub.pub")).unwrap();

    let pkg_v1 = build_signed_declarative_agipkg(tmp.path(), "test.demo", "1.0.0", "v1", &key_path);
    let pkg_v2 = build_signed_declarative_agipkg(tmp.path(), "test.demo", "2.0.0", "v2", &key_path);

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

    // 1. Add trusted publisher on Pod A -> Pod B reconciles.
    pod_a
        .add_trusted_publisher_cluster(&pub_b64, Some("Test Pub".into()))
        .await
        .unwrap();

    // 2. Install v1 via Pod A with Idempotency-Key -> dedup + active-plugin conflict verified!
    let t1 = pod_a
        .enqueue_install_cluster(
            install_req(pkg_v1.display().to_string()),
            crate::ClusterInstallOptions {
                idempotency_key: Some("idem-install-1".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let t1_dup = pod_a
        .enqueue_install_cluster(
            install_req(pkg_v1.display().to_string()),
            crate::ClusterInstallOptions {
                idempotency_key: Some("idem-install-1".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(t1.id, t1_dup.id);
    let conflict = pod_a
        .enqueue_install_cluster(
            install_req(pkg_v1.display().to_string()),
            crate::ClusterInstallOptions::default(),
        )
        .await;
    assert_eq!(conflict.unwrap_err(), ERR_ACTIVE_TASK_CONFLICT);

    assert!(pod_a.run_cluster_task_once().await.unwrap());
    pod_b.reconcile_from_cluster_once().await.unwrap();
    assert_eq!(pod_b.manifest_for("test.demo").unwrap().version, "1.0.0");

    // 3. Upgrade v1 -> v2, verify CAS 409 on stale revision, and test logical secret scope across Pods.
    let (_views, rev_before) = pod_a.list_plugins_versioned().await.unwrap();
    pod_a
        .update_plugin_config_at_revision(
            "test.demo",
            json!({"greeting": "hi-cluster", "api_token": "secret-val-123"}),
            Some(1),
            Some(rev_before),
        )
        .await
        .unwrap();
    // Stale CAS revision MUST return plugin_manager/revision_conflict.
    let cas_err = pod_a
        .toggle_plugin_at_revision("test.demo", false, false, Some(rev_before))
        .await
        .unwrap_err();
    assert_eq!(cas_err, ERR_REVISION_CONFLICT);

    // PG `config_json` MUST NEVER contain plaintext secrets!
    let pg_snap = state.get_desired_snapshot().await.unwrap().unwrap();
    let pg_row = pg_snap
        .rows
        .iter()
        .find(|r| r.row_id == "test.demo")
        .unwrap();
    assert!(!pg_row.config_json.to_string().contains("secret-val-123"));

    // Pod B (different filesystem directory!) hydrates the exact same Vault secret via logical scope.
    pod_b.reconcile_from_cluster_once().await.unwrap();
    let live_b = pod_b
        .kernel()
        .context()
        .settings()
        .get_raw("plugin:test.demo")
        .unwrap();
    assert_eq!(live_b["api_token"], "secret-val-123");
    let cfg_b = pod_b.get_plugin_config("test.demo").await.unwrap();
    assert_eq!(cfg_b["greeting"], "hi-cluster");
    assert_eq!(cfg_b["api_token"], "[REDACTED]");

    // Upgrade to v2.
    pod_a
        .enqueue_update_cluster(
            "test.demo",
            PluginUpdateRequest {
                local_spec: Some(pkg_v2.display().to_string()),
                ..Default::default()
            },
            crate::ClusterUpdateOptions::default(),
        )
        .await
        .unwrap();
    assert!(pod_a.run_cluster_task_once().await.unwrap());
    pod_b.reconcile_from_cluster_once().await.unwrap();
    assert_eq!(pod_b.manifest_for("test.demo").unwrap().version, "2.0.0");
    let rev_after_v2 = state.get_head().await.unwrap().unwrap().desired_revision;

    // 4. Rollback v2 -> v1 must advance monotonic desired_revision + 1 (never decrement!).
    pod_a
        .enqueue_rollback_cluster("test.demo", 2, None, None)
        .await
        .unwrap();
    assert!(pod_a.run_cluster_task_once().await.unwrap());
    let rev_after_rb = state.get_head().await.unwrap().unwrap().desired_revision;
    assert_eq!(rev_after_rb, rev_after_v2 + 1);
    pod_b.reconcile_from_cluster_once().await.unwrap();
    assert_eq!(pod_b.manifest_for("test.demo").unwrap().version, "1.0.0");

    // 5. Revoking publisher blocks rolling back to v2 (signed by revoked publisher) AND
    //    immediately deactivates plugins signed by that publisher!
    pod_a
        .remove_trusted_publisher_cluster(&key_id)
        .await
        .unwrap();
    assert!(!pod_a.runtime().plugin_registry().is_active("test.demo"));
    let rb_revoked = pod_a
        .enqueue_rollback_cluster("test.demo", 3, None, None)
        .await
        .unwrap();
    assert!(pod_a.run_cluster_task_once().await.unwrap());
    let rb_task = pod_a
        .get_task_cluster(&rb_revoked.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rb_task.status, crate::PluginTaskStatus::Failed);
    assert!(rb_task
        .error
        .as_deref()
        .unwrap_or("")
        .contains("no longer trusted"));

    // Re-trust publisher so we can verify Engineering Call #1 uninstall cleanup.
    pod_a
        .add_trusted_publisher_cluster(&pub_b64, Some("Restored".into()))
        .await
        .unwrap();

    // Seed shared plugin KV & secret data.
    shared_kv
        .set_value("default", "test.demo", "shared_key", json!("keep-me"))
        .await
        .unwrap();
    shared_kv
        .set_secret("default", "test.demo", "shared_sec", "keep-secret")
        .await
        .unwrap();

    // Engineering Call #1: when another profile still references `test.demo`, uninstall MUST NOT
    // purge shared plugin KV/secrets!
    state.set_other_profile_refs("test.demo", 1);
    pod_a
        .enqueue_uninstall_cluster("test.demo", None)
        .await
        .unwrap();
    assert!(pod_a.run_cluster_task_once().await.unwrap());
    assert_eq!(
        shared_kv
            .get_value("default", "test.demo", "shared_key")
            .await
            .unwrap(),
        Some(json!("keep-me")),
        "shared KV must be preserved while another profile references the plugin"
    );
    assert_eq!(
        shared_kv
            .get_secret("default", "test.demo", "shared_sec")
            .await
            .unwrap(),
        Some("keep-secret".into())
    );

    // Re-install and uninstall again with ZERO other profile references -> shared KV & secrets purged!
    pod_a
        .enqueue_install_cluster(
            install_req(pkg_v1.display().to_string()),
            crate::ClusterInstallOptions::default(),
        )
        .await
        .unwrap();
    assert!(pod_a.run_cluster_task_once().await.unwrap());
    state.set_other_profile_refs("test.demo", 0);
    pod_a
        .enqueue_uninstall_cluster("test.demo", None)
        .await
        .unwrap();
    assert!(pod_a.run_cluster_task_once().await.unwrap());
    assert_eq!(
        shared_kv
            .get_value("default", "test.demo", "shared_key")
            .await
            .unwrap(),
        None,
        "shared KV must be purged when zero other profiles reference the plugin"
    );
    assert_eq!(
        shared_kv
            .get_secret("default", "test.demo", "shared_sec")
            .await
            .unwrap(),
        None
    );
}
