//! Exercise two independently mounted replicas against the same in-memory
//! desired state and object store. Authentication and Wasm execution are real.
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agistack_ptc_wasm::WasmtimePtcRuntime;
use agistack_runtime::{
    HostKernel, PluginFactory, PluginManifestV2, RuntimeResult, ScopedHostApi, ZeroPrivilegePlugin,
};
use futures::future::LocalBoxFuture;
use serde_json::json;

use super::test_support::MockStateStore;
use super::test_support_mocks::*;
use crate::cluster_backend::ClusterReplicaReadiness;
use crate::lifecycle::install::intent::tests::{package, paired_manifest};
use crate::{agipkg, ClusterUpdateOptions, PluginManager, PluginTaskStatus, PluginUpdateRequest};

const SERVICE: &str = "event:request:host.service.notes";
const CONSUMER: &str = "test.consumer";
const INDEPENDENT: &str = "test.independent";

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

// Keep large worker and reconcile futures out of every awaiting test frame.
type SyncAttempt<'a> = LocalBoxFuture<'a, Result<ClusterReplicaReadiness, String>>;

fn reconcile(pm: &PluginManager) -> SyncAttempt<'_> {
    Box::pin(pm.reconcile_from_cluster_once())
}

fn run<'a>(writer: &'a PluginManager, task_id: &'a str) -> LocalBoxFuture<'a, ()> {
    Box::pin(async move {
        assert!(writer.run_cluster_task_once().await.unwrap());
        let done = writer.get_task_cluster(task_id).await.unwrap().unwrap();
        assert_eq!(done.status, PluginTaskStatus::Done, "{done:?}");
        reconcile(writer).await.unwrap();
    })
}

struct Replicas {
    writer: Arc<PluginManager>,
    peer: Arc<PluginManager>,
    state: Arc<MockStateStore>,
    blobs: Arc<MockBlobStore>,
    old: PluginManifestV2,
    key: PathBuf,
    dir: tempfile::TempDir,
}

fn activation(pm: &PluginManager) -> [u64; 2] {
    [CONSUMER, INDEPENDENT].map(|row| pm.kernel().execution_activation(row).unwrap())
}

impl Replicas {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let key = root.join("publisher.key");
        agipkg::keygen(&key).unwrap();
        let mut old = paired_manifest(SERVICE);
        old.permissions.required.push("llm:bind".into());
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

        Self {
            writer,
            peer,
            old,
            key,
            dir,
            state,
            blobs,
        }
    }

    async fn install(&self) -> PluginManifestV2 {
        let Self {
            writer,
            peer,
            key,
            old,
            dir,
            ..
        } = self;
        let id = old.id.as_str();
        let root = dir.path();
        let publisher = std::fs::read_to_string(key.with_extension("pub")).unwrap();
        writer
            .add_trusted_publisher_cluster(&publisher, None)
            .await
            .unwrap();

        let initial = writer
            .enqueue_install_cluster(package(root, old, key), Default::default())
            .await
            .unwrap();
        run(writer, &initial.id).await;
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
        let path = sign_test_manifest(root, &consumer, "consumer", key);
        let dep = writer
            .enqueue_install_cluster(install_req(path.display().to_string()), Default::default())
            .await
            .unwrap();
        run(writer, &dep.id).await;
        reconcile(peer).await.unwrap();

        consumer
    }

    async fn publish(
        &self,
        mut independent: PluginManifestV2,
    ) -> (PluginManifestV2, [[u64; 2]; 2]) {
        let Self {
            writer,
            peer,
            key,
            old,
            dir,
            blobs,
            ..
        } = self;
        let id = old.id.as_str();
        let root = dir.path();
        let resolve = || peer.kernel().execution_model_handle::<u64>();
        let mut next = paired_manifest("event:request:host.task");
        next.version = "1.1.0".into();
        next.schema_version = "3.0".into();
        next.delivery = Some(
            serde_json::from_value(json!({
                "abi_major":3,"data_read_min":1,"data_read_max":1,"data_write":1
            }))
            .unwrap(),
        );
        let spec = package(root, &next, key).spec;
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
        // A concurrent publication changes the reviewed profile. Stale consent
        // must not pause either replica, revoke the old grants or move its slot.
        let previous = peer.parallel_entry(id).unwrap();
        independent.id = INDEPENDENT.into();
        independent.dependencies.clear();
        let path = sign_test_manifest(root, &independent, "independent", key);
        let other = writer
            .enqueue_install_cluster(install_req(path.display().to_string()), Default::default())
            .await
            .unwrap();
        run(writer, &other.id).await;
        reconcile(peer).await.unwrap();
        let peers = [activation(writer), activation(peer)];
        let stale = writer
            .enqueue_update_cluster(
                id,
                request.clone(),
                ClusterUpdateOptions {
                    review: Some(review),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(stale.contains("review again"), "{stale}");
        for pm in [writer, peer] {
            assert_eq!(pm.parallel_entry(id).as_ref(), Some(&previous));
            assert!(pm.kernel().execution_model_handle::<u64>().is_some());
        }
        let review = writer
            .inspect_spec(&spec)
            .await
            .unwrap()
            .update_review
            .unwrap();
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
        run(writer, &task.id).await;
        assert_eq!(writer.kernel().active_manifest(id).unwrap(), next);
        assert_eq!(activation(writer), peers[0]);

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
        let previous_revision = peer.cluster_readiness().unwrap().applied_revision;
        self.state.fail_artifact(Some(sha));
        let failed = reconcile(peer).await.unwrap_err();
        assert!(failed.contains("artifact metadata unavailable"), "{failed}");
        let readiness = peer.cluster_readiness().unwrap();
        assert!(readiness.degraded);
        assert_eq!(readiness.applied_revision, previous_revision);
        assert!(resolve().is_some());
        assert_eq!(activation(peer), peers[1]);
        self.state.fail_artifact(None);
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
        assert!(reconcile(peer).await.is_err());
        assert!(resolve().is_some());
        assert_eq!(activation(peer), peers[1]);
        blobs.tamper(sha, generation, std::fs::read(spec).unwrap());

        (next, peers)
    }

    async fn verify_timeout(&self, peers: [[u64; 2]; 2]) {
        let Self {
            writer, peer, old, ..
        } = self;
        let id = old.id.as_str();
        let previous = peer.parallel_entry(id).unwrap();
        let previous_patch = peer.patch_revision().unwrap();
        let resolve = || peer.kernel().execution_model_handle::<u64>();
        // Use the production reconcile path with a shorter drain budget. The
        // desired revision moved, but the local revision, grants and activation
        // must stay unchanged and old admission must reopen for a later retry.
        let timed_out = peer
            .reconcile_with_drain_timeout(Duration::from_millis(20))
            .await
            .unwrap_err();
        assert!(timed_out.contains("active calls"), "{timed_out}");
        assert!(resolve().is_some());
        assert_eq!(peer.kernel().active_manifest(id).unwrap(), *old);
        assert_eq!(
            peer.kernel().permissions().plugin_grants(id),
            old.permissions.required
        );
        assert_eq!(peer.patch_revision().unwrap(), previous_patch);
        assert_eq!(peer.parallel_entry(id).as_ref(), Some(&previous));
        assert_eq!(peer.adapter_usage().await.unwrap()["complete"], false);
        assert_eq!([activation(writer), activation(peer)], peers);
    }

    async fn rollback(&self) {
        let writer = &self.writer;
        let id = self.old.id.as_str();
        let revision = writer.parallel_release(id).await.unwrap().revision;
        let review = writer.rollback_review(id, revision).unwrap();
        let task = writer
            .enqueue_rollback_cluster(id, revision, Some(review), None)
            .await
            .unwrap();
        run(writer, &task.id).await;
    }

    async fn check_inventory(&self) {
        let Self {
            writer, peer, old, ..
        } = self;
        let id = old.id.as_str();
        let resolve = || peer.kernel().execution_model_handle::<u64>();
        // A safe-mode replica deliberately has no external projection. Its
        // empty report must never be considered proof of adapter retirement.
        peer.external_disabled
            .store(true, std::sync::atomic::Ordering::Release);
        reconcile(peer).await.unwrap();
        let hidden = peer.adapter_usage().await.unwrap();
        assert_eq!(hidden["slots"], json!([]));
        assert_eq!(hidden["complete"], false);
        assert!(resolve().is_none());
        let report = writer.adapter_usage().await.unwrap();
        assert_eq!(report["complete"], true);
        assert!(report["slots"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["plugin_id"] == id && s["slot"] == "current" && s["service"] == "notes"));
        peer.external_disabled
            .store(false, std::sync::atomic::Ordering::Release);
        reconcile(peer).await.unwrap();
        let restored = peer.adapter_usage().await.unwrap();
        assert_eq!(restored["complete"], true);
        assert_eq!(restored["revision"], report["revision"]);
        assert_eq!(restored["mounted"], report["mounted"]);
        assert_eq!(peer.parallel_entry(id), writer.parallel_entry(id));
    }

    async fn check_emergency_disable(&self) {
        let Self {
            peer, old, state, ..
        } = self;
        let id = old.id.as_str();
        let resolve = || peer.kernel().execution_model_handle::<u64>();
        // Another approved cutover is now waiting on this replica. A newer
        // emergency disable must win even before the old stream is released.
        let stream = resolve().unwrap();
        let before_disable = peer.parallel_entry(id).unwrap();
        let unaffected = peer.kernel().execution_activation(INDEPENDENT).unwrap();

        Box::pin(self.rollback()).await;
        let mut sync = reconcile(peer);
        await_drain(peer, &mut sync).await;
        state.set_row_enabled(
            id,
            id,
            crate::cluster_backend::ClusterRowSource::Installed,
            false,
        );
        let error = tokio::time::timeout(Duration::from_secs(5), sync)
            .await
            .unwrap()
            .unwrap_err();
        assert!(error.contains("superseded"), "{error}");
        assert_eq!(peer.parallel_entry(id), Some(before_disable));
        assert!(peer.kernel().active_manifest(id).is_none());
        assert!(peer.kernel().permissions().plugin_grants(id).is_empty());
        assert_eq!(
            peer.kernel().execution_activation(INDEPENDENT),
            Some(unaffected)
        );
        drop(stream);
    }
}

async fn await_drain(peer: &PluginManager, sync: &mut SyncAttempt<'_>) {
    let resolve = || peer.kernel().execution_model_handle::<u64>();
    tokio::select! {
        done = sync => panic!("cutover passed a live stream: {done:?}"),
        _ = tokio::time::timeout(Duration::from_secs(10), async {
            while resolve().is_some() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }) => assert!(resolve().is_none(), "model admission was not closed"),
    }
}

#[tokio::test]
async fn signed_cluster_cutover_keeps_the_consumer_and_drains_the_old_service() {
    let replicas = Replicas::new();
    let Replicas {
        writer, peer, old, ..
    } = &replicas;
    let id = old.id.as_str();
    let consumer = Box::pin(replicas.install()).await;
    let stream = peer.kernel().execution_model_handle::<u64>().unwrap();
    let previous = peer.parallel_entry(id).unwrap();
    let (next, peers) = Box::pin(replicas.publish(consumer)).await;
    let previous_patch = peer.patch_revision().unwrap();
    Box::pin(replicas.verify_timeout(peers)).await;

    let mut sync = reconcile(peer);
    await_drain(peer, &mut sync).await;
    assert_eq!(activation(peer), peers[1]);
    assert_eq!(peer.kernel().active_manifest(id).unwrap(), *old);
    assert_eq!(peer.patch_revision().unwrap(), previous_patch);
    assert_eq!(peer.parallel_entry(id).as_ref(), Some(&previous));
    drop(stream);
    sync.await.unwrap();
    assert_eq!(peer.kernel().active_manifest(id).unwrap(), next);
    assert_eq!(activation(peer), peers[1]);

    assert_eq!(peer.parallel_entry(id), writer.parallel_entry(id));
    for pm in [writer, peer] {
        let report = pm.adapter_usage().await.unwrap();
        assert_eq!(report["complete"], true, "{report}");
        let slots = report["slots"].as_array().unwrap();
        let slot = |role: &str| {
            slots
                .iter()
                .find(|s| s["plugin_id"] == id && s["slot"] == role)
                .unwrap()
        };
        assert_eq!(slot("current")["state"], "independent");
        assert_eq!(slot("previous")["state"], "requires_adapter");
        assert_eq!(slot("previous")["service"], "notes");
    }

    Box::pin(replicas.rollback()).await;
    reconcile(peer).await.unwrap();
    assert!(peer.kernel().execution_model_handle::<u64>().is_some());
    assert_eq!([activation(writer), activation(peer)], peers);
    Box::pin(replicas.check_inventory()).await;
    Box::pin(replicas.check_emergency_disable()).await;
}

impl Replicas {
    fn standalone() -> Self {
        Self {
            old: paired_manifest("event:request:host.task"),
            ..Self::new()
        }
    }

    async fn update(&self, manifest: &PluginManifestV2) {
        let spec = package(self.dir.path(), manifest, &self.key).spec;
        self.update_from_spec(&manifest.id, spec).await;
    }

    async fn update_from_spec(&self, id: &str, spec: String) {
        let review = self
            .writer
            .inspect_spec(&spec)
            .await
            .unwrap()
            .update_review
            .unwrap();
        let task = self
            .writer
            .enqueue_update_cluster(
                id,
                PluginUpdateRequest {
                    local_spec: Some(spec),
                    expected_sha256: Some(review.expected_sha256.clone()),
                    ..Default::default()
                },
                ClusterUpdateOptions {
                    review: Some(review),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        run(&self.writer, &task.id).await;
    }
}

#[tokio::test]
async fn republishing_the_same_signed_route_after_rollback_keeps_consumers_active() {
    let replicas = Replicas::standalone();
    Box::pin(replicas.install()).await;
    let members = [&replicas.writer, &replicas.peer];
    let consumers = || members.map(|pm| pm.kernel().execution_activation(CONSUMER).unwrap());
    let active = consumers();
    let mut next = replicas.old.clone();
    next.version = "1.0.1".into();
    next.routes.push(
        serde_json::from_value(json!({
            "method":"POST", "path":"/notes/export", "auth":"required",
            "permission":"demo.notes:write"
        }))
        .unwrap(),
    );
    next.permissions
        .required
        .push("route:register:/notes/export".into());
    let id = &next.id;
    let kernel = replicas.peer.kernel();
    let open = || {
        kernel
            .events()
            .bind_execution(
                kernel.scope(),
                &agistack_runtime::PrincipalContext::local_desktop(),
            )
            .unwrap()
    };
    let enter = || async { kernel.events().enter_execution(id).unwrap() };
    let exported = || {
        kernel
            .routes()
            .match_route(id, "POST", "/notes/export")
            .is_some()
    };
    let before = open();
    let old = before.run(enter()).await;
    assert!(!exported());
    let spec = package(replicas.dir.path(), &next, &replicas.key).spec;
    Box::pin(replicas.update_from_spec(id, spec.clone())).await;
    reconcile(&replicas.peer).await.unwrap();
    let published = replicas.writer.release_view(id).unwrap();
    assert_eq!(replicas.peer.release_view(id).unwrap(), published);
    assert_eq!(consumers(), active);

    assert!(old.authorized());
    assert!(exported());
    assert!(!before.run(async { exported() }).await);
    drop((old, before));

    let published_lease = open();
    let upgraded = published_lease.run(enter()).await;
    Box::pin(replicas.rollback()).await;
    reconcile(&replicas.peer).await.unwrap();
    assert!(upgraded.authorized());
    assert!(!exported());
    assert!(!published_lease.run(async { exported() }).await);
    assert!(kernel
        .permissions()
        .check_plugin_capability(id, "default", "route:register:/notes/export")
        .is_err());
    drop((upgraded, published_lease));
    for pm in members {
        let restored = pm.release_view(id).unwrap();
        assert_eq!(
            restored.previous_artifact.as_ref(),
            Some(&published.artifact)
        );
        assert_eq!(Some(restored.artifact), published.previous_artifact);
        assert_eq!(pm.kernel().active_manifest(id).unwrap(), replicas.old);
    }
    assert_eq!(consumers(), active);

    // A fresh review of the original archive targets the exact retained digest.
    // Both replicas must accept the additive route, despite the slot reversal.
    Box::pin(replicas.update_from_spec(id, spec)).await;
    reconcile(&replicas.peer).await.unwrap();
    for pm in members {
        let release = pm.release_view(id).unwrap();
        assert!(release.revision > published.revision);
        assert_eq!(release.artifact, published.artifact);
        assert_eq!(release.previous_artifact, published.previous_artifact);
        assert_eq!(pm.kernel().active_manifest(id).unwrap(), next);
        assert_eq!(
            pm.kernel().permissions().plugin_grants(id),
            next.permissions.required
        );
    }
    assert_eq!(consumers(), active);
}

#[tokio::test]
async fn signed_peer_skips_a_release_without_revoking_in_flight_calls_or_dependents() {
    let replicas = Replicas::standalone();
    Box::pin(replicas.install()).await;
    let peer = &replicas.peer;
    let kernel = peer.kernel();
    let mut next = replicas.old.clone();
    let id = next.id.clone();
    let consumer = kernel.execution_activation(CONSUMER).unwrap();
    let old = kernel.execution_activation(&id).unwrap();
    let call = kernel
        .events()
        .bind_execution(
            kernel.scope(),
            &agistack_runtime::PrincipalContext::local_desktop(),
        )
        .unwrap();
    for version in ["1.0.1", "1.0.2"] {
        next.version = version.into();
        Box::pin(replicas.update(&next)).await;
    }
    reconcile(peer).await.unwrap();
    assert_eq!(kernel.active_manifest(&id).unwrap(), next);
    assert_eq!(kernel.execution_activation(CONSUMER), Some(consumer));
    assert_eq!(
        call.run(async { kernel.execution_activation(&id) }).await,
        Some(old)
    );
    drop(call);
    assert!(!kernel.has_retired_executions(&id));
}

#[tokio::test]
async fn signed_rollback_drains_only_the_provider_when_removing_an_event_and_its_grant() {
    let replicas = Replicas::standalone();
    Box::pin(replicas.install()).await;
    let mut next = replicas.old.clone();
    next.version = "1.1.0".into();
    next.events
        .publishes
        .push(serde_json::from_value(json!({"topic":"test.changed"})).unwrap());
    next.permissions
        .required
        .push("event:publish:test.changed".into());
    Box::pin(replicas.update(&next)).await;
    reconcile(&replicas.peer).await.unwrap();
    let consumer = |pm: &PluginManager| pm.kernel().execution_activation(CONSUMER).unwrap();
    let active = [consumer(&replicas.writer), consumer(&replicas.peer)];
    Box::pin(replicas.rollback()).await;

    // A concurrent drain owns this activation. A genuine shrinking rollback
    // must wait for the gate, never take the hot-swap or cascading unload path.
    let peer = replicas.peer.kernel();
    let held = peer.drain_plugin(&next.id).await.unwrap();
    let err = reconcile(&replicas.peer).await.unwrap_err();
    assert!(err.contains("replacement pending"), "{err}");
    assert_eq!(peer.active_manifest(&next.id).unwrap(), next);
    assert_eq!(consumer(&replicas.peer), active[1]);
    drop(held);
    reconcile(&replicas.peer).await.unwrap();
    for (pm, activation) in [&replicas.writer, &replicas.peer].into_iter().zip(active) {
        assert_eq!(pm.kernel().active_manifest(&next.id).unwrap(), replicas.old);
        assert_eq!(
            pm.kernel().permissions().plugin_grants(&next.id),
            replicas.old.permissions.required
        );
        assert_eq!(consumer(pm), activation);
    }
}

#[tokio::test]
async fn a_failed_cutover_metadata_read_cannot_delay_an_explicit_revocation() {
    use crate::cluster_backend::ClusterRowSource;
    let replicas = Replicas::new();
    let consumer = Box::pin(replicas.install()).await;
    let (_, peers) = Box::pin(replicas.publish(consumer)).await;
    let peer = &replicas.peer;
    let id = replicas.old.id.as_str();
    let snap = replicas.writer.cluster_load_snapshot().await.unwrap();
    let pkg = snap.packages.iter().find(|p| p.plugin_id == id).unwrap();
    replicas
        .state
        .fail_artifact(Some(&pkg.current_archive_sha256));
    let disable = |row| {
        replicas
            .state
            .set_row_enabled(row, row, ClusterRowSource::Installed, false)
    };
    disable(INDEPENDENT);
    assert!(reconcile(peer).await.is_err());
    assert!(peer.kernel().active_manifest(INDEPENDENT).is_none());
    assert!(peer.kernel().execution_model_handle::<u64>().is_some());
    assert_eq!(
        peer.kernel().execution_activation(CONSUMER),
        Some(peers[1][0])
    );
    disable(id);
    let _ = reconcile(peer).await;
    assert!(peer.kernel().active_manifest(id).is_none());
    assert!(peer.kernel().permissions().plugin_grants(id).is_empty());
}

mod graph;
