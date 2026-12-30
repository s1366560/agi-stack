//! TDD regression tests for PR-2C controller fixes:
//! P1-O2, P1-O3, P2-1, P2-2, P2-3, P2-4, P2-10.

use std::collections::BTreeMap;

use chrono::{Duration as ChronoDuration, TimeZone, Utc};
use k8s_openapi::api::apps::v1::{DeploymentCondition, DeploymentStatus};
use k8s_openapi::api::core::v1::{
    ContainerState, ContainerStateTerminated, ContainerStateWaiting, ContainerStatus, Pod,
    PodStatus,
};
use kube::ResourceExt;

use crate::backup_exec::TerminationSummary;
use crate::builders::RESTORE_ROLLOUT_ANNOTATION;
use crate::controllers::fake_k8s::FakeK8sApiPort;
use crate::controllers::k8s_port::extract_job_termination_message;
use crate::controllers::tests::{
    sample_backup_cr, sample_backup_dest, sample_cluster, sample_restore_cr, t0, TEST_CLUSTER,
    TEST_NS,
};
use crate::controllers::{
    reconcile_backup, reconcile_cluster, reconcile_restore, ControllerConfig, ReconcileDecision,
    BACKUP_TRIGGER_LABEL, BACKUP_TRIGGER_SCHEDULED, CLUSTER_REF_LABEL,
};
use crate::crd::{
    AgiStackBackupStatus, AgiStackCluster, AgiStackRestoreStatus, BackupPhase, ClusterPhase,
    RestorePhase, UpgradePhase, BACKUP_CLEANUP_FINALIZER,
};

fn term_json(op: &str, ok: bool, validate_only: bool, msg: &str) -> String {
    serde_json::to_string(&TerminationSummary {
        operation: op.to_string(),
        ok,
        backup_id: Some("bk-pr2c".to_string()),
        manifest_key: Some("nightly/bk-pr2c/manifest.json".to_string()),
        postgres_dump_sha256: Some("a".repeat(64)),
        postgres_dump_bytes: Some(128),
        s3_object_count: Some(1),
        s3_purged_count: Some(0),
        vault_key_fingerprint: Some("b".repeat(64)),
        cluster_image: Some("ghcr.io/s1366560/agistack-host:v1.0.0".to_string()),
        validate_only: Some(validate_only),
        message: Some(msg.to_string()),
    })
    .unwrap()
}

async fn boot_ready_cluster(
    api: &FakeK8sApiPort,
    cluster: AgiStackCluster,
    now: chrono::DateTime<Utc>,
) {
    let cfg = ControllerConfig::default();
    let clock = || now;
    api.put_cluster(cluster);

    let c = api.cluster(TEST_NS, TEST_CLUSTER);
    reconcile_cluster(&c, api, &cfg, &clock).await.unwrap();
    if let Some(mig) = api
        .cluster(TEST_NS, TEST_CLUSTER)
        .status
        .as_ref()
        .and_then(|s| s.active_migration_job.clone())
    {
        api.mark_job_succeeded(TEST_NS, &mig, None);
        let c = api.cluster(TEST_NS, TEST_CLUSTER);
        reconcile_cluster(&c, api, &cfg, &clock).await.unwrap();
    }
    let c = api.cluster(TEST_NS, TEST_CLUSTER);
    reconcile_cluster(&c, api, &cfg, &clock).await.unwrap();
    api.set_deployment_status(TEST_NS, TEST_CLUSTER, 2, 2, 2);
    let c = api.cluster(TEST_NS, TEST_CLUSTER);
    reconcile_cluster(&c, api, &cfg, &clock).await.unwrap();
    assert_eq!(
        api.cluster(TEST_NS, TEST_CLUSTER).status.unwrap().phase,
        ClusterPhase::Ready
    );
}

fn seed_succeeded_backup(api: &FakeK8sApiPort, name: &str) {
    let mut bk = sample_backup_cr(name, false);
    bk.status = Some(AgiStackBackupStatus {
        phase: BackupPhase::Succeeded,
        manifest_key: Some(format!("nightly/{name}/manifest.json")),
        resolved_destination: Some(sample_backup_dest()),
        ..Default::default()
    });
    api.put_backup(bk);
}

#[tokio::test]
async fn verifying_ignores_stale_progress_deadline_when_observed_generation_lags() {
    let api = FakeK8sApiPort::new();
    let cfg = ControllerConfig::default();
    let now = t0();
    let clock = || now;

    let mut cluster = sample_cluster("v1.0.0");
    cluster.spec.upgrade.run_migration_job = false;
    boot_ready_cluster(&api, cluster, now).await;

    // Trigger upgrade to v2.0.0 -> applies Deployment (bumping generation) and enters Verifying.
    api.update_cluster_spec(TEST_NS, TEST_CLUSTER, |c| {
        c.spec.image.tag = "v2.0.0".to_string();
    });
    let c = api.cluster(TEST_NS, TEST_CLUSTER);
    reconcile_cluster(&c, &api, &cfg, &clock).await.unwrap();
    assert_eq!(
        api.cluster(TEST_NS, TEST_CLUSTER)
            .status
            .unwrap()
            .upgrade_phase,
        UpgradePhase::Verifying
    );

    // Simulate stale ProgressDeadlineExceeded condition from the previous Deployment generation!
    let dep_gen = api
        .deployment(TEST_NS, TEST_CLUSTER)
        .unwrap()
        .metadata
        .generation
        .unwrap();
    api.set_deployment_raw_status(
        TEST_NS,
        TEST_CLUSTER,
        DeploymentStatus {
            observed_generation: Some(dep_gen - 1),
            replicas: Some(2),
            updated_replicas: Some(0),
            ready_replicas: Some(2),
            available_replicas: Some(2),
            unavailable_replicas: Some(0),
            conditions: Some(vec![DeploymentCondition {
                type_: "Progressing".to_string(),
                status: "False".to_string(),
                reason: Some("ProgressDeadlineExceeded".to_string()),
                message: Some("Stale condition from previous generation".to_string()),
                ..Default::default()
            }]),
            ..Default::default()
        },
    );

    let c = api.cluster(TEST_NS, TEST_CLUSTER);
    let dec = reconcile_cluster(&c, &api, &cfg, &clock).await.unwrap();
    assert!(matches!(dec, ReconcileDecision::RequeueAfter(_)));
    assert_eq!(
        api.cluster(TEST_NS, TEST_CLUSTER)
            .status
            .unwrap()
            .upgrade_phase,
        UpgradePhase::Verifying,
        "stale ProgressDeadlineExceeded with lagging observedGeneration must NOT fail the new rollout"
    );

    // Once observedGeneration catches up with ProgressDeadlineExceeded, it MUST fail the rollout.
    api.set_deployment_observed_generation(TEST_NS, TEST_CLUSTER, dep_gen);
    let c = api.cluster(TEST_NS, TEST_CLUSTER);
    reconcile_cluster(&c, &api, &cfg, &clock).await.unwrap();
    assert_eq!(
        api.cluster(TEST_NS, TEST_CLUSTER)
            .status
            .unwrap()
            .upgrade_phase,
        UpgradePhase::Failed
    );
}

#[tokio::test]
async fn mid_upgrade_image_retarget_switches_immediately_without_waiting_deadline() {
    let api = FakeK8sApiPort::new();
    let cfg = ControllerConfig::default();
    let now = t0();
    let clock = || now;

    let mut cluster = sample_cluster("v1.0.0");
    cluster.spec.upgrade.run_migration_job = false;
    boot_ready_cluster(&api, cluster, now).await;

    // Start upgrade to broken image v2.0.0-bad -> enters Verifying with Deployment stuck.
    api.update_cluster_spec(TEST_NS, TEST_CLUSTER, |c| {
        c.spec.image.tag = "v2.0.0-bad".to_string();
    });
    let c = api.cluster(TEST_NS, TEST_CLUSTER);
    reconcile_cluster(&c, &api, &cfg, &clock).await.unwrap();
    assert_eq!(
        api.cluster(TEST_NS, TEST_CLUSTER)
            .status
            .unwrap()
            .upgrade_phase,
        UpgradePhase::Verifying
    );

    // Operator immediately fixes spec.image to v2.0.1 BEFORE the 600s deadline expires.
    api.update_cluster_spec(TEST_NS, TEST_CLUSTER, |c| {
        c.spec.image.tag = "v2.0.1".to_string();
    });
    let c = api.cluster(TEST_NS, TEST_CLUSTER);
    reconcile_cluster(&c, &api, &cfg, &clock).await.unwrap();

    let st = api.cluster(TEST_NS, TEST_CLUSTER).status.unwrap();
    assert_eq!(
        st.target_image.as_deref(),
        Some("ghcr.io/s1366560/agistack-host:v2.0.1")
    );
    let dep_img = api
        .deployment(TEST_NS, TEST_CLUSTER)
        .unwrap()
        .spec
        .unwrap()
        .template
        .spec
        .unwrap()
        .containers[0]
        .image
        .clone();
    assert_eq!(
        dep_img.as_deref(),
        Some("ghcr.io/s1366560/agistack-host:v2.0.1"),
        "Deployment must immediately retarget to fixed image without waiting 600s"
    );
    assert!(api
        .events()
        .iter()
        .any(|e| e.event.reason == "UpgradeRetargeted"));
}

#[tokio::test]
async fn failed_upgrade_updates_ready_condition_and_keeps_scheduled_backups_running() {
    let api = FakeK8sApiPort::new();
    let cfg = ControllerConfig::default();
    let now = t0();
    let clock_t0 = || now;

    let mut cluster = sample_cluster("v1.0.0");
    cluster.spec.upgrade.run_migration_job = false;
    cluster.spec.backup.as_mut().unwrap().schedule = Some("0 * * * *".to_string());
    boot_ready_cluster(&api, cluster, now).await;

    // Trigger an upgrade that fails deadline while previous healthy v1.0.0 replicas remain serving.
    api.update_cluster_spec(TEST_NS, TEST_CLUSTER, |c| {
        c.spec.image.tag = "v2.0.0-bad".to_string();
    });
    let c = api.cluster(TEST_NS, TEST_CLUSTER);
    reconcile_cluster(&c, &api, &cfg, &clock_t0).await.unwrap();
    let dep_gen = api
        .deployment(TEST_NS, TEST_CLUSTER)
        .unwrap()
        .metadata
        .generation
        .unwrap();
    api.set_deployment_raw_status(
        TEST_NS,
        TEST_CLUSTER,
        DeploymentStatus {
            observed_generation: Some(dep_gen),
            replicas: Some(2),
            updated_replicas: Some(1),
            ready_replicas: Some(2),
            available_replicas: Some(2),
            unavailable_replicas: Some(1),
            conditions: Some(vec![DeploymentCondition {
                type_: "Progressing".to_string(),
                status: "False".to_string(),
                reason: Some("ProgressDeadlineExceeded".to_string()),
                ..Default::default()
            }]),
            ..Default::default()
        },
    );
    let c = api.cluster(TEST_NS, TEST_CLUSTER);
    reconcile_cluster(&c, &api, &cfg, &clock_t0).await.unwrap();
    assert_eq!(
        api.cluster(TEST_NS, TEST_CLUSTER)
            .status
            .unwrap()
            .upgrade_phase,
        UpgradePhase::Failed
    );

    // Advance clock by 2 hours while still in UpgradePhase::Failed:
    // 1. CONDITION_READY reflects healthy serving pods (UpgradeFailedPreviousImageServing)
    // 2. Scheduled backup MUST STILL be created!
    let later = now + ChronoDuration::hours(2);
    let clock_later = || later;
    let c = api.cluster(TEST_NS, TEST_CLUSTER);
    let dec = reconcile_cluster(&c, &api, &cfg, &clock_later)
        .await
        .unwrap();
    assert!(
        matches!(dec, ReconcileDecision::RequeueAfter(_)),
        "scheduled backup cluster in Failed upgrade must keep requeuing for next backup slot"
    );
    let st = api.cluster(TEST_NS, TEST_CLUSTER).status.unwrap();
    let ready_cond = st
        .conditions
        .iter()
        .find(|cond| cond.type_ == "Ready")
        .expect("Ready condition present");
    assert_eq!(ready_cond.status, "True");
    assert_eq!(ready_cond.reason, "UpgradeFailedPreviousImageServing");
    assert!(
        !api.all_backups(TEST_NS).is_empty(),
        "failed upgrade must NOT halt scheduled backups"
    );

    // When ready_replicas drops below desired_replicas, Ready condition MUST flip to False.
    api.set_deployment_status(TEST_NS, TEST_CLUSTER, 2, 1, 1);
    let c = api.cluster(TEST_NS, TEST_CLUSTER);
    reconcile_cluster(&c, &api, &cfg, &clock_later)
        .await
        .unwrap();
    let st = api.cluster(TEST_NS, TEST_CLUSTER).status.unwrap();
    let ready_cond = st
        .conditions
        .iter()
        .find(|cond| cond.type_ == "Ready")
        .expect("Ready condition present");
    assert_eq!(ready_cond.status, "False");
    assert_eq!(ready_cond.reason, "UpgradeFailed");
}

#[tokio::test]
async fn backup_deletion_blocked_cleanup_pod_emits_guidance_event() {
    let api = FakeK8sApiPort::new();
    let cfg = ControllerConfig::default();
    let now = t0();
    let clock = || now;

    api.put_cluster(sample_cluster("v1.0.0"));
    let mut bk = sample_backup_cr("bk-blocked-img", true);
    bk.metadata.finalizers = Some(vec![BACKUP_CLEANUP_FINALIZER.to_string()]);
    bk.status = Some(AgiStackBackupStatus {
        phase: BackupPhase::Succeeded,
        manifest_key: Some("nightly/bk-blocked-img/manifest.json".to_string()),
        resolved_destination: Some(sample_backup_dest()),
        ..Default::default()
    });
    api.put_backup(bk);
    api.mark_backup_deleting(TEST_NS, "bk-blocked-img", now);

    // First reconcile spawns cleanup Job.
    let b = api.backup(TEST_NS, "bk-blocked-img").unwrap();
    reconcile_backup(&b, &api, &cfg, &clock).await.unwrap();
    let cleanup_job = api
        .all_jobs(TEST_NS)
        .into_iter()
        .find(|j| j.name_any().contains("cleanup"))
        .expect("cleanup job created");

    // Simulate Pod stuck in ImagePullBackOff (not a missing Secret).
    api.set_job_pods(
        TEST_NS,
        &cleanup_job.name_any(),
        vec![Pod {
            status: Some(PodStatus {
                container_statuses: Some(vec![ContainerStatus {
                    name: "cleanup".to_string(),
                    state: Some(ContainerState {
                        waiting: Some(ContainerStateWaiting {
                            reason: Some("ImagePullBackOff".to_string()),
                            message: Some("Back-off pulling image".to_string()),
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        }],
    );

    let b = api.backup(TEST_NS, "bk-blocked-img").unwrap();
    reconcile_backup(&b, &api, &cfg, &clock).await.unwrap();
    assert!(
        api.events()
            .iter()
            .any(|e| e.event.reason == "RemoteCleanupBlocked"
                && e.event.message.contains("force-finalize")),
        "blocked cleanup pod must emit actionable RemoteCleanupBlocked guidance event"
    );
}

#[tokio::test]
async fn scheduled_backup_sub_hourly_catchup_beyond_168_ticks_timezone_and_failed_pruning() {
    let api = FakeK8sApiPort::new();
    let cfg = ControllerConfig::default();
    let start = Utc.with_ymd_and_hms(2026, 12, 20, 0, 0, 0).unwrap();

    let mut cluster = sample_cluster("v1.0.0");
    cluster.spec.upgrade.run_migration_job = false;
    {
        let bk_cfg = cluster.spec.backup.as_mut().unwrap();
        bk_cfg.schedule = Some("*/15 * * * *".to_string());
        bk_cfg.failed_backups_history_limit = Some(2);
        bk_cfg.active_deadline_seconds = Some(1800);
        bk_cfg.time_zone = Some("America/New_York".to_string());
    }
    boot_ready_cluster(&api, cluster, start).await;

    // Seed 4 Failed owned scheduled backups to test failedBackupsHistoryLimit=2 pruning.
    for idx in 1..=4 {
        let mut failed_bk = sample_backup_cr(&format!("bk-failed-{idx}"), true);
        failed_bk.metadata.owner_references =
            crate::builders::controller_owner_refs(&api.cluster(TEST_NS, TEST_CLUSTER));
        failed_bk.metadata.labels = Some(BTreeMap::from([
            (
                BACKUP_TRIGGER_LABEL.to_string(),
                BACKUP_TRIGGER_SCHEDULED.to_string(),
            ),
            (CLUSTER_REF_LABEL.to_string(), TEST_CLUSTER.to_string()),
        ]));
        failed_bk.status = Some(AgiStackBackupStatus {
            phase: BackupPhase::Failed,
            completed_at: Some((start + ChronoDuration::hours(idx)).to_rfc3339()),
            ..Default::default()
        });
        api.put_backup(failed_bk);
    }

    // Jump 3 days + 47 minutes forward -> 3*96 + 3 = 291 ticks (> 168!).
    // Expected exact latest */15 slot is 2026-12-23 00:45:00 UTC (NOT truncated at +42h!).
    let now = Utc.with_ymd_and_hms(2026, 12, 23, 0, 47, 0).unwrap();
    let clock = || now;
    let c = api.cluster(TEST_NS, TEST_CLUSTER);
    reconcile_cluster(&c, &api, &cfg, &clock).await.unwrap();

    let backups = api.all_backups(TEST_NS);
    let created = backups
        .iter()
        .find(|b| b.name_any().starts_with("prod-agi-sched-"))
        .expect("scheduled backup created");
    assert_eq!(
        created.name_any(),
        "prod-agi-sched-202612230045",
        "catch-up across 291 15-minute ticks must select the exact latest slot without 168-tick truncation"
    );
    assert_eq!(
        created.spec.active_deadline_seconds, 1800,
        "scheduled backup must inherit spec.backup.activeDeadlineSeconds"
    );

    // Failed scheduled backups pruned oldest-first down to failedBackupsHistoryLimit=2!
    assert!(api.backup(TEST_NS, "bk-failed-1").is_none());
    assert!(api.backup(TEST_NS, "bk-failed-2").is_none());
    assert!(api.backup(TEST_NS, "bk-failed-3").is_some());
    assert!(api.backup(TEST_NS, "bk-failed-4").is_some());

    // Also verify IANA timeZone civil hour scheduling (America/New_York is UTC-5 in December:
    // 02:00 EST == 07:00 UTC).
    let api_tz = FakeK8sApiPort::new();
    let mut tz_cluster = sample_cluster("v1.0.0");
    tz_cluster.spec.upgrade.run_migration_job = false;
    {
        let bk_cfg = tz_cluster.spec.backup.as_mut().unwrap();
        bk_cfg.schedule = Some("0 2 * * *".to_string());
        bk_cfg.time_zone = Some("America/New_York".to_string());
    }
    let tz_boot = Utc.with_ymd_and_hms(2026, 12, 22, 1, 0, 0).unwrap();
    boot_ready_cluster(&api_tz, tz_cluster, tz_boot).await;

    // At 03:00 UTC (22:00 EST Dec 21): NOT due yet in America/New_York!
    let before_est_2am = Utc.with_ymd_and_hms(2026, 12, 22, 3, 0, 0).unwrap();
    let c_tz = api_tz.cluster(TEST_NS, TEST_CLUSTER);
    reconcile_cluster(&c_tz, &api_tz, &cfg, &|| before_est_2am)
        .await
        .unwrap();
    assert!(
        api_tz.all_backups(TEST_NS).is_empty(),
        "02:00 America/New_York must not fire at 03:00 UTC"
    );

    // At 07:05 UTC (02:05 EST Dec 22): due and fires for 07:00 UTC slot!
    let after_est_2am = Utc.with_ymd_and_hms(2026, 12, 22, 7, 5, 0).unwrap();
    let c_tz = api_tz.cluster(TEST_NS, TEST_CLUSTER);
    reconcile_cluster(&c_tz, &api_tz, &cfg, &|| after_est_2am)
        .await
        .unwrap();
    assert!(
        api_tz
            .all_backups(TEST_NS)
            .iter()
            .any(|b| b.name_any() == "prod-agi-sched-202612220700"),
        "02:00 America/New_York must fire at 07:00 UTC in EST"
    );
}

#[tokio::test]
async fn post_restore_migration_job_owned_by_restore_cr() {
    let api = FakeK8sApiPort::new();
    let cfg = ControllerConfig::default();
    let now = t0();
    let clock = || now;

    let mut cluster = sample_cluster("v1.0.0");
    cluster.spec.upgrade.run_migration_job = false;
    boot_ready_cluster(&api, cluster, now).await;
    seed_succeeded_backup(&api, "bk-owner");

    let mut rs = sample_restore_cr("rs-owner", "bk-owner");
    rs.spec.suspend_cluster_during_restore = false;
    rs.spec.run_post_restore_migration = true;
    api.put_restore(rs);

    // Pending -> Validating -> succeed validation -> Restoring
    let r = api.restore(TEST_NS, "rs-owner").unwrap();
    reconcile_restore(&r, &api, &cfg, &clock).await.unwrap();
    let val_job = api
        .restore(TEST_NS, "rs-owner")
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
    let r = api.restore(TEST_NS, "rs-owner").unwrap();
    reconcile_restore(&r, &api, &cfg, &clock).await.unwrap();
    let restore_job = api
        .restore(TEST_NS, "rs-owner")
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

    // Succeed restore -> creates PostRestoreMigrate Job!
    let r = api.restore(TEST_NS, "rs-owner").unwrap();
    reconcile_restore(&r, &api, &cfg, &clock).await.unwrap();
    let mig_name = api
        .restore(TEST_NS, "rs-owner")
        .unwrap()
        .status
        .unwrap()
        .migration_job_name
        .unwrap();
    let mig_job = api.job(TEST_NS, &mig_name).expect("migration job exists");
    let owners = mig_job.metadata.owner_references.expect("owner refs");
    assert_eq!(owners.len(), 1);
    assert_eq!(
        owners[0].kind, "AgiStackRestore",
        "post-restore migration Job must be owned by AgiStackRestore, not AgiStackCluster"
    );
    assert_eq!(owners[0].name, "rs-owner");
}

#[tokio::test]
async fn deleted_restoring_job_fails_restore_instead_of_auto_rerunning() {
    let api = FakeK8sApiPort::new();
    let cfg = ControllerConfig::default();
    let now = t0();
    let clock = || now;

    let mut cluster = sample_cluster("v1.0.0");
    cluster.spec.upgrade.run_migration_job = false;
    boot_ready_cluster(&api, cluster, now).await;
    seed_succeeded_backup(&api, "bk-del");

    let mut rs = sample_restore_cr("rs-del-job", "bk-del");
    rs.spec.suspend_cluster_during_restore = false;
    api.put_restore(rs);

    let r = api.restore(TEST_NS, "rs-del-job").unwrap();
    reconcile_restore(&r, &api, &cfg, &clock).await.unwrap();
    let val_job = api
        .restore(TEST_NS, "rs-del-job")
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
    let r = api.restore(TEST_NS, "rs-del-job").unwrap();
    reconcile_restore(&r, &api, &cfg, &clock).await.unwrap();
    let restore_job_name = api
        .restore(TEST_NS, "rs-del-job")
        .unwrap()
        .status
        .unwrap()
        .restore_job_name
        .unwrap();
    assert_eq!(
        api.restore(TEST_NS, "rs-del-job")
            .unwrap()
            .status
            .unwrap()
            .phase,
        RestorePhase::Restoring
    );

    // Manually delete the running restore Job mid-flight!
    api.remove_job(TEST_NS, &restore_job_name);
    let r = api.restore(TEST_NS, "rs-del-job").unwrap();
    let dec = reconcile_restore(&r, &api, &cfg, &clock).await.unwrap();
    assert_eq!(dec, ReconcileDecision::AwaitChange);

    let st = api.restore(TEST_NS, "rs-del-job").unwrap().status.unwrap();
    assert_eq!(
        st.phase,
        RestorePhase::Failed,
        "deleted Restoring Job must fail immediately instead of auto-rerunning"
    );
    assert!(
        api.job(TEST_NS, &restore_job_name).is_none(),
        "deleted Restoring Job must NOT be recreated"
    );
}

#[tokio::test]
async fn termination_message_matcher_ignores_istio_sidecar_and_validation_checks_source_s3() {
    // 1. Sidecar mesh container (`istio-proxy`) listed first MUST be ignored in favor of main container.
    let pods = vec![Pod {
        status: Some(PodStatus {
            container_statuses: Some(vec![
                ContainerStatus {
                    name: "istio-proxy".to_string(),
                    state: Some(ContainerState {
                        terminated: Some(ContainerStateTerminated {
                            message: Some("envoy shutdown".to_string()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                ContainerStatus {
                    name: "restore".to_string(),
                    state: Some(ContainerState {
                        terminated: Some(ContainerStateTerminated {
                            message: Some(r#"{"operation":"restore","ok":true}"#.to_string()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        }),
        ..Default::default()
    }];
    assert_eq!(
        extract_job_termination_message(&pods).as_deref(),
        Some(r#"{"operation":"restore","ok":true}"#)
    );

    // 2. Changing or removing target cluster AGISTACK_S3_* invalidates stale validation Job!
    let api = FakeK8sApiPort::new();
    let cfg = ControllerConfig::default();
    let now = t0();
    let clock = || now;

    let mut cluster = sample_cluster("v1.0.0");
    cluster.spec.upgrade.run_migration_job = false;
    boot_ready_cluster(&api, cluster, now).await;
    seed_succeeded_backup(&api, "bk-s3change");

    let rs = sample_restore_cr("rs-s3change", "bk-s3change");
    api.put_restore(rs);
    let r = api.restore(TEST_NS, "rs-s3change").unwrap();
    reconcile_restore(&r, &api, &cfg, &clock).await.unwrap();
    let val_job = api
        .restore(TEST_NS, "rs-s3change")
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

    // Remove target cluster's optional storage.s3.keyPrefix AFTER validation succeeded!
    api.update_cluster_spec(TEST_NS, TEST_CLUSTER, |c| {
        c.spec.storage.s3.key_prefix = None;
    });
    let r = api.restore(TEST_NS, "rs-s3change").unwrap();
    reconcile_restore(&r, &api, &cfg, &clock).await.unwrap();
    let st = api.restore(TEST_NS, "rs-s3change").unwrap().status.unwrap();
    assert_eq!(
        st.phase,
        RestorePhase::Failed,
        "removing target cluster AGISTACK_S3_KEY_PREFIX must invalidate stale validation Job"
    );
    assert!(st
        .conditions
        .iter()
        .any(|c| c.reason == "RestoreValidationChanged"));
}

#[tokio::test]
async fn non_suspended_restore_rollout_token_is_deterministic_on_status_retry() {
    let api = FakeK8sApiPort::new();
    let cfg = ControllerConfig::default();
    let now = t0();
    let clock = || now;

    let mut cluster = sample_cluster("v1.0.0");
    cluster.spec.upgrade.run_migration_job = false;
    boot_ready_cluster(&api, cluster, now).await;
    seed_succeeded_backup(&api, "bk-tok");

    let mut rs = sample_restore_cr("rs-tok", "bk-tok");
    rs.spec.suspend_cluster_during_restore = false;
    rs.spec.run_post_restore_migration = false;
    api.put_restore(rs);

    let r = api.restore(TEST_NS, "rs-tok").unwrap();
    reconcile_restore(&r, &api, &cfg, &clock).await.unwrap();
    let val_job = api
        .restore(TEST_NS, "rs-tok")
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
    let r = api.restore(TEST_NS, "rs-tok").unwrap();
    reconcile_restore(&r, &api, &cfg, &clock).await.unwrap();
    let restore_job = api
        .restore(TEST_NS, "rs-tok")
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

    // Simulate a previous attempt where cluster.status.last_restore_rollout was written to "rs-tok",
    // then restore.status update failed with 409 Conflict so reconcile_restoring retries!
    let mut c_st = api.cluster(TEST_NS, TEST_CLUSTER).status.unwrap();
    c_st.last_restore_rollout = Some("rs-tok".to_string());
    let mut c = api.cluster(TEST_NS, TEST_CLUSTER);
    c.status = Some(c_st);
    api.put_cluster(c);

    let mut r = api.restore(TEST_NS, "rs-tok").unwrap();
    r.status = Some(AgiStackRestoreStatus {
        phase: RestorePhase::Restoring,
        validation_job_name: Some(val_job),
        restore_job_name: Some(restore_job),
        ..Default::default()
    });
    api.put_restore(r);

    let r = api.restore(TEST_NS, "rs-tok").unwrap();
    reconcile_restore(&r, &api, &cfg, &clock).await.unwrap();

    let rollout_tok = api
        .cluster(TEST_NS, TEST_CLUSTER)
        .status
        .unwrap()
        .last_restore_rollout;
    assert_eq!(
        rollout_tok.as_deref(),
        Some("rs-tok"),
        "status-conflict retry must keep rollout token deterministic (no double rolling restart)"
    );
    let c = api.cluster(TEST_NS, TEST_CLUSTER);
    reconcile_cluster(&c, &api, &cfg, &clock).await.unwrap();
    let ann = api
        .deployment(TEST_NS, TEST_CLUSTER)
        .unwrap()
        .spec
        .unwrap()
        .template
        .metadata
        .unwrap()
        .annotations
        .unwrap()
        .get(RESTORE_ROLLOUT_ANNOTATION)
        .cloned();
    assert_eq!(ann.as_deref(), Some("rs-tok"));
}
