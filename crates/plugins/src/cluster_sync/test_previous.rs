//! A cold replica must verify and open a retained parallel release without inheriting
//! trust from the current release. Warm replicas use the same desired slot identities.

use std::sync::Arc;

use agistack_runtime::{PluginManifestV2, PluginRuntimeKind};

use crate::agipkg;
use crate::cluster_backend::PluginClusterStateStore;
use crate::cluster_sync::test_support::MockStateStore;
use crate::cluster_sync::test_support_mocks::{
    install_req, make_cluster_manager, sign_test_manifest, InMemKvAndSecrets, MockBlobStore,
    MockSyncBroker,
};
use crate::manager::PluginManager;

const ID: &str = "test.retained";

struct Fixture {
    tmp: tempfile::TempDir,
    state: Arc<MockStateStore>,
    blobs: Arc<MockBlobStore>,
}

impl Fixture {
    fn replica(&self, id: &str) -> Arc<PluginManager> {
        make_cluster_manager(
            &self.tmp.path().join(id),
            id,
            self.state.clone(),
            self.blobs.clone(),
            MockSyncBroker::new(),
            Arc::new(InMemKvAndSecrets::default()),
        )
    }

    async fn publish_pair(same_publisher: bool, parallel: [bool; 2]) -> Self {
        let fixture = Self {
            tmp: tempfile::tempdir().unwrap(),
            state: MockStateStore::new("proj-test", "cloud"),
            blobs: Arc::new(MockBlobStore::default()),
        };
        let writer = fixture.replica("writer");
        let dir = fixture.tmp.path();
        for (version, parallel, signer) in [
            ("1.0.0", parallel[0], "first"),
            (
                "2.0.0",
                parallel[1],
                if same_publisher { "first" } else { "second" },
            ),
        ] {
            let key = dir.join(format!("{signer}.key"));
            if !key.exists() {
                agipkg::keygen(&key).unwrap();
                let public = std::fs::read_to_string(key.with_extension("pub")).unwrap();
                writer
                    .add_trusted_publisher_cluster(&public, None)
                    .await
                    .unwrap();
            }
            let mut manifest =
                PluginManifestV2::new(ID, ID, version, PluginRuntimeKind::Declarative);
            manifest.schema_version = "2.1".into();
            manifest.runtime.parallel = parallel;
            manifest.assets.ui_dir = Some("ui".into());
            let archive = sign_test_manifest(dir, &manifest, version, &key);
            let spec = archive.display().to_string();
            if signer == "second" {
                // Crossing a trust boundary needs a signed preview, even
                // when both keys are trusted by the same cluster.
                writer.reconcile_from_cluster_once().await.unwrap();
                let review = writer
                    .inspect_spec(&spec)
                    .await
                    .unwrap()
                    .update_review
                    .unwrap();
                assert_ne!(review.previous_signer_key_id, review.signer_key_id);
                writer
                    .enqueue_update_cluster(
                        ID,
                        crate::fiber_bridge::PluginUpdateRequest {
                            local_spec: Some(spec),
                            expected_sha256: Some(review.expected_sha256.clone()),
                            ..Default::default()
                        },
                        crate::ClusterUpdateOptions {
                            review: Some(review),
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
            } else {
                writer
                    .enqueue_install_cluster(install_req(spec), Default::default())
                    .await
                    .unwrap();
            }
            assert!(writer.run_cluster_task_once().await.unwrap());
            assert_eq!(writer.manifest_for(ID).unwrap().version, version);
        }
        fixture
    }
}

#[tokio::test]
async fn cold_parallel_replica_materializes_previous_and_repairs_warm_projection() {
    let fixture = Fixture::publish_pair(true, [true, true]).await;
    let replica = fixture.replica("cold");
    replica.reconcile_from_cluster_once().await.unwrap();
    let snap = fixture.state.get_desired_snapshot().await.unwrap().unwrap();
    let pkg = &snap.packages[0];
    let previous = pkg.previous_dir_sha256.as_ref().unwrap();
    assert_eq!(
        replica
            .parallel_package(ID, previous)
            .unwrap()
            .manifest
            .version,
        "1.0.0"
    );
    assert_eq!(replica.manifest_for(ID).unwrap().version, "2.0.0");

    // Dropping just the in-memory pointer must not lose or redownload the verified slot.
    replica
        .ledger
        .write()
        .unwrap()
        .parallel
        .get_mut(ID)
        .unwrap()
        .previous = None;
    let archive = pkg.previous_archive_sha256.as_ref().unwrap();
    let generation = fixture
        .state
        .get_artifact(archive)
        .await
        .unwrap()
        .unwrap()
        .storage_generation;
    fixture.blobs.tamper(archive, generation, vec![0]);
    replica.reconcile_from_cluster_once().await.unwrap();
    assert!(replica.parallel_package(ID, previous).is_some());
    let other = fixture.replica("missing-bytes");
    assert!(other.reconcile_from_cluster_once().await.is_err());
    assert!(other.parallel_package(ID, previous).is_none());
}

#[tokio::test]
async fn previous_slot_never_inherits_trust_for_serial_or_different_signer() {
    for (same_signer, parallel) in [(false, true), (true, false)] {
        let fixture = Fixture::publish_pair(same_signer, [parallel, true]).await;
        let replica = fixture.replica("cold");
        replica.reconcile_from_cluster_once().await.unwrap();
        assert_eq!(replica.manifest_for(ID).unwrap().version, "2.0.0");
        assert!(replica.ledger.read().unwrap().parallel[ID]
            .previous
            .is_none());
    }
}

#[tokio::test]
async fn tampered_previous_directory_invalidates_a_warm_artifact_cache() {
    let fixture = Fixture::publish_pair(true, [true, true]).await;
    let replica = fixture.replica("warm");
    replica.reconcile_from_cluster_once().await.unwrap();
    let snap = fixture.state.get_desired_snapshot().await.unwrap().unwrap();
    let previous = snap.packages[0].previous_dir_sha256.as_ref().unwrap();
    let package = replica.parallel_package(ID, previous).unwrap();
    std::fs::write(package.dir.join("ui/index.html"), "tampered").unwrap();
    assert!(replica.reconcile_from_cluster_once().await.is_err());
    assert!(replica.parallel_package(ID, previous).is_none());
}

#[tokio::test]
async fn reused_serial_package_refreshes_installation_and_revision_for_ui_pins() {
    let fixture = Fixture::publish_pair(true, [false, false]).await;
    let replica = fixture.replica("warm");
    replica.reconcile_from_cluster_once().await.unwrap();
    let snap = fixture.state.get_desired_snapshot().await.unwrap().unwrap();
    let mut desired = snap.packages[0].clone();
    // A missed change followed by rollback can leave identical local bytes
    // for a different installation. Its old pin must not survive.
    desired.updated_at_ms += 1;
    desired.source = "restored".to_string();
    desired.previous_version = Some("3.0.0".into());
    let rt = replica.cluster_runtime().unwrap();
    let staged = replica
        .ensure_verified_desired_package(&desired, &rt)
        .await
        .unwrap();
    assert!(staged.pending_swap.is_none());
    assert_eq!(staged.ledger_rec.installed_at_ms, desired.updated_at_ms);
    assert_eq!(staged.ledger_rec.updated_at_ms, desired.updated_at_ms);
    assert_eq!(staged.ledger_rec.source, desired.source);
    assert_eq!(staged.state.source, desired.source);
    assert_eq!(staged.ledger_rec.previous_version, desired.previous_version);
}
