//! Targeted regression tests for Review Fix Round 1/5 — Part 1 (C3, C4, I2, I3).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agistack_runtime::{
    HostKernel, PluginFactory, PluginManifestV2, PluginRuntimeKind, RuntimeResult, ScopedHostApi,
    ScopedSecretPort, ZeroPrivilegePlugin,
};
use async_trait::async_trait;
use serde_json::json;

use super::test_support::MockStateStore;
use super::test_support_mocks::{
    build_signed_declarative_agipkg, install_req, make_cluster_manager, DummyPtc,
    InMemKvAndSecrets, MockBlobStore, MockSyncBroker,
};
use crate::agipkg;
use crate::cluster_backend::*;
use crate::manager::{PluginManager, PluginRowChange, PluginRowOp};
use crate::ClusterInstallOptions;

pub(super) struct NativeRowPlugin;

#[async_trait]
impl ZeroPrivilegePlugin for NativeRowPlugin {
    fn manifest(&self) -> PluginManifestV2 {
        PluginManifestV2::new(
            "native.row",
            "Native Row",
            "1.0.0",
            PluginRuntimeKind::NativeModule,
        )
    }

    async fn activate(&self, _host: &ScopedHostApi) -> RuntimeResult<()> {
        Ok(())
    }
}

pub(super) struct NativeRowFactory;

impl PluginFactory for NativeRowFactory {
    fn manifest(&self) -> PluginManifestV2 {
        NativeRowPlugin.manifest()
    }

    fn build(&self) -> Arc<dyn ZeroPrivilegePlugin> {
        Arc::new(NativeRowPlugin)
    }
}

pub(super) fn build_multi_instance_agipkg(
    dir: &Path,
    plugin_id: &str,
    version: &str,
    key_path: &Path,
) -> PathBuf {
    let stage = dir.join(format!("multi-{plugin_id}-{version}"));
    std::fs::create_dir_all(stage.join("ui")).unwrap();
    let mut manifest = PluginManifestV2::new(
        plugin_id,
        plugin_id,
        version,
        PluginRuntimeKind::Declarative,
    );
    manifest.schema_version = "2.1".into();
    manifest.multi_instance = true;
    manifest.assets.ui_dir = Some("ui".into());
    manifest.settings.defaults = json!({"greeting": "hello"});
    manifest.settings.secret_fields = vec!["api_token".into()];
    manifest.settings.schema = Some(json!({
        "type": "object",
        "properties": {
            "greeting": { "type": "string" },
            "api_token": { "type": "string", "secret": true }
        }
    }));
    std::fs::write(
        stage.join("agistack-plugin.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    std::fs::write(stage.join("ui/index.html"), "<html>multi</html>").unwrap();
    let archive = dir.join(format!("{plugin_id}-{version}.agipkg"));
    agipkg::pack(&stage, &archive).unwrap();
    agipkg::sign(&archive, key_path).unwrap();
    archive
}

pub(super) struct ProfileManagerParams<'a> {
    pub(super) profile_name: &'a str,
    pub(super) data_dir: &'a Path,
    pub(super) replica_id: &'a str,
    pub(super) state: Arc<MockStateStore>,
    pub(super) blobs: Arc<MockBlobStore>,
    pub(super) broker: Arc<dyn PluginSyncHintBroker>,
    pub(super) shared_kv: Arc<InMemKvAndSecrets>,
    pub(super) config: ClusterSyncConfig,
    pub(super) on_network_policy_hint: Option<NetworkPolicyHintCallback>,
}

pub(super) fn make_profile_manager(p: ProfileManagerParams<'_>) -> Arc<PluginManager> {
    let kernel = HostKernel::new(p.replica_id);
    kernel.attach_storage_port(p.shared_kv.clone());
    kernel.attach_secret_port(p.shared_kv);
    let pm = PluginManager::new(p.profile_name, p.data_dir, kernel, Arc::new(DummyPtc));
    pm.attach_cluster_backend(ClusterPluginBackend {
        state: p.state,
        blobs: p.blobs,
        broker: p.broker,
        project_id: "proj-test".into(),
        replica_id: p.replica_id.into(),
        boot_id: format!("boot-{}", p.replica_id),
        s3_key_prefix: None,
        config: p.config,
        on_network_policy_hint: p.on_network_policy_hint,
    });
    pm
}

#[tokio::test]
async fn c3_security_first_revocation_unloads_multi_instance_fiber_and_disabled_rows_when_s3_fails()
{
    let tmp = tempfile::tempdir().unwrap();
    let key_path = tmp.path().join("pub.key");
    let key_id = agipkg::keygen(&key_path).unwrap();
    let pub_b64 = std::fs::read_to_string(tmp.path().join("pub.pub")).unwrap();
    let pkg = build_multi_instance_agipkg(tmp.path(), "test.multi", "1.0.0", &key_path);

    let state = MockStateStore::new("proj-test", "cloud");
    let blobs = Arc::new(MockBlobStore::default());
    let broker = MockSyncBroker::new();
    let shared_kv = Arc::new(InMemKvAndSecrets::default());

    let pod_a = make_cluster_manager(
        &tmp.path().join("pod-a"),
        "pod-a",
        state.clone(),
        blobs.clone(),
        broker.clone(),
        shared_kv.clone(),
    );
    let pod_b = make_cluster_manager(
        &tmp.path().join("pod-b"),
        "pod-b",
        state.clone(),
        blobs,
        broker,
        shared_kv,
    );
    pod_a.register_native_plugin(Arc::new(NativeRowFactory));
    pod_b.register_native_plugin(Arc::new(NativeRowFactory));

    pod_a
        .add_trusted_publisher_cluster(&pub_b64, Some("Multi Pub".into()))
        .await
        .unwrap();
    pod_a
        .enqueue_install_cluster(
            install_req(pkg.display().to_string()),
            ClusterInstallOptions::default(),
        )
        .await
        .unwrap();
    assert!(pod_a.run_cluster_task_once().await.unwrap());

    let (_, rev) = pod_a.list_plugins_versioned().await.unwrap();
    pod_a
        .apply_profile_patch_at_revision(
            vec![
                PluginRowChange {
                    op: PluginRowOp::Insert,
                    row_id: "test.multi-inst-1".into(),
                    plugin_id: Some("test.multi".into()),
                    enabled: Some(true),
                    ..Default::default()
                },
                PluginRowChange {
                    op: PluginRowOp::Insert,
                    row_id: "test.multi-inst-2".into(),
                    plugin_id: Some("test.multi".into()),
                    enabled: Some(true),
                    ..Default::default()
                },
            ],
            rev,
        )
        .await
        .unwrap();
    state.set_row_enabled("native.row", "native.row", ClusterRowSource::Native, true);

    pod_b.reconcile_from_cluster_once().await.unwrap();
    assert!(pod_b.runtime().plugin_registry().is_active("native.row"));
    assert!(pod_b
        .runtime()
        .plugin_registry()
        .is_active("test.multi-inst-1"));
    assert!(pod_b
        .runtime()
        .plugin_registry()
        .is_active("test.multi-inst-2"));

    // Inject an unreachable S3 package so Step 2 of reconciliation ALWAYS fails.
    state.insert_unreachable_package("test.s3_broken");

    // 1. Disable native.row and test.multi-inst-2 while S3 is failing -> BOTH unload in Step 1!
    state.set_row_enabled("native.row", "native.row", ClusterRowSource::Native, false);
    state.set_row_enabled(
        "test.multi-inst-2",
        "test.multi",
        ClusterRowSource::Installed,
        false,
    );
    assert!(pod_b.reconcile_from_cluster_once().await.is_err());
    assert!(
        !pod_b.runtime().plugin_registry().is_active("native.row"),
        "disabled native row must unload in security-first pass even when S3 fails"
    );
    assert!(
        !pod_b
            .runtime()
            .plugin_registry()
            .is_active("test.multi-inst-2"),
        "disabled multi-instance row must unload in security-first pass even when S3 fails"
    );
    assert!(pod_b
        .runtime()
        .plugin_registry()
        .is_active("test.multi-inst-1"));

    // 2. Revoke publisher while S3 is failing -> remaining multi-instance fiber (`row_id != plugin_id`) MUST unload!
    state.remove_trusted_publisher(&key_id);
    assert!(pod_b.reconcile_from_cluster_once().await.is_err());
    assert!(
        !pod_b
            .runtime()
            .plugin_registry()
            .is_active("test.multi-inst-1"),
        "multi-instance fiber must unload immediately on publisher revocation even when S3 fails"
    );
}

#[tokio::test]
async fn c4_uninstall_isolates_unscoped_config_secrets_across_profiles_until_last_profile() {
    let tmp = tempfile::tempdir().unwrap();
    let key_path = tmp.path().join("pub.key");
    let _key_id = agipkg::keygen(&key_path).unwrap();
    let pub_b64 = std::fs::read_to_string(tmp.path().join("pub.pub")).unwrap();
    // Note: `api_token` has NO `x-secret-scope` in manifest schema!
    let pkg = build_signed_declarative_agipkg(
        tmp.path(),
        "test.unscoped",
        "1.0.0",
        "<html>v1</html>",
        &key_path,
    );

    let state_a = MockStateStore::new("proj-test", "profile-a");
    let state_b = MockStateStore::new("proj-test", "profile-b");
    let blobs = Arc::new(MockBlobStore::default());
    let broker = MockSyncBroker::new();
    let shared_kv = Arc::new(InMemKvAndSecrets::default());

    let pod_a = make_profile_manager(ProfileManagerParams {
        profile_name: "profile-a",
        data_dir: &tmp.path().join("prof-a"),
        replica_id: "pod-a",
        state: state_a.clone(),
        blobs: blobs.clone(),
        broker: broker.clone(),
        shared_kv: shared_kv.clone(),
        config: ClusterSyncConfig::default(),
        on_network_policy_hint: None,
    });
    let pod_b = make_profile_manager(ProfileManagerParams {
        profile_name: "profile-b",
        data_dir: &tmp.path().join("prof-b"),
        replica_id: "pod-b",
        state: state_b.clone(),
        blobs,
        broker,
        shared_kv: shared_kv.clone(),
        config: ClusterSyncConfig::default(),
        on_network_policy_hint: None,
    });

    for pod in [&pod_a, &pod_b] {
        pod.add_trusted_publisher_cluster(&pub_b64, None)
            .await
            .unwrap();
        pod.enqueue_install_cluster(
            install_req(pkg.display().to_string()),
            ClusterInstallOptions::default(),
        )
        .await
        .unwrap();
        assert!(pod.run_cluster_task_once().await.unwrap());
    }

    let (_, rev_a) = pod_a.list_plugins_versioned().await.unwrap();
    pod_a
        .update_plugin_config_at_revision(
            "test.unscoped",
            json!({"greeting": "a", "api_token": "secret-profile-a"}),
            Some(1),
            Some(rev_a),
        )
        .await
        .unwrap();
    let (_, rev_b) = pod_b.list_plugins_versioned().await.unwrap();
    pod_b
        .update_plugin_config_at_revision(
            "test.unscoped",
            json!({"greeting": "b", "api_token": "secret-profile-b"}),
            Some(1),
            Some(rev_b),
        )
        .await
        .unwrap();

    // Seed a legacy unscoped Vault secret and a shared plugin secret.
    shared_kv
        .set_secret(
            "default",
            "test.unscoped",
            "__host_cfg__.api_token",
            "legacy",
        )
        .await
        .unwrap();
    shared_kv
        .set_secret("default", "test.unscoped", "shared_sec", "keep-shared")
        .await
        .unwrap();

    // Both profiles hydrate their own isolated secret values.
    assert_eq!(
        pod_a
            .kernel()
            .context()
            .settings()
            .get_raw("plugin:test.unscoped")
            .unwrap()["api_token"],
        "secret-profile-a"
    );
    assert_eq!(
        pod_b
            .kernel()
            .context()
            .settings()
            .get_raw("plugin:test.unscoped")
            .unwrap()["api_token"],
        "secret-profile-b"
    );

    // Uninstall from profile-b while profile-a still references it (other_refs == 1).
    state_b.set_other_profile_refs("test.unscoped", 1);
    pod_b
        .enqueue_uninstall_cluster("test.unscoped", None)
        .await
        .unwrap();
    assert!(pod_b.run_cluster_task_once().await.unwrap());

    // Profile-a's scoped secret, legacy key, and shared secret MUST ALL remain intact!
    pod_a.reconcile_from_cluster_once().await.unwrap();
    let mut hydrated_a = json!({"greeting": "a"});
    let manifest_a = pod_a.manifest_for("test.unscoped").unwrap();
    pod_a
        .hydrate_config_secrets("test.unscoped", &manifest_a, &mut hydrated_a)
        .await;
    assert_eq!(hydrated_a["api_token"], "secret-profile-a");
    assert_eq!(
        shared_kv
            .get_secret("default", "test.unscoped", "__host_cfg__.api_token")
            .await
            .unwrap(),
        Some("legacy".into())
    );
    assert_eq!(
        shared_kv
            .get_secret("default", "test.unscoped", "shared_sec")
            .await
            .unwrap(),
        Some("keep-shared".into())
    );

    // Now uninstall from profile-a (last profile, other_refs == 0) -> ALL secrets purged cleanly!
    state_a.set_other_profile_refs("test.unscoped", 0);
    pod_a
        .enqueue_uninstall_cluster("test.unscoped", None)
        .await
        .unwrap();
    assert!(pod_a.run_cluster_task_once().await.unwrap());
    assert_eq!(
        shared_kv
            .get_secret("default", "test.unscoped", "__host_cfg__.api_token")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        shared_kv
            .get_secret("default", "test.unscoped", "shared_sec")
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn i2_multi_instance_row_uses_canonical_vault_resource_id_and_rolls_back_on_cas_conflict() {
    let tmp = tempfile::tempdir().unwrap();
    let key_path = tmp.path().join("pub.key");
    let _key_id = agipkg::keygen(&key_path).unwrap();
    let pub_b64 = std::fs::read_to_string(tmp.path().join("pub.pub")).unwrap();
    let pkg = build_multi_instance_agipkg(tmp.path(), "test.multi", "1.0.0", &key_path);

    let state = MockStateStore::new("proj-test", "cloud");
    let blobs = Arc::new(MockBlobStore::default());
    let broker = MockSyncBroker::new();
    let shared_kv = Arc::new(InMemKvAndSecrets::default());

    let pod_a = make_cluster_manager(
        &tmp.path().join("pod-a"),
        "pod-a",
        state.clone(),
        blobs.clone(),
        broker.clone(),
        shared_kv.clone(),
    );
    let pod_b = make_cluster_manager(
        &tmp.path().join("pod-b"),
        "pod-b",
        state,
        blobs,
        broker,
        shared_kv,
    );

    pod_a
        .add_trusted_publisher_cluster(&pub_b64, None)
        .await
        .unwrap();
    pod_a
        .enqueue_install_cluster(
            install_req(pkg.display().to_string()),
            ClusterInstallOptions::default(),
        )
        .await
        .unwrap();
    assert!(pod_a.run_cluster_task_once().await.unwrap());

    let (_, rev) = pod_a.list_plugins_versioned().await.unwrap();
    pod_a
        .apply_profile_patch_at_revision(
            vec![PluginRowChange {
                op: PluginRowOp::Insert,
                row_id: "test.multi-row1".into(),
                plugin_id: Some("test.multi".into()),
                enabled: Some(true),
                config: Some(json!({"greeting": "row1", "api_token": "row1-secret"})),
                ..Default::default()
            }],
            rev,
        )
        .await
        .unwrap();

    // Canonical Vault resource ID is `_row_<sha256>` (NOT raw `test.multi-row1`), and Pod B hydrates it!
    let canonical_rid = pod_a.resource_id("test.multi-row1").unwrap();
    assert!(canonical_rid.starts_with("_row_"), "got {canonical_rid}");
    pod_b.reconcile_from_cluster_once().await.unwrap();
    let live_b = pod_b
        .kernel()
        .context()
        .settings()
        .get_raw("plugin:test.multi-row1")
        .unwrap();
    assert_eq!(live_b["api_token"], "row1-secret");

    // Stale CAS update MUST roll back Vault secret (keep `row1-secret`, NOT `corrupted-secret`)!
    let (_, rev_now) = pod_a.list_plugins_versioned().await.unwrap();
    let err = pod_a
        .update_plugin_config_at_revision(
            "test.multi-row1",
            json!({"greeting": "stale", "api_token": "corrupted-secret"}),
            Some(1),
            Some(rev_now - 1),
        )
        .await
        .unwrap_err();
    assert_eq!(err, ERR_REVISION_CONFLICT);

    let mut check_cfg = json!({"greeting": "row1"});
    let m = pod_b.manifest_for("test.multi-row1").unwrap();
    pod_b
        .hydrate_config_secrets("test.multi-row1", &m, &mut check_cfg)
        .await;
    assert_eq!(check_cfg["api_token"], "row1-secret");

    // Stale CAS row Remove MUST NOT purge Vault secret prematurely!
    let rm_err = pod_a
        .remove_plugin_row_at_revision("test.multi-row1", rev_now - 1)
        .await
        .unwrap_err();
    assert_eq!(rm_err, ERR_REVISION_CONFLICT);
    let mut check_after_rm = json!({"greeting": "row1"});
    pod_b
        .hydrate_config_secrets("test.multi-row1", &m, &mut check_after_rm)
        .await;
    assert_eq!(check_after_rm["api_token"], "row1-secret");
}

#[tokio::test]
async fn i3_failed_bootstrap_marks_degraded_and_retry_recovers_to_synced() {
    let tmp = tempfile::tempdir().unwrap();
    let seed_dir = tmp.path().join("seed");
    std::fs::create_dir_all(&seed_dir).unwrap();
    let key_path = tmp.path().join("pub.key");
    let key_id = agipkg::keygen(&key_path).unwrap();
    let pub_b64 = std::fs::read_to_string(tmp.path().join("pub.pub")).unwrap();

    let state = MockStateStore::new("proj-test", "cloud");
    let blobs = Arc::new(MockBlobStore::default());
    let broker = MockSyncBroker::new();
    let shared_kv = Arc::new(InMemKvAndSecrets::default());
    let pod = make_cluster_manager(
        &tmp.path().join("pod"),
        "pod-a",
        state.clone(),
        blobs,
        broker,
        shared_kv,
    );
    *pod.seed_plugins_dir.write().unwrap() = Some(seed_dir.clone());
    *pod.cluster_runtime()
        .unwrap()
        .boot_default_plugins
        .write()
        .unwrap() = vec!["test.boot".into()];

    // Attempt 1: seed dir is empty -> bootstrap FAILS!
    pod.enqueue_cluster_bootstrap_task(&["test.boot".into()])
        .await
        .unwrap();
    assert!(pod.run_cluster_task_once().await.unwrap());

    let head_failed = state.get_head().await.unwrap().unwrap();
    assert_eq!(head_failed.desired_revision, 0);
    assert_eq!(head_failed.bootstrap_status, ClusterBootstrapStatus::Failed);

    assert!(pod.reconcile_from_cluster_once().await.is_err());
    let r_deg = pod.cluster_readiness().unwrap();
    assert!(!r_deg.boot_synced);
    assert!(r_deg.degraded);
    assert_eq!(r_deg.phase, ClusterSyncPhase::Degraded);

    // Now populate seed dir + trusted publisher and invoke `retry_bootstrap_cluster()`.
    state.seed_trusted_publisher(&key_id, &pub_b64);
    let _pkg = build_signed_declarative_agipkg(
        &seed_dir,
        "test.boot",
        "1.0.0",
        "<html>boot</html>",
        &key_path,
    );
    pod.retry_bootstrap_cluster().await.unwrap();
    assert!(pod.run_cluster_task_once().await.unwrap());

    let head_ok = state.get_head().await.unwrap().unwrap();
    assert_eq!(head_ok.desired_revision, 1);
    assert_eq!(head_ok.bootstrap_status, ClusterBootstrapStatus::Completed);

    let r_ok = pod.reconcile_from_cluster_once().await.unwrap();
    assert!(r_ok.boot_synced);
    assert!(!r_ok.degraded);
    assert_eq!(r_ok.phase, ClusterSyncPhase::Synced);
    assert_eq!(pod.manifest_for("test.boot").unwrap().version, "1.0.0");
}

#[tokio::test]
async fn i2a_and_i2b_insert_redacted_isolation_and_post_vault_write_cas_and_batch_rollback() {
    let tmp = tempfile::tempdir().unwrap();
    let key_path = tmp.path().join("pub.key");
    let _kid = agipkg::keygen(&key_path).unwrap();
    let pub_b64 = std::fs::read_to_string(tmp.path().join("pub.pub")).unwrap();
    let pkg = build_multi_instance_agipkg(tmp.path(), "test.multi", "1.0.0", &key_path);

    let state = MockStateStore::new("proj-test", "cloud");
    let blobs = Arc::new(MockBlobStore::default());
    let broker = MockSyncBroker::new();
    let shared_kv = Arc::new(InMemKvAndSecrets::default());
    let pod_a = make_cluster_manager(
        &tmp.path().join("pod-a"),
        "pod-a",
        state.clone(),
        blobs.clone(),
        broker.clone(),
        shared_kv.clone(),
    );
    let pod_b = make_cluster_manager(
        &tmp.path().join("pod-b"),
        "pod-b",
        state.clone(),
        blobs,
        broker,
        shared_kv,
    );

    pod_a
        .add_trusted_publisher_cluster(&pub_b64, None)
        .await
        .unwrap();
    pod_a
        .enqueue_install_cluster(
            install_req(pkg.display().to_string()),
            ClusterInstallOptions::default(),
        )
        .await
        .unwrap();
    assert!(pod_a.run_cluster_task_once().await.unwrap());

    // Configure primary instance `test.multi` with a live secret in SettingsStore + Vault.
    let (_, rev0) = pod_a.list_plugins_versioned().await.unwrap();
    pod_a
        .update_plugin_config_at_revision(
            "test.multi",
            json!({"greeting": "primary", "api_token": "primary-top-secret"}),
            Some(1),
            Some(rev0),
        )
        .await
        .unwrap();
    assert_eq!(
        pod_a
            .kernel()
            .context()
            .settings()
            .get_raw("plugin:test.multi")
            .unwrap()["api_token"],
        "primary-top-secret"
    );

    // [I2-A] Insert a brand-new row with `api_token: "[REDACTED]"` while primary instance is active:
    // MUST NOT copy `primary-top-secret` into the new row's `_row_<sha256>` Vault slot!
    let (_, rev1) = pod_a.list_plugins_versioned().await.unwrap();
    pod_a
        .apply_profile_patch_at_revision(
            vec![PluginRowChange {
                op: PluginRowOp::Insert,
                row_id: "test.multi-fresh".into(),
                plugin_id: Some("test.multi".into()),
                enabled: Some(true),
                config: Some(json!({"greeting": "fresh", "api_token": "[REDACTED]"})),
                ..Default::default()
            }],
            rev1,
        )
        .await
        .unwrap();
    pod_b.reconcile_from_cluster_once().await.unwrap();
    let fresh_live = pod_b
        .kernel()
        .context()
        .settings()
        .get_raw("plugin:test.multi-fresh")
        .unwrap();
    assert_ne!(
        fresh_live.get("api_token").and_then(|v| v.as_str()),
        Some("primary-top-secret"),
        "new row Insert with [REDACTED] must never inherit primary instance's secret"
    );

    // Seed an explicit secret on `test.multi-fresh` for I2-B rollback assertions.
    let (_, rev2) = pod_a.list_plugins_versioned().await.unwrap();
    pod_a
        .update_plugin_config_at_revision(
            "test.multi-fresh",
            json!({"greeting": "fresh", "api_token": "orig-row-secret"}),
            Some(1),
            Some(rev2),
        )
        .await
        .unwrap();

    // [I2-B (1)] Mid-batch error on change #2 (`plugin_id: None` AND missing package) AFTER
    // change #1 wrote to Vault MUST restore change #1's prior Vault secret!
    let (_, rev3) = pod_a.list_plugins_versioned().await.unwrap();
    for bad_second in [
        PluginRowChange {
            op: PluginRowOp::Insert,
            row_id: "test.multi-bad-none".into(),
            plugin_id: None,
            ..Default::default()
        },
        PluginRowChange {
            op: PluginRowOp::Insert,
            row_id: "test.multi-bad-missing".into(),
            plugin_id: Some("no.such.plugin".into()),
            ..Default::default()
        },
    ] {
        let err = pod_a
            .apply_profile_patch_at_revision(
                vec![
                    PluginRowChange {
                        op: PluginRowOp::Patch,
                        row_id: "test.multi-fresh".into(),
                        config: Some(json!({"greeting": "mut", "api_token": "leaked-batch-sec"})),
                        ..Default::default()
                    },
                    bad_second,
                ],
                rev3,
            )
            .await
            .unwrap_err();
        assert!(!err.is_empty());
        let mut hydrated = json!({"greeting": "fresh"});
        let m = pod_a.manifest_for("test.multi-fresh").unwrap();
        pod_a
            .hydrate_config_secrets("test.multi-fresh", &m, &mut hydrated)
            .await;
        assert_eq!(
            hydrated["api_token"], "orig-row-secret",
            "mid-batch error must restore earlier row's Vault secret"
        );
    }

    // [I2-B (2)] Real post-Vault-write PG CAS `RevisionConflict` (snapshot revision matches
    // pre-check, Vault writes happen, then concurrent writer wins PG CAS) MUST restore Vault!
    state.set_force_commit_conflict_once(true);
    let cas_err = pod_a
        .update_plugin_config_at_revision(
            "test.multi-fresh",
            json!({"greeting": "raced", "api_token": "raced-corrupted-secret"}),
            Some(2),
            Some(rev3),
        )
        .await
        .unwrap_err();
    assert_eq!(cas_err, ERR_REVISION_CONFLICT);
    let mut after_cas = json!({"greeting": "fresh"});
    let m = pod_a.manifest_for("test.multi-fresh").unwrap();
    pod_a
        .hydrate_config_secrets("test.multi-fresh", &m, &mut after_cas)
        .await;
    assert_eq!(
        after_cas["api_token"], "orig-row-secret",
        "post-Vault-write PG RevisionConflict must roll back Vault secret cleanly"
    );

    // Also verify post-Vault-write PG `RevisionConflict` on `apply_profile_patch_at_revision`.
    state.set_force_commit_conflict_once(true);
    let batch_cas_err = pod_a
        .apply_profile_patch_at_revision(
            vec![PluginRowChange {
                op: PluginRowOp::Patch,
                row_id: "test.multi-fresh".into(),
                config: Some(json!({"greeting": "raced2", "api_token": "raced-batch-secret"})),
                ..Default::default()
            }],
            rev3,
        )
        .await
        .unwrap_err();
    assert_eq!(batch_cas_err, ERR_REVISION_CONFLICT);
    let mut after_batch_cas = json!({"greeting": "fresh"});
    pod_a
        .hydrate_config_secrets("test.multi-fresh", &m, &mut after_batch_cas)
        .await;
    assert_eq!(after_batch_cas["api_token"], "orig-row-secret");
}
