//! Exercise two independently mounted replicas against the same in-memory
//! desired state and object store. Authentication and Wasm execution are real.
use std::sync::Arc;
use std::time::Duration;

use agistack_ptc_wasm::WasmtimePtcRuntime;
use agistack_runtime::{
    HostKernel, PluginFactory, PluginManifestV2, RuntimeResult, ScopedHostApi, ZeroPrivilegePlugin,
};
use serde_json::json;

use super::test_support::MockStateStore;
use super::test_support_mocks::*;
use crate::lifecycle::install::intent::tests::{package, paired_manifest};
use crate::{agipkg, ClusterUpdateOptions, PluginManager, PluginTaskStatus, PluginUpdateRequest};

const SERVICE: &str = "event:request:host.service.notes";
const CONSUMER: &str = "test.consumer";

#[derive(Clone)]
struct Notes(PluginManifestV2);

impl PluginFactory for Notes {
    fn manifest(&self) -> PluginManifestV2 {
        self.0.clone()
    }
    fn build(&self) -> Arc<dyn ZeroPrivilegePlugin> {
        Arc::new(self.clone())
    }
}

#[async_trait::async_trait]
impl ZeroPrivilegePlugin for Notes {
    fn manifest(&self) -> PluginManifestV2 {
        self.0.clone()
    }
    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        host.model_bind("test", "legacy", true, None, Arc::new(123_u64))
    }
}

async fn run(writer: &PluginManager, task_id: &str) {
    assert!(writer.run_cluster_task_once().await.unwrap());
    let done = writer.get_task_cluster(task_id).await.unwrap().unwrap();
    assert_eq!(done.status, PluginTaskStatus::Done, "{done:?}");
    writer.reconcile_from_cluster_once().await.unwrap();
}

#[tokio::test]
async fn signed_cluster_cutover_keeps_the_consumer_and_drains_the_old_service() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let key = root.join("publisher.key");
    agipkg::keygen(&key).unwrap();
    let mut old = paired_manifest(SERVICE);
    old.permissions.required.push("llm:bind".into());
    let id = old.id.as_str();
    let state = MockStateStore::new("proj-test", "cloud");
    let blobs = Arc::new(MockBlobStore::default());
    let broker = MockSyncBroker::new();
    let shared = Arc::new(InMemKvAndSecrets::default());
    let replica = |name: &str| {
        let kernel = HostKernel::new("cloud");
        kernel.attach_storage_port(shared.clone());
        kernel.attach_secret_port(shared.clone());
        let adapter = Notes(old.clone());
        kernel
            .register_guest_adapter(old.clone(), move || Arc::new(adapter))
            .unwrap();
        let pm = PluginManager::new(
            "cloud",
            &root.join(name),
            kernel,
            Arc::new(WasmtimePtcRuntime::new()),
        );
        attach_backend(&pm, name, state.clone(), blobs.clone(), broker.clone());
        pm
    };
    let writer = replica("writer");
    let peer = replica("peer");
    let publisher = std::fs::read_to_string(key.with_extension("pub")).unwrap();
    writer
        .add_trusted_publisher_cluster(&publisher, None)
        .await
        .unwrap();

    let initial = writer
        .enqueue_install_cluster(package(root, &old, &key), Default::default())
        .await
        .unwrap();
    run(&writer, &initial.id).await;
    writer
        .cluster_update_plugin_permissions(id, old.permissions.required.clone(), None)
        .await
        .unwrap();
    let consumer: PluginManifestV2 = serde_json::from_value(json!({
        "schema_version":"2.1", "id":CONSUMER, "name":"Consumer", "version":"1.0.0",
        "runtime":{"kind":"declarative","parallel":true}, "assets":{"ui_dir":"ui"},
        "dependencies":[{"target":id,"optional":false}]
    }))
    .unwrap();
    let path = sign_test_manifest(root, &consumer, "consumer", &key);
    let dep = writer
        .enqueue_install_cluster(install_req(path.display().to_string()), Default::default())
        .await
        .unwrap();
    run(&writer, &dep.id).await;
    peer.reconcile_from_cluster_once().await.unwrap();
    let activation = |pm: &PluginManager| pm.kernel().execution_activation(CONSUMER).unwrap();
    let peers = [activation(&writer), activation(&peer)];
    let resolve = || peer.kernel().execution_model_handle::<u64>();
    let stream = resolve().unwrap();

    let mut next = paired_manifest("event:request:host.task");
    next.version = "1.1.0".into();
    next.schema_version = "3.0".into();
    next.delivery = Some(
        serde_json::from_value(json!({
            "abi_major":3,"data_read_min":1,"data_read_max":1,"data_write":1
        }))
        .unwrap(),
    );
    let spec = package(root, &next, &key).spec;
    let review = writer
        .inspect_spec(&spec)
        .await
        .unwrap()
        .update_review
        .unwrap();
    let request = PluginUpdateRequest {
        local_spec: Some(spec.clone()),
        expected_sha256: Some(review.expected_sha256.clone()),
        ..Default::default()
    };
    let task = writer
        .enqueue_update_cluster(
            id,
            request,
            ClusterUpdateOptions {
                review: Some(review),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    run(&writer, &task.id).await;
    assert_eq!(writer.kernel().active_manifest(id).unwrap(), next);
    assert_eq!(activation(&writer), peers[0]);

    // A failed download must not turn the removal of service grants into an
    // early deactivation, even when those grants were explicitly persisted.
    let snapshot = writer.cluster_load_snapshot().await.unwrap();
    let pkg = snapshot
        .packages
        .iter()
        .find(|p| p.plugin_id == id)
        .unwrap();
    let row = snapshot.rows.iter().find(|p| p.row_id == id).unwrap();
    assert_eq!(
        row.granted_permissions_json,
        Some(json!(next.permissions.required))
    );
    let sha = &pkg.current_archive_sha256;
    let generation = writer
        .cluster_backend()
        .unwrap()
        .state
        .get_artifact(sha)
        .await
        .unwrap()
        .unwrap()
        .storage_generation;
    blobs.tamper(sha, generation, vec![0]);
    assert!(peer.reconcile_from_cluster_once().await.is_err());
    assert!(resolve().is_some());
    assert_eq!(activation(&peer), peers[1]);
    blobs.tamper(sha, generation, std::fs::read(spec).unwrap());

    let mut sync = Box::pin(peer.reconcile_from_cluster_once());
    tokio::select! {
        done = &mut sync => panic!("cutover passed a live stream: {done:?}"),
        _ = tokio::time::timeout(Duration::from_secs(10), async {
            while resolve().is_some() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }) => assert!(resolve().is_none(), "model admission was not closed"),
    }
    assert_eq!(activation(&peer), peers[1]);
    assert_eq!(peer.kernel().active_manifest(id).unwrap(), old);
    drop(stream);
    sync.await.unwrap();
    assert_eq!(peer.kernel().active_manifest(id).unwrap(), next);
    assert_eq!(activation(&peer), peers[1]);

    let revision = writer.parallel_release(id).await.unwrap().revision;
    let review = writer.rollback_review(id, revision).unwrap();
    let task = writer
        .enqueue_rollback_cluster(id, revision, Some(review), None)
        .await
        .unwrap();
    run(&writer, &task.id).await;
    peer.reconcile_from_cluster_once().await.unwrap();
    assert!(resolve().is_some());
    assert_eq!([activation(&writer), activation(&peer)], peers);
}
