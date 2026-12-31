use super::test_support::MockStateStore;
use super::test_support_mocks::{
    install_req, make_cluster_manager, sign_test_manifest, InMemKvAndSecrets, MockBlobStore,
    MockSyncBroker,
};
use crate::agipkg;
use crate::fiber_bridge::PluginUpdateRequest;
use crate::task_queue::PluginTaskStatus;
use crate::{ClusterInstallOptions, ClusterUpdateOptions, PluginManager};
use agistack_runtime::{
    manifest::{PluginNotificationSpec, PERM_UI_NOTIFY},
    PluginManifestV2, PluginRuntimeKind,
};
use std::sync::Arc;

const ID: &str = "test.reviewed";

struct Fixture {
    tmp: tempfile::TempDir,
    pod: Arc<PluginManager>,
}

impl Fixture {
    async fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let pod = make_cluster_manager(
            &tmp.path().join("pod"),
            "review-a",
            MockStateStore::new("proj-test", "cloud"),
            Arc::new(MockBlobStore::default()),
            MockSyncBroker::new(),
            Arc::new(InMemKvAndSecrets::default()),
        );
        agipkg::keygen(&tmp.path().join("pub.key")).unwrap();
        let key = std::fs::read_to_string(tmp.path().join("pub.pub")).unwrap();
        pod.add_trusted_publisher_cluster(&key, None).await.unwrap();
        Self { tmp, pod }
    }

    fn package(&self, version: &str, body: &str, notify: bool) -> String {
        let mut m = PluginManifestV2::new(ID, ID, version, PluginRuntimeKind::Declarative);
        m.assets.ui_dir = Some("ui".into());
        if notify {
            m.schema_version = "2.1".into();
            m.permissions.optional.push(PERM_UI_NOTIFY.into());
            m.ui.isolation = Some("sandbox".into());
            m.ui.notifications = Some(PluginNotificationSpec {
                types: vec!["notice".into()],
                actions: vec![],
                reasons: vec![],
                pending_source: None,
            });
        }
        sign_test_manifest(self.tmp.path(), &m, body, &self.tmp.path().join("pub.key"))
            .display()
            .to_string()
    }

    async fn preview(&self, spec: &str) -> String {
        self.pod
            .inspect_spec(spec)
            .await
            .unwrap()
            .package_sha256
            .unwrap()
    }

    async fn install(&self, spec: &str, binding: &str, allow: Option<bool>) -> String {
        self.pod
            .enqueue_install_cluster(
                install_req(spec),
                ClusterInstallOptions {
                    expected_sha256: Some(binding.into()),
                    allow_notifications: allow,
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .id
    }

    async fn run(&self, id: &str, status: PluginTaskStatus) {
        assert!(self.pod.run_cluster_task_once().await.unwrap());
        let task = self.pod.get_task_cluster(id).await.unwrap().unwrap();
        assert_eq!(task.status, status, "{:?}", task.error);
    }
}

#[tokio::test]
async fn checked_install_and_update_keep_preview_and_archive_identities_distinct() {
    let f = Fixture::new().await;
    let spec = f.package("1.0.0", "one", true);
    let binding = f.preview(&spec).await;
    let archive = agipkg::sha256(&std::fs::read(&spec).unwrap());
    assert_ne!(binding, archive);
    let id = f.install(&spec, &binding, Some(true)).await;
    f.run(&id, PluginTaskStatus::Done).await;
    let snap = f.pod.cluster_load_snapshot().await.unwrap();
    assert_eq!(snap.packages[0].current_archive_sha256, archive);
    assert!(f.pod.notifications_granted(ID));
    let spec = f.package("2.0.0", "two", true);
    let update = f
        .pod
        .enqueue_update_cluster(
            ID,
            PluginUpdateRequest {
                expected_sha256: Some(f.preview(&spec).await),
                local_spec: Some(spec),
                ..Default::default()
            },
            ClusterUpdateOptions {
                allow_notifications: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    f.run(&update.id, PluginTaskStatus::Done).await;
    assert!(!f.pod.notifications_granted(ID));
    assert_eq!(f.pod.manifest_for(ID).unwrap().version, "2.0.0");
}

#[tokio::test]
async fn replacing_a_signed_candidate_after_preview_never_installs_or_grants() {
    let f = Fixture::new().await;
    let spec = f.package("1.0.0", "one", true);
    let id = f.install(&spec, &f.preview(&spec).await, Some(true)).await;
    assert_eq!(spec, f.package("1.0.0", "changed", true));
    f.run(&id, PluginTaskStatus::Failed).await;
    let snap = f.pod.cluster_load_snapshot().await.unwrap();
    assert!(snap.packages.is_empty());
    assert!(!f.pod.notifications_granted(ID));
}

#[tokio::test]
async fn a_notification_choice_requires_a_preview_and_a_declared_capability() {
    let f = Fixture::new().await;
    let spec = f.package("1.0.0", "one", false);
    assert!(f
        .pod
        .enqueue_install_cluster(
            install_req(&spec),
            ClusterInstallOptions {
                allow_notifications: Some(true),
                ..Default::default()
            }
        )
        .await
        .is_err());
    let id = f.install(&spec, &f.preview(&spec).await, Some(true)).await;
    f.run(&id, PluginTaskStatus::Failed).await;
    assert!(f.pod.manifest_for(ID).is_none());
}

#[tokio::test]
async fn cluster_batch_pins_each_reviewed_package_and_checks_plan_before_enqueue() {
    let f = Fixture::new().await;
    *f.pod.seed_plugins_dir.write().unwrap() = Some(f.tmp.path().to_owned());
    let ids = vec![ID.to_owned()];
    f.package("1.0.0", "one", true);
    let plan = f.pod.resolve_install_plan(&ids).await.unwrap();
    assert_eq!(plan.to_install_count, 1);
    f.package("1.0.0", "two", true);
    let stale = f
        .pod
        .enqueue_batch_install_cluster(&ids, false, false, &plan.plan_sha256, &ids, None)
        .await;
    assert!(stale.is_err());
    assert!(!f.pod.run_cluster_task_once().await.unwrap());
    let verified = f.pod.resolve_install_plan(&ids).await.unwrap();
    let queued = f
        .pod
        .enqueue_batch_install_cluster(&ids, false, false, &verified.plan_sha256, &ids, None)
        .await
        .unwrap();
    f.package("1.0.0", "three", true);
    f.run(&queued.enqueued_tasks[0].id, PluginTaskStatus::Failed)
        .await;
    assert!(!f.pod.notifications_granted(ID));
    let current = f.pod.resolve_install_plan(&ids).await.unwrap();
    let queued = f
        .pod
        .enqueue_batch_install_cluster(&ids, false, false, &current.plan_sha256, &ids, None)
        .await
        .unwrap();
    f.run(&queued.enqueued_tasks[0].id, PluginTaskStatus::Done)
        .await;
    assert!(f.pod.notifications_granted(ID));
}
