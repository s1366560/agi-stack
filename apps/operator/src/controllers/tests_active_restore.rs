//! Reconciler tests for dedicated non-suspended restore mutex `active_restore_owner`,
//! post-restore Deployment rolling restart verification, and fail-locked recovery.

use k8s_openapi::api::apps::v1::DeploymentStatus;

use crate::backup_exec::TerminationSummary;
use crate::crd::{
    AgiStackBackupStatus, BackupPhase, ClusterPhase, MaintenanceSpec, RestorePhase, UpgradePhase,
};

use super::fake_k8s::FakeK8sApiPort;
use super::tests::{
    boot_ready_cluster, sample_backup_cr, sample_backup_dest, sample_cluster, sample_restore_cr,
    t0, TEST_CLUSTER, TEST_NS,
};
use super::{reconcile_cluster, reconcile_restore, ControllerConfig, ReconcileDecision};

const RESTORE_ROLLOUT_ANNOTATION: &str = "agistack.io/restore-rollout";

fn seed_backup(api: &FakeK8sApiPort, name: &str) {
    let mut bk = sample_backup_cr(name, false);
    bk.spec.destination = Some(sample_backup_dest());
    bk.status = Some(AgiStackBackupStatus {
        phase: BackupPhase::Succeeded,
        resolved_destination: Some(sample_backup_dest()),
        manifest_key: Some(format!("nightly/{name}/manifest.json")),
        ..Default::default()
    });
    api.put_backup(bk);
}

fn term_json(op: &str, ok: bool, validate_only: bool, msg: &str) -> String {
    TerminationSummary {
        operation: op.to_string(),
        ok,
        backup_id: Some("bk-live".to_string()),
        manifest_key: Some("nightly/bk-live/manifest.json".to_string()),
        postgres_dump_sha256: Some("a".repeat(64)),
        postgres_dump_bytes: Some(2048),
        s3_object_count: Some(2),
        s3_purged_count: Some(0),
        vault_key_fingerprint: Some("b".repeat(64)),
        cluster_image: Some("ghcr.io/s1366560/agistack-host:v1.0.0".to_string()),
        validate_only: Some(validate_only),
        message: Some(msg.to_string()),
    }
    .to_compact_json()
    .expect("compact json")
}

fn dep_pod_annotation(api: &FakeK8sApiPort, key: &str) -> Option<String> {
    api.deployment(TEST_NS, TEST_CLUSTER)?
        .spec?
        .template
        .metadata?
        .annotations?
        .get(key)
        .cloned()
}

fn dep_host_image(api: &FakeK8sApiPort) -> Option<String> {
    api.deployment(TEST_NS, TEST_CLUSTER)?
        .spec?
        .template
        .spec?
        .containers
        .first()?
        .image
        .clone()
}

#[tokio::test]
async fn non_suspended_restore_mutex_blocks_upgrades_and_concurrent_restores_and_waits_for_rollout()
{
    let api = FakeK8sApiPort::new();
    let cfg = ControllerConfig::default();
    let now = t0();
    let clock = || now;

    boot_ready_cluster(&api, sample_cluster("v1.0.0"), now).await;
    seed_backup(&api, "bk-live");

    let mut rs = sample_restore_cr("rs-live", "bk-live");
    rs.spec.suspend_cluster_during_restore = false;
    api.put_restore(rs);

    // 1. Pending -> Validating (does not acquire active_restore_owner yet).
    let r = api.restore(TEST_NS, "rs-live").unwrap();
    reconcile_restore(&r, &api, &cfg, &clock).await.unwrap();
    let st = api.cluster(TEST_NS, TEST_CLUSTER).status.unwrap();
    assert_eq!(st.maintenance_owner, None);
    assert_eq!(st.active_restore_owner, None);

    // 2. Validation succeeds -> acquires active_restore_owner (NOT maintenance_owner) and enters Restoring.
    let val_job = api
        .restore(TEST_NS, "rs-live")
        .unwrap()
        .status
        .unwrap()
        .validation_job_name
        .unwrap();
    api.mark_job_succeeded(
        TEST_NS,
        &val_job,
        Some(term_json("restore-validate", true, true, "ok")),
    );
    let r = api.restore(TEST_NS, "rs-live").unwrap();
    reconcile_restore(&r, &api, &cfg, &clock).await.unwrap();
    assert_eq!(
        api.restore(TEST_NS, "rs-live")
            .unwrap()
            .status
            .unwrap()
            .phase,
        RestorePhase::Restoring
    );
    let st = api.cluster(TEST_NS, TEST_CLUSTER).status.unwrap();
    assert_eq!(st.maintenance_owner, None);
    assert_eq!(st.active_restore_owner.as_deref(), Some("rs-live"));

    // 3. Reconciling cluster while active_restore_owner is set MUST NOT scale to 0,
    // MUST keep HPA, and MUST block starting an upgrade even if spec.image changes!
    api.update_cluster_spec(TEST_NS, TEST_CLUSTER, |c| {
        c.spec.image.tag = "v2.0.0".to_string();
    });
    let jobs_before = api.all_jobs(TEST_NS).len();
    let c = api.cluster(TEST_NS, TEST_CLUSTER);
    reconcile_cluster(&c, &api, &cfg, &clock).await.unwrap();
    let st = api.cluster(TEST_NS, TEST_CLUSTER).status.unwrap();
    assert_eq!(st.phase, ClusterPhase::Ready);
    assert_eq!(st.upgrade_phase, UpgradePhase::Idle);
    assert_eq!(api.all_jobs(TEST_NS).len(), jobs_before);
    assert!(api.hpa(TEST_NS, TEST_CLUSTER).is_some());
    assert_eq!(
        api.deployment(TEST_NS, TEST_CLUSTER)
            .unwrap()
            .spec
            .unwrap()
            .replicas,
        Some(2)
    );
    assert_eq!(
        dep_host_image(&api).as_deref(),
        Some("ghcr.io/s1366560/agistack-host:v1.0.0"),
        "held image must not roll out while active_restore_owner blocks upgrade"
    );
    assert_eq!(
        dep_pod_annotation(&api, RESTORE_ROLLOUT_ANNOTATION),
        None,
        "must not roll Deployment before data restore and migration finish"
    );

    // 4. A concurrent restore MUST queue in Pending while rs-live holds active_restore_owner.
    let mut rs2 = sample_restore_cr("rs-concurrent", "bk-live");
    rs2.spec.suspend_cluster_during_restore = false;
    api.put_restore(rs2);
    let r2 = api.restore(TEST_NS, "rs-concurrent").unwrap();
    reconcile_restore(&r2, &api, &cfg, &clock).await.unwrap();
    let st2 = api
        .restore(TEST_NS, "rs-concurrent")
        .unwrap()
        .status
        .unwrap();
    assert_eq!(st2.phase, RestorePhase::Pending);
    assert_eq!(st2.validation_job_name, None);
    assert!(st2
        .conditions
        .iter()
        .any(|c| c.reason == "WaitingForActiveRestore"));

    // 5. Complete Restore Job + PostRestoreMigrate -> enters Verifying and requests Deployment rollout.
    let restore_job = api
        .restore(TEST_NS, "rs-live")
        .unwrap()
        .status
        .unwrap()
        .restore_job_name
        .unwrap();
    api.mark_job_succeeded(
        TEST_NS,
        &restore_job,
        Some(term_json("restore", true, false, "ok")),
    );
    let r = api.restore(TEST_NS, "rs-live").unwrap();
    reconcile_restore(&r, &api, &cfg, &clock).await.unwrap();
    let mig_job = api
        .restore(TEST_NS, "rs-live")
        .unwrap()
        .status
        .unwrap()
        .migration_job_name
        .unwrap();
    api.mark_job_succeeded(TEST_NS, &mig_job, None);
    let r = api.restore(TEST_NS, "rs-live").unwrap();
    reconcile_restore(&r, &api, &cfg, &clock).await.unwrap();
    assert_eq!(
        api.restore(TEST_NS, "rs-live")
            .unwrap()
            .status
            .unwrap()
            .phase,
        RestorePhase::Verifying
    );
    assert_eq!(
        api.cluster(TEST_NS, TEST_CLUSTER)
            .status
            .unwrap()
            .active_restore_owner
            .as_deref(),
        Some("rs-live"),
        "active_restore_owner must stay held until Deployment rollout completes"
    );

    // 6. Before cluster reconciles the rollout annotation, restore MUST stay Verifying.
    let r = api.restore(TEST_NS, "rs-live").unwrap();
    reconcile_restore(&r, &api, &cfg, &clock).await.unwrap();
    assert_eq!(
        api.restore(TEST_NS, "rs-live")
            .unwrap()
            .status
            .unwrap()
            .phase,
        RestorePhase::Verifying
    );

    // 7. Cluster reconciles -> stamps agistack.io/restore-rollout on Deployment pod template!
    let prev_gen = api
        .deployment(TEST_NS, TEST_CLUSTER)
        .unwrap()
        .metadata
        .generation
        .unwrap();
    let c = api.cluster(TEST_NS, TEST_CLUSTER);
    reconcile_cluster(&c, &api, &cfg, &clock).await.unwrap();
    assert_eq!(
        dep_pod_annotation(&api, RESTORE_ROLLOUT_ANNOTATION).as_deref(),
        Some("rs-live")
    );
    let next_gen = api
        .deployment(TEST_NS, TEST_CLUSTER)
        .unwrap()
        .metadata
        .generation
        .unwrap();
    assert!(
        next_gen > prev_gen,
        "stamping restore-rollout annotation must bump Deployment generation"
    );

    // 8. Stale observedGeneration or in-progress rollout MUST keep restore in Verifying.
    api.set_deployment_raw_status(
        TEST_NS,
        TEST_CLUSTER,
        DeploymentStatus {
            observed_generation: Some(prev_gen),
            replicas: Some(2),
            updated_replicas: Some(2),
            ready_replicas: Some(2),
            available_replicas: Some(2),
            unavailable_replicas: Some(0),
            ..Default::default()
        },
    );
    let r = api.restore(TEST_NS, "rs-live").unwrap();
    reconcile_restore(&r, &api, &cfg, &clock).await.unwrap();
    assert_eq!(
        api.restore(TEST_NS, "rs-live")
            .unwrap()
            .status
            .unwrap()
            .phase,
        RestorePhase::Verifying
    );

    api.set_deployment_raw_status(
        TEST_NS,
        TEST_CLUSTER,
        DeploymentStatus {
            observed_generation: Some(next_gen),
            replicas: Some(3),
            updated_replicas: Some(1),
            ready_replicas: Some(2),
            available_replicas: Some(2),
            unavailable_replicas: Some(1),
            ..Default::default()
        },
    );
    let r = api.restore(TEST_NS, "rs-live").unwrap();
    reconcile_restore(&r, &api, &cfg, &clock).await.unwrap();
    assert_eq!(
        api.restore(TEST_NS, "rs-live")
            .unwrap()
            .status
            .unwrap()
            .phase,
        RestorePhase::Verifying
    );

    // 9. Rollout completes -> clears active_restore_owner and transitions to Succeeded!
    api.set_deployment_status(TEST_NS, TEST_CLUSTER, 2, 2, 2);
    let r = api.restore(TEST_NS, "rs-live").unwrap();
    let dec = reconcile_restore(&r, &api, &cfg, &clock).await.unwrap();
    assert_eq!(dec, ReconcileDecision::AwaitChange);
    assert_eq!(
        api.restore(TEST_NS, "rs-live")
            .unwrap()
            .status
            .unwrap()
            .phase,
        RestorePhase::Succeeded
    );
    assert_eq!(
        api.cluster(TEST_NS, TEST_CLUSTER)
            .status
            .unwrap()
            .active_restore_owner,
        None
    );

    // 10. Pending upgrade can now start cleanly while preserving the rollout annotation.
    let c = api.cluster(TEST_NS, TEST_CLUSTER);
    reconcile_cluster(&c, &api, &cfg, &clock).await.unwrap();
    assert_eq!(
        api.cluster(TEST_NS, TEST_CLUSTER)
            .status
            .unwrap()
            .upgrade_phase,
        UpgradePhase::Migrating
    );
    assert_eq!(
        dep_pod_annotation(&api, RESTORE_ROLLOUT_ANNOTATION).as_deref(),
        Some("rs-live")
    );
}

#[tokio::test]
async fn non_suspended_restore_failure_stays_fail_locked_until_preempted_or_force_resume_token() {
    let api = FakeK8sApiPort::new();
    let cfg = ControllerConfig::default();
    let now = t0();
    let clock = || now;

    boot_ready_cluster(&api, sample_cluster("v1.0.0"), now).await;
    seed_backup(&api, "bk-live");

    let mut rs = sample_restore_cr("rs-live-fail", "bk-live");
    rs.spec.suspend_cluster_during_restore = false;
    api.put_restore(rs);

    // Drive into Restoring -> acquires active_restore_owner.
    let r = api.restore(TEST_NS, "rs-live-fail").unwrap();
    reconcile_restore(&r, &api, &cfg, &clock).await.unwrap();
    let val_job = api
        .restore(TEST_NS, "rs-live-fail")
        .unwrap()
        .status
        .unwrap()
        .validation_job_name
        .unwrap();
    api.mark_job_succeeded(
        TEST_NS,
        &val_job,
        Some(term_json("restore-validate", true, true, "ok")),
    );
    let r = api.restore(TEST_NS, "rs-live-fail").unwrap();
    reconcile_restore(&r, &api, &cfg, &clock).await.unwrap();
    let restore_job = api
        .restore(TEST_NS, "rs-live-fail")
        .unwrap()
        .status
        .unwrap()
        .restore_job_name
        .unwrap();
    assert_eq!(
        api.cluster(TEST_NS, TEST_CLUSTER)
            .status
            .unwrap()
            .active_restore_owner
            .as_deref(),
        Some("rs-live-fail")
    );

    // Premature forceResumeToken while active MUST be blocked and consumed.
    api.update_cluster_spec(TEST_NS, TEST_CLUSTER, |c| {
        c.spec.maintenance = Some(MaintenanceSpec {
            paused: false,
            force_resume_token: Some("premature-live-tok".to_string()),
        });
    });
    let c = api.cluster(TEST_NS, TEST_CLUSTER);
    reconcile_cluster(&c, &api, &cfg, &clock).await.unwrap();
    let st = api.cluster(TEST_NS, TEST_CLUSTER).status.unwrap();
    assert_eq!(st.active_restore_owner.as_deref(), Some("rs-live-fail"));
    assert_eq!(
        st.acknowledged_resume_token.as_deref(),
        Some("premature-live-tok")
    );

    // Mid-restore Job fails -> active_restore_owner stays Fail-Locked even if CR is deleted!
    api.mark_job_failed(
        TEST_NS,
        &restore_job,
        "pg_restore aborted",
        Some(term_json("restore", false, false, "pg_restore failed")),
    );
    let r = api.restore(TEST_NS, "rs-live-fail").unwrap();
    reconcile_restore(&r, &api, &cfg, &clock).await.unwrap();
    assert_eq!(
        api.restore(TEST_NS, "rs-live-fail")
            .unwrap()
            .status
            .unwrap()
            .phase,
        RestorePhase::Failed
    );
    api.delete_restore(TEST_NS, "rs-live-fail");

    api.update_cluster_spec(TEST_NS, TEST_CLUSTER, |c| {
        c.spec.image.tag = "v2.0.0".to_string();
    });
    let c = api.cluster(TEST_NS, TEST_CLUSTER);
    reconcile_cluster(&c, &api, &cfg, &clock).await.unwrap();
    let st = api.cluster(TEST_NS, TEST_CLUSTER).status.unwrap();
    assert_eq!(st.active_restore_owner.as_deref(), Some("rs-live-fail"));
    assert_eq!(st.upgrade_phase, UpgradePhase::Idle);
    assert_eq!(st.maintenance_owner, None);

    // Recovery Path A: Newer restore can preempt failed active_restore_owner!
    let mut rs_retry = sample_restore_cr("rs-live-retry", "bk-live");
    rs_retry.spec.suspend_cluster_during_restore = false;
    api.put_restore(rs_retry);
    let r2 = api.restore(TEST_NS, "rs-live-retry").unwrap();
    reconcile_restore(&r2, &api, &cfg, &clock).await.unwrap();
    assert_eq!(
        api.cluster(TEST_NS, TEST_CLUSTER)
            .status
            .unwrap()
            .active_restore_owner
            .as_deref(),
        Some("rs-live-retry")
    );
    let val2 = api
        .restore(TEST_NS, "rs-live-retry")
        .unwrap()
        .status
        .unwrap()
        .validation_job_name
        .unwrap();
    api.mark_job_failed(TEST_NS, &val2, "bad checksum", None);
    let r2 = api.restore(TEST_NS, "rs-live-retry").unwrap();
    reconcile_restore(&r2, &api, &cfg, &clock).await.unwrap();
    assert_eq!(
        api.restore(TEST_NS, "rs-live-retry")
            .unwrap()
            .status
            .unwrap()
            .phase,
        RestorePhase::Failed
    );

    // Recovery Path B: Operator sets a fresh forceResumeToken -> clears active_restore_owner!
    api.update_cluster_spec(TEST_NS, TEST_CLUSTER, |c| {
        c.spec.maintenance = Some(MaintenanceSpec {
            paused: false,
            force_resume_token: Some("repair-live-2026".to_string()),
        });
    });
    let c = api.cluster(TEST_NS, TEST_CLUSTER);
    reconcile_cluster(&c, &api, &cfg, &clock).await.unwrap();
    let st = api.cluster(TEST_NS, TEST_CLUSTER).status.unwrap();
    assert_eq!(st.active_restore_owner, None);
    assert_eq!(
        st.acknowledged_resume_token.as_deref(),
        Some("repair-live-2026")
    );
    assert_eq!(
        st.upgrade_phase,
        UpgradePhase::Migrating,
        "clearing fail-locked active_restore_owner unblocks pending upgrade"
    );
}

#[tokio::test]
async fn clearing_pg_project_id_invalidates_prior_restore_validation_job() {
    let api = FakeK8sApiPort::new();
    let cfg = ControllerConfig::default();
    let now = t0();
    let clock = || now;

    let mut cluster = sample_cluster("v1.0.0");
    cluster.spec.storage.postgres.project_id = Some("tenant-a".into());
    boot_ready_cluster(&api, cluster, now).await;
    seed_backup(&api, "bk-proj-val");
    api.put_restore(sample_restore_cr("rs-proj-val", "bk-proj-val"));

    let r = api.restore(TEST_NS, "rs-proj-val").unwrap();
    reconcile_restore(&r, &api, &cfg, &clock).await.unwrap();
    let r = api.restore(TEST_NS, "rs-proj-val").unwrap();
    assert_eq!(r.status.as_ref().unwrap().phase, RestorePhase::Validating);
    let val_job = r
        .status
        .as_ref()
        .unwrap()
        .validation_job_name
        .clone()
        .expect("validation job");
    api.mark_job_succeeded(
        TEST_NS,
        &val_job,
        Some(term_json("restore-validate", true, true, "ok")),
    );

    // Clearing projectId (Some("tenant-a") -> None) removes AGISTACK_PG_PROJECT_ID from the
    // expected Job env; validation_matches must detect the leftover env var and reject the stale Job.
    api.update_cluster_spec(TEST_NS, TEST_CLUSTER, |c| {
        c.spec.storage.postgres.project_id = None;
    });
    let r = api.restore(TEST_NS, "rs-proj-val").unwrap();
    reconcile_restore(&r, &api, &cfg, &clock).await.unwrap();
    let r = api.restore(TEST_NS, "rs-proj-val").unwrap();
    assert_eq!(
        r.status.as_ref().unwrap().phase,
        RestorePhase::Failed,
        "clearing spec.storage.postgres.projectId must invalidate the prior validation Job"
    );
    assert!(r
        .status
        .as_ref()
        .unwrap()
        .conditions
        .iter()
        .any(|c| c.reason == "RestoreValidationChanged"));
}
