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

#[test]
fn task_digest_format_is_explicit_and_legacy_jobs_only_accept_archive_identity() {
    use super::install_review::{notification_choice, Expected, PACKAGE_BINDING};
    use serde_json::json;
    let digest = "ab".repeat(32);
    let old = json!({"expected_sha256":digest,"allow_notifications":true});
    let expected = Expected::from_task(&old).unwrap();
    assert!(matches!(expected,Expected::Archive(s) if s == digest));
    assert!(notification_choice(&old, expected).is_err());
    let new = json!({"expected_sha256":digest,"sha256_kind":PACKAGE_BINDING});
    assert!(matches!(Expected::from_task(&new),Ok(Expected::Binding(s)) if s == digest));
    for invalid in [
        json!({"expected_sha256":""}),
        json!({"expected_sha256":"gg".repeat(32)}),
        json!({"expected_sha256":digest, "sha256_kind":"unknown"}),
        json!({"sha256_kind":false}),
    ] {
        assert!(Expected::from_task(&invalid).is_err());
    }
}

#[tokio::test]
async fn revoked_publisher_cannot_pass_an_earlier_preview() {
    let f = Fixture::new().await;
    let spec = f.package("1.0.0", "one", true);
    let preview = f.pod.inspect_spec(&spec).await.unwrap();
    let id = f
        .install(&spec, &preview.package_sha256.unwrap(), None)
        .await;
    f.pod
        .remove_trusted_publisher_cluster(&preview.signer_key_id.unwrap())
        .await
        .unwrap();
    f.run(&id, PluginTaskStatus::Failed).await;
    assert!(f
        .pod
        .cluster_load_snapshot()
        .await
        .unwrap()
        .packages
        .is_empty());
}

#[tokio::test]
async fn cluster_batch_verifies_each_signed_distribution_member() {
    let f = Fixture::new().await;
    let dist = f.tmp.path().join("dist");
    let key = f.tmp.path().join("pub.key");
    let group = agipkg::bundle::GROUPS[0];
    for &id in group {
        let mut m = PluginManifestV2::new(id, id, "1.0.0", PluginRuntimeKind::Declarative);
        m.assets.ui_dir = Some("ui".into());
        sign_test_manifest(f.tmp.path(), &m, id, &key);
    }
    agipkg::bundle::distribute(f.tmp.path(), &dist, &key).unwrap();
    *f.pod.seed_plugins_dir.write().unwrap() = Some(dist);
    let ids = vec![format!("pack:{}", group[0])];
    let plan = f.pod.resolve_install_plan(&ids).await.unwrap();
    let queued = f
        .pod
        .enqueue_batch_install_cluster(&ids, false, false, &plan.plan_sha256, &[], None)
        .await
        .unwrap();
    assert_eq!(
        queued.enqueued_tasks.len(),
        group.len(),
        "{:?}",
        queued.unresolved
    );
    for task in queued.enqueued_tasks {
        f.run(&task.id, PluginTaskStatus::Done).await;
    }
    for &id in group {
        assert!(f.pod.manifest_for(id).is_some());
    }
}

#[tokio::test]
async fn confirmed_updates_carry_the_reviewed_choice_and_reject_stale_permissions() {
    let f = Fixture::new().await;
    let spec = f.package("1.0.0", "one", true);
    let task = f.install(&spec, &f.preview(&spec).await, None).await;
    f.run(&task, PluginTaskStatus::Done).await;
    *f.pod.seed_plugins_dir.write().unwrap() = Some(f.tmp.path().to_owned());
    let spec = f.package("2.0.0", "two", true);
    let mut review = f
        .pod
        .inspect_spec(&spec)
        .await
        .unwrap()
        .update_review
        .unwrap();
    review.allow_notifications = Some(true);
    let mut modified = review.clone();
    modified.expected_sha256 = "00".repeat(32);
    assert!(f
        .pod
        .enqueue_confirmed_updates_cluster(vec![modified], None)
        .await
        .is_err());
    let queued = f
        .pod
        .enqueue_confirmed_updates_cluster(vec![review], None)
        .await
        .unwrap();
    f.run(&queued[0].id, PluginTaskStatus::Done).await;
    assert!(f.pod.notifications_granted(ID));
    let spec = f.package("3.0.0", "three", true);
    let mut review = f
        .pod
        .inspect_spec(&spec)
        .await
        .unwrap()
        .update_review
        .unwrap();
    review.allow_notifications = Some(true);
    let queued = f
        .pod
        .enqueue_confirmed_updates_cluster(vec![review], None)
        .await
        .unwrap();
    f.pod
        .cluster_update_plugin_permissions(ID, vec![], None)
        .await
        .unwrap();
    f.run(&queued[0].id, PluginTaskStatus::Failed).await;
    assert!(!f.pod.notifications_granted(ID));
    assert_eq!(f.pod.manifest_for(ID).unwrap().version, "2.0.0");
}

#[tokio::test]
async fn identical_archives_respect_explicit_changes_and_never_regrant_after_withdrawal() {
    let f = Fixture::new().await;
    let spec = f.package("1.0.0", "same", true);
    let preview = f.preview(&spec).await;
    for (choice, granted) in [
        (Some(true), true),
        (None, true),
        (Some(false), false),
        (None, false),
    ] {
        let id = f.install(&spec, &preview, choice).await;
        f.run(&id, PluginTaskStatus::Done).await;
        assert_eq!(f.pod.notifications_granted(ID), granted);
    }
    let current = f.pod.cluster_load_snapshot().await.unwrap();
    assert!(current.packages[0].previous_archive_sha256.is_none());
}
