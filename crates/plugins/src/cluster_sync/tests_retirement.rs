//! Two real profile projections share the control plane, artifact and storage
//! ports. Each accepts its own authenticated copy of the same market policy.
use std::{path::Path, sync::Arc, time::Duration};

use agistack_runtime::{PluginManifestV2, PluginRuntimeKind, ScopedSecretPort, ScopedStoragePort};
use serde_json::json;

use super::test_support::MockStateStore;
use super::test_support_mocks::*;
use crate::{agipkg, PluginTaskStatus};

const RUNNING: &str = "test.live";
const NEW: &str = "test.uninstalled";
const OTHER: &str = "test.unaffected";

#[tokio::test]
async fn signed_withdrawal_blocks_new_installs_and_revocation_stops_both_replicas() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let key = root.join("publisher.key");
    agipkg::keygen(&key).unwrap();
    let publisher = std::fs::read_to_string(key.with_extension("pub")).unwrap();
    let state = MockStateStore::new("proj-test", "cloud");
    let blobs = Arc::new(MockBlobStore::default());
    let broker = MockSyncBroker::new();
    let shared = Arc::new(InMemKvAndSecrets::default());
    let replica = |name: &str| {
        make_cluster_manager(
            &root.join(name),
            name,
            state.clone(),
            blobs.clone(),
            broker.clone(),
            shared.clone(),
        )
    };
    let writer = replica("writer");
    let peer = replica("peer");
    let pods = [&writer, &peer];
    let publish = |day: u8, releases: serde_json::Value| {
        let payload = json!({
            "schema_version":3, "version":3, "packages":[],
            "generated_at":format!("2026-01-{day:02}T00:00:00Z"),
            "release_policy":{"schema_version":1,"releases":releases}
        });
        let raw = serde_json::to_vec(&payload).unwrap();
        let (_, sig) = agipkg::sign_detached(&raw, &key).unwrap();
        for pod in pods {
            pod.market().refresh_test_policy(&publisher, &raw, &sig);
        }
    };
    publish(1, json!([]));
    writer
        .add_trusted_publisher_cluster(&publisher, None)
        .await
        .unwrap();
    let package = |id: &str| {
        let mut m = PluginManifestV2::new(id, id, "1.0.0", PluginRuntimeKind::Declarative);
        m.schema_version = "2.1".into();
        m.runtime.parallel = true;
        m.permissions.required = vec!["storage:kv:self".into()];
        m.assets.ui_dir = Some("ui".into());
        sign_test_manifest(root, &m, "page", &key)
    };
    let running = package(RUNNING);
    let new = package(NEW);
    let other = package(OTHER);
    for path in [&running, &other] {
        let task = writer
            .enqueue_install_cluster(install_req(path.display().to_string()), Default::default())
            .await
            .unwrap();
        assert!(writer.run_cluster_task_once().await.unwrap());
        let done = writer.get_task_cluster(&task.id).await.unwrap().unwrap();
        assert_eq!(done.status, PluginTaskStatus::Done, "{done:?}");
    }
    for pod in pods {
        pod.reconcile_from_cluster_once().await.unwrap();
        assert!(pod.kernel().active_manifest(RUNNING).is_some());
        assert!(!pod.kernel().permissions().plugin_grants(RUNNING).is_empty());
    }
    let live = pods.map(|pod| pod.kernel().events().enter_execution(RUNNING).unwrap());
    let others = pods.map(|pod| pod.kernel().execution_activation(OTHER).unwrap());
    shared
        .set_value("default", RUNNING, "data", json!(7))
        .await
        .unwrap();
    shared
        .set_secret("default", RUNNING, "token", "credential")
        .await
        .unwrap();
    let policy = |id: &str, path: &Path, state: &str| {
        json!({
            "plugin_id":id, "version":"1.0.0", "state":state, "reason":"sunset",
            "archive_sha256":agipkg::sha256(&std::fs::read(path).unwrap())
        })
    };
    let withdrawn = policy(NEW, &new, "withdrawn");
    publish(
        2,
        json!([&withdrawn, policy(RUNNING, &running, "withdrawn")]),
    );
    // Even a previously downloaded signed archive must be refused by the
    // worker. Existing installations may still reconcile while withdrawn.
    for (pod, ticket) in pods.into_iter().zip(&live) {
        let task = pod
            .enqueue_install_cluster(install_req(new.display().to_string()), Default::default())
            .await
            .unwrap();
        assert!(pod.run_cluster_task_once().await.unwrap());
        let failed = pod.get_task_cluster(&task.id).await.unwrap().unwrap();
        assert_eq!(failed.status, PluginTaskStatus::Failed, "{failed:?}");
        assert!(failed.error.unwrap().contains("Withdrawn"));
        pod.reconcile_from_cluster_once().await.unwrap();
        assert!(pod.kernel().active_manifest(NEW).is_none());
        assert!(pod.kernel().active_manifest(RUNNING).is_some());
        assert!(ticket.authorized());
    }

    publish(3, json!([withdrawn, policy(RUNNING, &running, "revoked")]));
    tokio::time::timeout(Duration::from_secs(5), async {
        while live.iter().any(|t| t.authorized())
            || pods
                .iter()
                .any(|p| p.kernel().active_manifest(RUNNING).is_some())
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    for (pod, other) in pods.into_iter().zip(others) {
        assert!(pod.kernel().permissions().plugin_grants(RUNNING).is_empty());
        // The desired state still names the blocked release. Neither cached
        // bytes nor a new download may silently resurrect that activation.
        let err = pod.reconcile_from_cluster_once().await.unwrap_err();
        assert!(err.contains("Revoked"), "{err}");
        assert!(pod.kernel().active_manifest(RUNNING).is_none());
        assert_eq!(pod.kernel().execution_activation(OTHER), Some(other));
        assert_eq!(pod.adapter_usage().await.unwrap()["complete"], false);
    }

    // Uninstall remains possible even though mounting this package is now
    // prohibited. An unsuccessful transaction must leave cleanup retryable.
    state.set_force_commit_error(Some("test storage unavailable".into()));
    let failed = writer
        .enqueue_uninstall_cluster(RUNNING, None)
        .await
        .unwrap();
    assert!(writer.run_cluster_task_once().await.unwrap());
    let task = writer.get_task_cluster(&failed.id).await.unwrap().unwrap();
    assert_eq!(task.status, PluginTaskStatus::Failed, "{task:?}");
    assert!(shared
        .get_secret("default", RUNNING, "token")
        .await
        .unwrap()
        .is_some());
    state.set_force_commit_error(None);
    let retry = peer.enqueue_uninstall_cluster(RUNNING, None).await.unwrap();
    assert!(peer.run_cluster_task_once().await.unwrap());
    let task = peer.get_task_cluster(&retry.id).await.unwrap().unwrap();
    assert_eq!(task.status, PluginTaskStatus::Done, "{task:?}");
    for pod in pods {
        pod.reconcile_from_cluster_once().await.unwrap();
        assert!(pod.parallel_entry(RUNNING).is_none());
        let report = pod.adapter_usage().await.unwrap();
        assert_eq!(report["complete"], true, "{report}");
        assert!(report["slots"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["plugin_id"] != RUNNING));
    }
    assert_eq!(
        shared
            .get_secret("default", RUNNING, "token")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        shared.get_value("default", RUNNING, "data").await.unwrap(),
        Some(json!(7))
    );
}
