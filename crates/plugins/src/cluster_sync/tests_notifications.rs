use super::*;
use crate::manager::{PluginRowChange, PluginRowOp};
use agistack_runtime::manifest::{PluginNotificationSpec, PERM_UI_NOTIFY};

const ID: &str = "test.notify";
const EXTRA: &str = "test.notify-extra";
const OTHER: &str = "storage:kv:self";

fn edit(op: PluginRowOp) -> PluginRowChange {
    let insert = op == PluginRowOp::Insert;
    PluginRowChange {
        op,
        row_id: if insert { EXTRA } else { ID }.into(),
        plugin_id: insert.then(|| ID.into()),
        granted_permissions: Some(vec![OTHER.into(), PERM_UI_NOTIFY.into()]),
        ..Default::default()
    }
}

#[tokio::test]
async fn notification_grants_require_declarations_on_each_manual_and_rollback_path() {
    let tmp = tempfile::tempdir().unwrap();
    let key = tmp.path().join("pub.key");
    agipkg::keygen(&key).unwrap();
    let state = MockStateStore::new("proj-test", "cloud");
    let blobs = Arc::new(MockBlobStore::default());
    let replica = |name: &str| {
        make_cluster_manager(
            &tmp.path().join(name),
            name,
            state.clone(),
            blobs.clone(),
            MockSyncBroker::new(),
            Arc::new(InMemKvAndSecrets::default()),
        )
    };
    let writer = replica("writer");
    let publisher = std::fs::read_to_string(tmp.path().join("pub.pub")).unwrap();
    writer
        .add_trusted_publisher_cluster(&publisher, None)
        .await
        .unwrap();
    let mut m = PluginManifestV2::new(ID, ID, "1.0.0", PluginRuntimeKind::Declarative);
    m.schema_version = "2.1".into();
    m.multi_instance = true;
    m.assets.ui_dir = Some("ui".into());
    m.permissions.required.push(OTHER.into());
    m.permissions.optional.push("ui:*".into());
    let v1 = sign_test_manifest(tmp.path(), &m, "first", &key);
    writer
        .enqueue_install_cluster(install_req(v1.display().to_string()), Default::default())
        .await
        .unwrap();
    assert!(writer.run_cluster_task_once().await.unwrap());

    // A general UI wildcard is not a notification declaration.
    let rev = writer
        .cluster_load_snapshot()
        .await
        .unwrap()
        .head
        .desired_revision;
    let grants = vec![OTHER.to_owned(), PERM_UI_NOTIFY.to_owned()];
    assert_eq!(
        writer
            .update_plugin_permissions(ID, grants.clone())
            .await
            .unwrap_err(),
        "plugin_manager/undeclared_grant/1"
    );
    for op in [PluginRowOp::Patch, PluginRowOp::Insert] {
        assert_eq!(
            writer
                .apply_profile_patch_at_revision(vec![edit(op)], rev as u64)
                .await
                .unwrap_err(),
            "plugin_manager/undeclared_grant"
        );
    }
    assert_eq!(
        writer
            .cluster_load_snapshot()
            .await
            .unwrap()
            .head
            .desired_revision,
        rev
    );

    m.version = "2.0.0".into();
    m.permissions.optional = vec![PERM_UI_NOTIFY.into()];
    m.ui.isolation = Some("sandbox".into());
    m.ui.notifications = Some(PluginNotificationSpec {
        types: vec!["notice".into()],
        actions: vec![],
        reasons: vec![],
        pending_source: None,
    });
    let v2 = sign_test_manifest(tmp.path(), &m, "second", &key);
    writer
        .enqueue_update_cluster(
            ID,
            PluginUpdateRequest {
                local_spec: Some(v2.display().to_string()),
                ..Default::default()
            },
            Default::default(),
        )
        .await
        .unwrap();
    assert!(writer.run_cluster_task_once().await.unwrap());
    writer
        .update_plugin_permissions(ID, grants.clone())
        .await
        .unwrap();
    let rev = writer
        .cluster_load_snapshot()
        .await
        .unwrap()
        .head
        .desired_revision;
    writer
        .apply_profile_patch_at_revision(vec![edit(PluginRowOp::Insert)], rev as u64)
        .await
        .unwrap();
    let peer = replica("peer");
    peer.reconcile_from_cluster_once().await.unwrap();
    assert!(peer.notifications_granted(ID));

    writer
        .enqueue_rollback_cluster(ID, 2, None, None)
        .await
        .unwrap();
    assert!(writer.run_cluster_task_once().await.unwrap());
    let snap = writer.cluster_load_snapshot().await.unwrap();
    assert_eq!(snap.packages[0].current_version, "1.0.0");
    assert_eq!(snap.rows.len(), 2);
    for row in snap.rows {
        assert_eq!(row.granted_permissions_json, Some(json!([OTHER])));
    }
    // The peer still sees v2, but can no longer put its grant back.
    assert_eq!(
        peer.update_plugin_permissions(ID, grants)
            .await
            .unwrap_err(),
        "plugin_manager/undeclared_grant/1"
    );
    writer
        .enqueue_rollback_cluster(ID, 3, None, None)
        .await
        .unwrap();
    assert!(writer.run_cluster_task_once().await.unwrap());
    let cold = replica("cold");
    cold.reconcile_from_cluster_once().await.unwrap();
    assert_eq!(cold.manifest_for(ID).unwrap().version, "2.0.0");
    assert!(!cold.notifications_granted(ID));
}
