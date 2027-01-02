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
async fn cluster_release_checks_consumers_of_an_alias_with_disabled_primary() {
    let tmp = tempfile::tempdir().unwrap();
    let (writer, key, _) = signed_writer(tmp.path()).await;
    let id = "test.multi";
    let alias = "test.multi-second";
    let install = async |name: &str, version: &str, range: Option<&str>| {
        let mut manifest: PluginManifestV2 = serde_json::from_value(json!({
            "schema_version":"2.1", "id":name, "name":name, "version":version,
            "multi_instance":name == id, "runtime":{"kind":"declarative","parallel":true},
            "assets":{"ui_dir":"ui"}
        }))
        .unwrap();
        if name == id {
            // Only the alias is enabled. The disabled primary must not be
            // counted as a second provider when computing optional metadata.
            manifest.provides.push("capability:notes".into());
        }
        if let Some(range) = range {
            manifest
                .dependencies
                .push(agistack_runtime::PluginDependencySpec {
                    target: alias.into(),
                    version_range: Some(range.into()),
                    optional: false,
                });
        }
        let pkg = sign_test_manifest(tmp.path(), &manifest, version, &key);
        let task = writer
            .enqueue_install_cluster(install_req(pkg.display().to_string()), Default::default())
            .await
            .unwrap();
        assert!(writer.run_cluster_task_once().await.unwrap());
        writer.get_task_cluster(&task.id).await.unwrap().unwrap()
    };
    let revision = async || writer.list_plugins_versioned().await.unwrap().1;
    assert_eq!(
        install(id, "1.0.0", None).await.status,
        PluginTaskStatus::Done
    );
    writer
        .insert_plugin_row_at_revision(id, alias, revision().await)
        .await
        .unwrap();
    writer
        .toggle_plugins_at_revision(
            vec![(id.into(), false), (alias.into(), true)],
            revision().await,
        )
        .await
        .unwrap();
    let pinned = "test.pinned";
    let tolerant = "test.tolerant";
    for (name, range) in [(pinned, "=1.0.0"), (tolerant, "^1.0.0")] {
        let task = install(name, "1.0.0", Some(range)).await;
        assert_eq!(task.status, PluginTaskStatus::Done, "{:?}", task.error);
    }
    let before = revision().await;
    let failed = install(id, "1.0.1", None).await;
    assert_eq!(failed.status, PluginTaskStatus::Failed);
    assert!(failed.error.unwrap().contains(alias));
    assert_eq!(revision().await, before);
    assert_eq!(
        writer.kernel().active_manifest(alias).unwrap().version,
        "1.0.0"
    );
    assert!(writer.kernel().active_manifest(pinned).is_some());

    writer.toggle_plugin(pinned, false, false).await.unwrap();
    let upgraded = install(id, "1.0.1", None).await;
    assert_eq!(
        upgraded.status,
        PluginTaskStatus::Done,
        "{:?}",
        upgraded.error
    );
    assert_eq!(
        writer.kernel().active_manifest(alias).unwrap().version,
        "1.0.1"
    );
    assert!(writer.kernel().active_manifest(tolerant).is_some());
    let after = revision().await;
    assert!(writer
        .toggle_plugins_at_revision(vec![(pinned.into(), true)], after)
        .await
        .unwrap_err()
        .contains(alias));
    assert_eq!(revision().await, after);
    let pin_next = "test.pin-next";
    let new_pin = install(pin_next, "1.0.0", Some("=1.0.1")).await;
    assert_eq!(
        new_pin.status,
        PluginTaskStatus::Done,
        "{:?}",
        new_pin.error
    );
    let rev = revision().await;
    let release = writer.parallel_release(id).await.unwrap();
    let task = writer
        .enqueue_rollback_cluster(id, release.revision, None, None)
        .await
        .unwrap();
    assert!(writer.run_cluster_task_once().await.unwrap());
    let failed = writer.get_task_cluster(&task.id).await.unwrap().unwrap();
    assert_eq!(failed.status, PluginTaskStatus::Failed);
    assert!(failed.error.unwrap().contains(alias));
    assert_eq!(revision().await, rev);
    assert_eq!(
        writer.kernel().active_manifest(alias).unwrap().version,
        "1.0.1"
    );
    assert!(writer.kernel().active_manifest(pin_next).is_some());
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
    // A tampered review must be rejected before it can occupy a FIFO slot.
    assert!(writer
        .enqueue_update_cluster(
            id,
            crate::fiber_bridge::PluginUpdateRequest {
                local_spec: Some(spec.clone()),
                expected_sha256: Some(wrong.expected_sha256.clone()),
                ..Default::default()
            },
            crate::ClusterUpdateOptions {
                review: Some(wrong),
                ..Default::default()
            },
        )
        .await
        .is_err());
    assert!(!writer.run_cluster_task_once().await.unwrap());
    assert!(writer.kernel.permissions().plugin_grants(id).is_empty());
    for (approval, expected) in [
        (None, PluginTaskStatus::Failed),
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
    let reviewed_revision = writer.parallel_release(id).await.unwrap().revision;
    assert_eq!(reviewed_revision, 2, "the first installation starts at one");
    let rollback = writer.rollback_review(id, reviewed_revision).unwrap();
    let task = writer
        .enqueue_rollback_cluster(id, reviewed_revision, Some(rollback), None)
        .await
        .unwrap();
    assert!(writer.run_cluster_task_once().await.unwrap());
    let done = writer.get_task_cluster(&task.id).await.unwrap().unwrap();
    assert_eq!(done.status, PluginTaskStatus::Done, "{:?}", done.error);
    assert!(writer.kernel.permissions().plugin_grants(id).is_empty());

    // The legacy rollback API carries a revision but no installation ID.
    // A delayed request from before uninstall must not target the new pair.
    let original = writer.parallel_installation(id).unwrap();
    writer.enqueue_uninstall_cluster(id, None).await.unwrap();
    assert!(writer.run_cluster_task_once().await.unwrap());
    writer
        .enqueue_install_cluster(install_req(old.display().to_string()), Default::default())
        .await
        .unwrap();
    assert!(writer.run_cluster_task_once().await.unwrap());
    assert_ne!(writer.parallel_installation(id).unwrap(), original);
    manifest.version = "1.2.0".into();
    manifest.permissions.required.clear();
    let after = sign_test_manifest(tmp.path(), &manifest, "after", &key);
    writer
        .enqueue_update_cluster(
            id,
            crate::fiber_bridge::PluginUpdateRequest {
                local_spec: Some(after.display().to_string()),
                ..Default::default()
            },
            Default::default(),
        )
        .await
        .unwrap();
    assert!(writer.run_cluster_task_once().await.unwrap());
    let revision = writer.parallel_release(id).await.unwrap().revision;
    assert_eq!(revision, 5);
    for invalid in [0, u64::MAX] {
        assert!(writer
            .enqueue_rollback_cluster(id, invalid, None, None)
            .await
            .is_err());
    }
    let stale = writer
        .enqueue_rollback_cluster(id, reviewed_revision, None, None)
        .await
        .unwrap();
    assert!(writer.run_cluster_task_once().await.unwrap());
    let task = writer.get_task_cluster(&stale.id).await.unwrap().unwrap();
    assert_eq!(task.status, PluginTaskStatus::Failed);
    assert_eq!(writer.manifest_for(id).unwrap().version, "1.2.0");
    writer
        .enqueue_rollback_cluster(id, revision, None, None)
        .await
        .unwrap();
    assert!(writer.run_cluster_task_once().await.unwrap());
    assert_eq!(writer.manifest_for(id).unwrap().version, "1.0.0");
}

#[tokio::test]
async fn queued_cluster_update_cannot_resurrect_or_replace_a_retired_installation() {
    use crate::cluster_backend::{ClusterCommitOutcome, ClusterDesiredMutation};

    let tmp = tempfile::tempdir().unwrap();
    let (writer, key, _) = signed_writer(tmp.path()).await;
    let id = "test.retiring";
    let signed = |version: &str| {
        let manifest: PluginManifestV2 = serde_json::from_value(json!({
            "schema_version":"2.1", "id":id, "name":"Retire", "version":version,
            "runtime":{"kind":"declarative","parallel":true}, "assets":{"ui_dir":"ui"}
        }))
        .unwrap();
        sign_test_manifest(tmp.path(), &manifest, version, &key)
            .display()
            .to_string()
    };
    let first = signed("1.0.0");
    let next = signed("1.0.1");
    let runtime = writer.cluster_runtime().unwrap();
    let state = &runtime.backend.state;
    for reinstall in [false, true] {
        writer
            .enqueue_install_cluster(install_req(first.clone()), Default::default())
            .await
            .unwrap();
        assert!(writer.run_cluster_task_once().await.unwrap());
        let update = writer
            .enqueue_update_cluster(
                id,
                crate::fiber_bridge::PluginUpdateRequest {
                    local_spec: Some(next.clone()),
                    ..Default::default()
                },
                Default::default(),
            )
            .await
            .unwrap();

        // Another controller changed the desired state after the request
        // was captured. A CAS retry must keep the original installation ID.
        let desired = writer.cluster_load_snapshot().await.unwrap();
        let head = state
            .commit_desired_mutation(&ClusterDesiredMutation {
                expected_desired_revision: desired.head.desired_revision,
                delete_packages: vec![id.into()],
                delete_rows: vec![id.into()],
                ..Default::default()
            })
            .await
            .unwrap();
        let ClusterCommitOutcome::Committed(head) = head else {
            panic!("retirement failed")
        };
        if reinstall {
            let mut pkg = desired.packages[0].clone();
            pkg.installation_id = "different-installation".into();
            let result = state
                .commit_desired_mutation(&ClusterDesiredMutation {
                    expected_desired_revision: head.desired_revision,
                    upsert_packages: vec![pkg],
                    upsert_rows: desired.rows,
                    ..Default::default()
                })
                .await
                .unwrap();
            assert!(matches!(result, ClusterCommitOutcome::Committed(_)));
        }
        assert!(writer.run_cluster_task_once().await.unwrap());
        let task = writer.get_task_cluster(&update.id).await.unwrap().unwrap();
        assert_eq!(task.status, PluginTaskStatus::Failed);
        assert!(task.error.unwrap().contains("retirement_conflict"));
        let packages = writer.cluster_load_snapshot().await.unwrap().packages;
        assert_eq!(packages.len(), usize::from(reinstall));
        if reinstall {
            assert_eq!(packages[0].current_version, "1.0.0");
        }
    }
}

#[tokio::test]
async fn lagging_replica_remounts_identical_bytes_only_on_reinstall() {
    let tmp = tempfile::tempdir().unwrap();
    let key = tmp.path().join("pub.key");
    agipkg::keygen(&key).unwrap();
    let state = MockStateStore::new("proj-test", "cloud");
    let blobs = Arc::new(MockBlobStore::default());
    let replica = |id: &str| {
        make_cluster_manager(
            &tmp.path().join(id),
            id,
            state.clone(),
            blobs.clone(),
            MockSyncBroker::new(),
            Arc::new(InMemKvAndSecrets::default()),
        )
    };
    let writer = replica("writer");
    let peer = replica("peer");
    let publisher = std::fs::read_to_string(key.with_extension("pub")).unwrap();
    writer
        .add_trusted_publisher_cluster(&publisher, None)
        .await
        .unwrap();
    let registry = peer.runtime().plugin_registry();
    for (id, parallel) in [("test.serial", false), ("test.parallel", true)] {
        let manifest: PluginManifestV2 = serde_json::from_value(json!({
            "schema_version":"2.1", "id":id, "name":"Same bytes", "version":"1.0.0",
            "runtime":{"kind":"declarative","parallel":parallel}, "assets":{"ui_dir":"ui"}
        }))
        .unwrap();
        let archive = sign_test_manifest(tmp.path(), &manifest, id, &key);
        let install = async || {
            let task = writer
                .enqueue_install_cluster(
                    install_req(archive.display().to_string()),
                    Default::default(),
                )
                .await
                .unwrap();
            assert!(writer.run_cluster_task_once().await.unwrap());
            let done = writer.get_task_cluster(&task.id).await.unwrap().unwrap();
            assert_eq!(done.status, PluginTaskStatus::Done, "{:?}", done.error);
        };
        install().await;
        peer.reconcile_from_cluster_once().await.unwrap();
        let before = registry.active_generation(id).unwrap();
        writer.enqueue_uninstall_cluster(id, None).await.unwrap();
        assert!(writer.run_cluster_task_once().await.unwrap());
        // The pod was offline throughout the old installation's retirement.
        install().await;
        peer.reconcile_from_cluster_once().await.unwrap();
        let after = registry.active_generation(id).unwrap();
        assert_ne!(before, after);
        peer.reconcile_from_cluster_once().await.unwrap();
        assert_eq!(registry.active_generation(id).unwrap(), after);
    }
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

#[tokio::test]
async fn compatible_cluster_metadata_update_keeps_dependents_and_inflight_calls() {
    let tmp = tempfile::tempdir().unwrap();
    let (writer, key, _) = signed_writer(tmp.path()).await;
    let id = "test.provider";
    let client = "test.client";
    let manifest = |id: &str| -> PluginManifestV2 {
        serde_json::from_value(json!({
            "schema_version":"2.1","id":id,"name":id,"version":"1.0.0",
            "runtime":{"kind":"declarative","parallel":true},"assets":{"ui_dir":"ui"}
        }))
        .unwrap()
    };
    let install = async |m: &PluginManifestV2| {
        let file = sign_test_manifest(tmp.path(), m, &m.name, &key);
        let task = writer
            .enqueue_install_cluster(install_req(file.display().to_string()), Default::default())
            .await
            .unwrap();
        assert!(writer.run_cluster_task_once().await.unwrap());
        let done = writer.get_task_cluster(&task.id).await.unwrap().unwrap();
        assert_eq!(done.status, PluginTaskStatus::Done, "{done:?}");
        writer.reconcile_from_cluster_once().await.unwrap();
    };
    let mut service = manifest(id);
    install(&service).await;
    let mut consumer = manifest(client);
    consumer.dependencies =
        serde_json::from_value(json!([{"target":id,"optional":false}])).unwrap();
    install(&consumer).await;
    let kernel = writer.kernel();
    let old = kernel.execution_activation(id).unwrap();
    let downstream = kernel.execution_activation(client).unwrap();
    let admitted = kernel
        .events()
        .bind_execution(kernel.scope(), &PrincipalContext::local_desktop())
        .unwrap();
    service.name = "Renamed provider".into();
    service.version = "1.0.1".into();
    install(&service).await;
    assert_ne!(kernel.execution_activation(id).unwrap(), old);
    assert_eq!(kernel.execution_activation(client), Some(downstream));
    assert_eq!(
        admitted
            .run(async { kernel.execution_activation(id) })
            .await,
        Some(old)
    );
    drop(admitted);
    assert!(!kernel.has_retired_executions(id));
}

#[tokio::test]
async fn desired_revision_never_advances_for_an_unsatisfied_release() {
    let tmp = tempfile::tempdir().unwrap();
    let (writer, key, _) = signed_writer(tmp.path()).await;
    let install = async |id: &str, version: &str, deps: serde_json::Value| {
        let manifest: PluginManifestV2 = serde_json::from_value(json!({
            "schema_version":"2.1","id":id,"name":"Dependency test","version":version,
            "runtime":{"kind":"declarative","parallel":true},
            "assets":{"ui_dir":"ui"}, "dependencies":deps
        }))
        .unwrap();
        let archive = sign_test_manifest(tmp.path(), &manifest, version, &key);
        let task = writer
            .enqueue_install_cluster(
                install_req(archive.display().to_string()),
                crate::ClusterInstallOptions::default(),
            )
            .await
            .unwrap();
        assert!(writer.run_cluster_task_once().await.unwrap());
        writer.get_task_cluster(&task.id).await.unwrap().unwrap()
    };
    let need = json!([{"target":"test.provider","optional":false,"version_range":"^1.0.0"}]);
    let before = writer.cluster_load_snapshot().await.unwrap();
    let result = install("test.consumer", "1.0.0", need.clone()).await;
    assert_eq!(result.status, PluginTaskStatus::Failed, "{result:?}");
    assert_eq!(writer.cluster_load_snapshot().await.unwrap(), before);
    for (id, deps) in [("test.provider", json!([])), ("test.consumer", need)] {
        let result = install(id, "1.0.0", deps).await;
        assert_eq!(result.status, PluginTaskStatus::Done, "{result:?}");
    }
    let before = writer.cluster_load_snapshot().await.unwrap();
    for (id, deps) in [
        (
            "test.consumer",
            json!([{"target":"test.absent","optional":false}]),
        ),
        ("test.provider", json!([])),
    ] {
        let result = install(id, "2.0.0", deps).await;
        assert_eq!(result.status, PluginTaskStatus::Failed, "{result:?}");
        assert_eq!(writer.cluster_load_snapshot().await.unwrap(), before);
        assert_eq!(
            writer.kernel().active_manifest(id).unwrap().version,
            "1.0.0"
        );
    }
}
