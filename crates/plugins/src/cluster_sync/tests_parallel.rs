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
async fn disabling_a_cluster_component_revokes_only_its_grants_even_when_staging_fails() {
    use crate::cluster_backend::ClusterRowSource;
    let tmp = tempfile::tempdir().unwrap();
    let state = MockStateStore::new("proj-test", "cloud");
    let writer = make_cluster_manager(
        tmp.path(),
        "writer",
        state.clone(),
        Arc::new(MockBlobStore::default()),
        MockSyncBroker::new(),
        Arc::new(InMemKvAndSecrets::default()),
    );
    let key = tmp.path().join("publisher.key");
    agipkg::keygen(&key).unwrap();
    let publisher = std::fs::read_to_string(key.with_extension("pub")).unwrap();
    writer
        .add_trusted_publisher_cluster(&publisher, None)
        .await
        .unwrap();
    let owner = "agistack.plan-todo";
    let child = "agistack.subagent-team";
    for id in [owner, child] {
        let manifest: PluginManifestV2 = serde_json::from_value(json!({
            "schema_version":"2.1", "id":id, "name":id, "version":"1.0.0",
            "runtime":{"kind":"declarative","parallel":true},
            "permissions":{"required":["storage:kv:self"]},
            "assets":{"ui_dir":"ui"}
        }))
        .unwrap();
        let pkg = sign_test_manifest(tmp.path(), &manifest, id, &key);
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
    }
    writer.reconcile_from_cluster_once().await.unwrap();
    let kernel = writer.kernel();
    assert_eq!(kernel.active_plugin_owners(), [owner]);
    assert_eq!(
        kernel.permissions().plugin_grants(child),
        ["storage:kv:self"]
    );
    state.insert_unreachable_package("test.s3_broken");
    state.set_row_enabled(child, child, ClusterRowSource::Installed, false);
    assert!(writer.reconcile_from_cluster_once().await.is_err());
    assert!(kernel.active_manifest(child).is_none());
    assert!(kernel.permissions().plugin_grants(child).is_empty());
    assert!(kernel.active_manifest(owner).is_some());
    assert_eq!(
        kernel.permissions().plugin_grants(owner),
        ["storage:kv:self"]
    );
}
