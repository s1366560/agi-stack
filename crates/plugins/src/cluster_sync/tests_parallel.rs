use std::sync::Arc;

use agistack_runtime::{PluginManifestV2, PrincipalContext};
use serde_json::json;

use super::test_support::*;
use super::test_support_mocks::*;
use crate::manager::{PluginManager, PluginRowChange, PluginRowOp};
use crate::ui::{UiLeaseOwner, UiLeaseRequest};
use crate::{agipkg, PluginTaskStatus};

async fn signed_writer(root: &std::path::Path) -> (Arc<PluginManager>, std::path::PathBuf, String) {
    let key = root.join("publisher.key");
    let key_id = agipkg::keygen(&key).unwrap();
    let writer = make_cluster_manager(
        &root.join("writer"),
        "writer",
        MockStateStore::new("proj-test", "cloud"),
        Arc::new(MockBlobStore::default()),
        MockSyncBroker::new(),
        Arc::new(InMemKvAndSecrets::default()),
    );
    let publisher = std::fs::read_to_string(key.with_extension("pub")).unwrap();
    writer
        .add_trusted_publisher_cluster(&publisher, None)
        .await
        .unwrap();
    (writer, key, key_id)
}

#[tokio::test]
async fn cluster_parallel_upgrade_refreshes_active_instance_alias() {
    let tmp = tempfile::tempdir().unwrap();
    let (writer, key, _) = signed_writer(tmp.path()).await;
    let id = "test.multi";
    let alias = "test.multi-second";
    let install = async |version: &str| {
        let manifest: PluginManifestV2 = serde_json::from_value(json!({
            "schema_version":"2.1", "id":id, "name":"Multi", "version":version,
            "multi_instance":true, "runtime":{"kind":"declarative","parallel":true},
            "assets":{"ui_dir":"ui"}
        }))
        .unwrap();
        let pkg = sign_test_manifest(tmp.path(), &manifest, version, &key);
        let task = writer
            .enqueue_install_cluster(
                install_req(pkg.display().to_string()),
                crate::ClusterInstallOptions::default(),
            )
            .await
            .unwrap();
        assert!(writer.run_cluster_task_once().await.unwrap());
        let done = writer.get_task_cluster(&task.id).await.unwrap().unwrap();
        assert_eq!(done.status, PluginTaskStatus::Done, "{:?}", done.error);
    };
    install("1.0.0").await;
    let (_, rev) = writer.list_plugins_versioned().await.unwrap();
    writer
        .apply_profile_patch_at_revision(
            vec![PluginRowChange {
                op: PluginRowOp::Insert,
                row_id: alias.into(),
                plugin_id: Some(id.into()),
                enabled: Some(true),
                ..Default::default()
            }],
            rev,
        )
        .await
        .unwrap();
    writer.reconcile_from_cluster_once().await.unwrap();

    // Inspect the actual mounted fibers, not the projected package metadata.
    let running = |row: &str| writer.kernel().active_manifest(row).unwrap().version;
    assert_eq!(running(id), "1.0.0");
    assert_eq!(running(alias), "1.0.0");
    install("1.0.1").await;
    writer.reconcile_from_cluster_once().await.unwrap();
    assert_eq!(running(id), "1.0.1");
    assert_eq!(running(alias), "1.0.1");
}

#[tokio::test]
async fn cluster_parallel_upgrade_keeps_live_panel_until_revoked_and_blocks_eviction() {
    let tmp = tempfile::tempdir().unwrap();
    let (writer, key, key_id) = signed_writer(tmp.path()).await;
    let id = "test.panel";
    let install = async |version: &str| {
        let manifest: PluginManifestV2 = serde_json::from_value(json!({
            "schema_version":"2.1","id":id,"name":"Test panel","version":version,
            "runtime":{"kind":"declarative","parallel":true},
            "permissions":{"required":["ui:client_module","ui:slot:header.actions"]},
            "ui":{"isolation":"sandbox","slots":[{
                "slot":"header.actions","id":"panel","title":"Panel",
                "renderer":"client_module","scope":"session_maybe",
                "entry":"ui/main.mjs","export_name":"Panel","match_key":"test-panel"
            }]},
            "assets":{"ui_dir":"ui"}
        }))
        .unwrap();
        let ui = tmp.path().join(format!("stage-{id}-{version}/ui"));
        std::fs::create_dir_all(&ui).unwrap();
        std::fs::write(
            ui.join("main.mjs"),
            format!("export const Panel = '{version}';"),
        )
        .unwrap();
        let pkg = sign_test_manifest(tmp.path(), &manifest, version, &key);
        let task = writer
            .enqueue_install_cluster(
                install_req(pkg.display().to_string()),
                crate::ClusterInstallOptions::default(),
            )
            .await
            .unwrap();
        assert!(writer.run_cluster_task_once().await.unwrap());
        writer.get_task_cluster(&task.id).await.unwrap().unwrap()
    };
    let first = install("1.0.0").await;
    assert_eq!(first.status, PluginTaskStatus::Done, "{:?}", first.error);
    let rev = writer.client_modules(id).unwrap().revision;
    let entry = format!("/api/v1/plugins/{id}/assets/ui/main.mjs?rev={rev}");
    let principal = PrincipalContext::local_desktop();
    let owner = UiLeaseOwner::new("proj-test", &principal, "session");
    let lease = writer
        .acquire_ui_lease(
            &owner,
            &principal,
            UiLeaseRequest {
                plugin_id: id,
                scope: "tab-1",
                entry: &entry,
                expected_lease_id: None,
                session_id: None,
            },
        )
        .await
        .unwrap();
    let assets = async || {
        writer
            .ui_lease_asset(&owner, &lease.lease_id, id, &rev, "ui/main.mjs")
            .await
            .map(|(_, body)| body)
    };
    let initial = b"export const Panel = '1.0.0';".to_vec();
    assert_eq!(assets().await.as_ref(), Some(&initial));
    let second = install("1.0.1").await;
    assert_eq!(second.status, PluginTaskStatus::Done, "{:?}", second.error);
    assert_ne!(writer.client_modules(id).unwrap().revision, rev);
    // Declarative modules retain their renderer assets but have no old backend route.
    let retained = writer
        .ui_lease(&owner, &lease.lease_id, Some(&principal))
        .await
        .unwrap();
    assert_eq!(retained.generation, lease.generation);
    assert_eq!(assets().await.as_ref(), Some(&initial));
    let third = install("1.0.2").await;
    assert_eq!(third.status, PluginTaskStatus::Failed);
    assert!(third.error.unwrap().contains("parallel_slots_busy"));
    assert_eq!(writer.manifest_for(id).unwrap().version, "1.0.1");
    let revision = writer.parallel_release(id).await.unwrap().revision;
    writer
        .enqueue_rollback_cluster(id, revision, None, None)
        .await
        .unwrap();
    assert!(writer.run_cluster_task_once().await.unwrap());
    assert_eq!(writer.manifest_for(id).unwrap().version, "1.0.0");
    assert_eq!(assets().await.as_ref(), Some(&initial));
    writer
        .remove_trusted_publisher_cluster(&key_id)
        .await
        .unwrap();
    assert!(
        assets().await.is_none(),
        "publisher revocation must invalidate the panel"
    );
    assert!(writer
        .ui_lease(&owner, &lease.lease_id, None)
        .await
        .is_err());
}

#[tokio::test]
async fn cluster_replacement_requires_the_review_of_the_signed_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let (writer, key, _) = signed_writer(tmp.path()).await;
    let id = "test.approved";
    let mut manifest: PluginManifestV2 = serde_json::from_value(json!({
        "schema_version":"2.1", "id":id, "name":"Consent", "version":"1.0.0",
        "runtime":{"kind":"declarative","parallel":true}, "assets":{"ui_dir":"ui"}
    }))
    .unwrap();
    let old = sign_test_manifest(tmp.path(), &manifest, "old", &key);
    writer
        .enqueue_install_cluster(install_req(old.display().to_string()), Default::default())
        .await
        .unwrap();
    assert!(writer.run_cluster_task_once().await.unwrap());
    manifest.version = "1.1.0".into();
    manifest.permissions.required.push("storage:kv:self".into());
    let new = sign_test_manifest(tmp.path(), &manifest, "new", &key);
    let spec = new.display().to_string();
    let review = writer
        .inspect_spec(&spec)
        .await
        .unwrap()
        .update_review
        .unwrap();
    assert_eq!(review.missing_permissions, ["storage:kv:self"]);
    let mut wrong = review.clone();
    wrong.missing_permissions.clear();
    for (approval, expected) in [
        (None, PluginTaskStatus::Failed),
        (Some(wrong), PluginTaskStatus::Failed),
        (Some(review.clone()), PluginTaskStatus::Done),
    ] {
        let task = writer
            .enqueue_update_cluster(
                id,
                crate::fiber_bridge::PluginUpdateRequest {
                    local_spec: Some(spec.clone()),
                    expected_sha256: approval.as_ref().map(|r| r.expected_sha256.clone()),
                    ..Default::default()
                },
                crate::ClusterUpdateOptions {
                    review: approval,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(writer.run_cluster_task_once().await.unwrap());
        let done = writer.get_task_cluster(&task.id).await.unwrap().unwrap();
        assert_eq!(done.status, expected, "{:?}", done.error);
        let granted = writer.kernel.permissions().plugin_grants(id);
        assert_eq!(
            granted.contains(&"storage:kv:self".into()),
            expected == PluginTaskStatus::Done
        );
    }
    let rollback = writer.rollback_review(id, 2).unwrap();
    let task = writer
        .enqueue_rollback_cluster(id, 2, Some(rollback), None)
        .await
        .unwrap();
    assert!(writer.run_cluster_task_once().await.unwrap());
    let done = writer.get_task_cluster(&task.id).await.unwrap().unwrap();
    assert_eq!(done.status, PluginTaskStatus::Done, "{:?}", done.error);
    assert!(writer.kernel.permissions().plugin_grants(id).is_empty());
}
