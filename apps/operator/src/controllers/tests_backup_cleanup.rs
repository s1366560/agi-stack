//! Tests for P0-O1 / Engineering Call #3: workload-namespace `cleanup-exec` Job deletion
//! without operator `secrets: get`, active backup Job wait, `NoSuchBucket`, missing-Secret
//! `CreateContainerConfigError` finalizer unlock, and `agistack.io/force-finalize=true`.

use k8s_openapi::api::core::v1::{
    ContainerState, ContainerStateWaiting, ContainerStatus, Pod, PodStatus,
};
use kube::ResourceExt;

use crate::backup_exec::TerminationSummary;
use crate::builders::{
    ENV_BACKUP_S3_ACCESS_KEY, ENV_BACKUP_S3_BUCKET, ENV_BACKUP_S3_ENSURE_BUCKET,
    ENV_BACKUP_S3_SECRET_KEY, NON_ROOT_UID,
};
use crate::crd::{BackupPhase, BACKUP_CLEANUP_FINALIZER};

use super::fake_k8s::FakeK8sApiPort;
use super::tests::{boot_ready_cluster, sample_backup_cr, sample_cluster, t0, TEST_NS};
use super::{reconcile_backup, ControllerConfig, ReconcileDecision};

fn job_env_value(job: &k8s_openapi::api::batch::v1::Job, name: &str) -> Option<String> {
    job.spec
        .as_ref()?
        .template
        .spec
        .as_ref()?
        .containers
        .first()?
        .env
        .as_ref()?
        .iter()
        .find(|e| e.name == name)
        .and_then(|e| e.value.clone())
}

fn job_env_secret_name(job: &k8s_openapi::api::batch::v1::Job, name: &str) -> Option<String> {
    job.spec
        .as_ref()?
        .template
        .spec
        .as_ref()?
        .containers
        .first()?
        .env
        .as_ref()?
        .iter()
        .find(|e| e.name == name)
        .and_then(|e| e.value_from.as_ref())
        .and_then(|vf| vf.secret_key_ref.as_ref())
        .map(|s| s.name.clone())
}

fn missing_secret_pod(secret_name: &str) -> Pod {
    Pod {
        status: Some(PodStatus {
            container_statuses: Some(vec![ContainerStatus {
                name: "cleanup".to_string(),
                state: Some(ContainerState {
                    waiting: Some(ContainerStateWaiting {
                        reason: Some("CreateContainerConfigError".to_string()),
                        message: Some(format!("secret \"{secret_name}\" not found")),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[tokio::test]
async fn backup_deletion_waits_for_active_backup_job_then_runs_hardened_cleanup_job() {
    let api = FakeK8sApiPort::new();
    let cfg = ControllerConfig::default();
    let now = t0();
    let clock = || now;
    boot_ready_cluster(&api, sample_cluster("v1.0.0"), now).await;

    // 1. Start backup Job and mark it active (`active = 1`).
    let bk = api.put_backup(sample_backup_cr("bk-active", true));
    reconcile_backup(&bk, &api, &cfg, &clock)
        .await
        .expect("start backup job");
    let bk = api.backup(TEST_NS, "bk-active").unwrap();
    let backup_job_name = bk.status.as_ref().unwrap().job_name.clone().unwrap();
    api.mark_job_active(TEST_NS, &backup_job_name, 1);

    // 2. Request deletion while backup Job is still active -> MUST requeue without creating cleanup Job!
    api.mark_backup_deleting(TEST_NS, "bk-active", now);
    let bk = api.backup(TEST_NS, "bk-active").unwrap();
    let dec = reconcile_backup(&bk, &api, &cfg, &clock)
        .await
        .expect("requeue while backup job active");
    assert!(matches!(dec, ReconcileDecision::RequeueAfter(_)));
    let bk = api
        .backup(TEST_NS, "bk-active")
        .expect("finalizer retained");
    assert!(
        bk.status.as_ref().unwrap().cleanup_job_name.is_none(),
        "must not start cleanup job while backup job is active"
    );
    assert_eq!(api.all_jobs(TEST_NS).len(), 2, "only migrate + backup jobs");

    // 3. Backup Job finishes -> deletion now spawns a hardened workload-namespace cleanup-exec Job.
    api.mark_job_succeeded(TEST_NS, &backup_job_name, None);
    let dec = reconcile_backup(&bk, &api, &cfg, &clock)
        .await
        .expect("create cleanup job");
    assert!(matches!(dec, ReconcileDecision::RequeueAfter(_)));

    let bk = api.backup(TEST_NS, "bk-active").expect("still finalizing");
    let cleanup_job_name = bk
        .status
        .as_ref()
        .and_then(|s| s.cleanup_job_name.clone())
        .expect("status.cleanupJobName must be recorded");
    let cleanup_job = api
        .job(TEST_NS, &cleanup_job_name)
        .expect("cleanup job created");
    let labels = cleanup_job.metadata.labels.as_ref().unwrap();
    assert_eq!(
        labels
            .get("app.kubernetes.io/component")
            .map(String::as_str),
        Some("cleanup")
    );
    let pod_spec = cleanup_job
        .spec
        .as_ref()
        .unwrap()
        .template
        .spec
        .as_ref()
        .unwrap();
    assert_eq!(
        pod_spec.security_context.as_ref().unwrap().run_as_user,
        Some(NON_ROOT_UID)
    );
    let container = &pod_spec.containers[0];
    assert_eq!(
        container.args.as_deref(),
        Some(&["cleanup-exec".to_string()][..])
    );
    assert_eq!(
        job_env_value(&cleanup_job, "AGISTACK_CLEANUP_PREFIX").as_deref(),
        Some("nightly/bk-active")
    );
    assert_eq!(
        job_env_value(&cleanup_job, ENV_BACKUP_S3_BUCKET).as_deref(),
        Some("agistack-backups")
    );
    assert_eq!(
        job_env_value(&cleanup_job, ENV_BACKUP_S3_ENSURE_BUCKET).as_deref(),
        Some("false")
    );
    assert_eq!(
        job_env_secret_name(&cleanup_job, ENV_BACKUP_S3_ACCESS_KEY).as_deref(),
        Some("backup-s3-creds")
    );
    assert_eq!(
        job_env_secret_name(&cleanup_job, ENV_BACKUP_S3_SECRET_KEY).as_deref(),
        Some("backup-s3-creds")
    );
    assert_eq!(cleanup_job.spec.as_ref().unwrap().backoff_limit, Some(0));

    // 4. Cleanup Job succeeds -> finalizer released and RemoteCleanupSucceeded emitted.
    let term = TerminationSummary {
        operation: "cleanup".into(),
        ok: true,
        backup_id: Some("bk-active".into()),
        manifest_key: None,
        postgres_dump_sha256: None,
        postgres_dump_bytes: None,
        s3_object_count: None,
        s3_purged_count: Some(5),
        vault_key_fingerprint: None,
        cluster_image: None,
        validate_only: None,
        message: Some("deleted 5 remote S3 object(s)".into()),
    }
    .to_compact_json()
    .unwrap();
    api.mark_job_succeeded(TEST_NS, &cleanup_job_name, Some(term));
    let dec = reconcile_backup(&bk, &api, &cfg, &clock)
        .await
        .expect("cleanup job succeeded");
    assert_eq!(dec, ReconcileDecision::AwaitChange);
    assert!(api.backup(TEST_NS, "bk-active").is_none());
    assert!(api
        .events()
        .iter()
        .any(|e| e.event.reason == "RemoteCleanupSucceeded"));
}

#[tokio::test]
async fn backup_deletion_handles_missing_secret_no_such_bucket_and_force_finalize() {
    let api = FakeK8sApiPort::new();
    let cfg = ControllerConfig::default();
    let now = t0();
    let clock = || now;
    boot_ready_cluster(&api, sample_cluster("v1.0.0"), now).await;

    // Case A: Cleanup Job Pod stuck in CreateContainerConfigError (missing Secret) unlocks finalizer.
    let bk_a = api.put_backup(sample_backup_cr("bk-missing-secret", true));
    reconcile_backup(&bk_a, &api, &cfg, &clock).await.unwrap();
    let bk_a = api.backup(TEST_NS, "bk-missing-secret").unwrap();
    api.mark_job_succeeded(
        TEST_NS,
        bk_a.status.as_ref().unwrap().job_name.as_deref().unwrap(),
        None,
    );
    reconcile_backup(&bk_a, &api, &cfg, &clock).await.unwrap();

    api.mark_backup_deleting(TEST_NS, "bk-missing-secret", now);
    let bk_a = api.backup(TEST_NS, "bk-missing-secret").unwrap();
    reconcile_backup(&bk_a, &api, &cfg, &clock).await.unwrap();
    let bk_a = api.backup(TEST_NS, "bk-missing-secret").unwrap();
    let cleanup_a = bk_a
        .status
        .as_ref()
        .unwrap()
        .cleanup_job_name
        .clone()
        .expect("cleanup job created for bk-missing-secret");
    api.set_job_pods(TEST_NS, &cleanup_a, vec![missing_secret_pod("bk-s3")]);

    let dec = reconcile_backup(&bk_a, &api, &cfg, &clock)
        .await
        .expect("missing secret unlocks finalizer");
    assert_eq!(dec, ReconcileDecision::AwaitChange);
    assert!(api.backup(TEST_NS, "bk-missing-secret").is_none());
    assert!(api
        .events()
        .iter()
        .any(|e| e.event.reason == "RemoteCleanupSkippedMissingSecret"));

    // Case B: Cleanup Job fails with non-bucket error -> retains finalizer; force-finalize annotation unlocks it.
    let bk_b = api.put_backup(sample_backup_cr("bk-force-fin", true));
    reconcile_backup(&bk_b, &api, &cfg, &clock).await.unwrap();
    let bk_b = api.backup(TEST_NS, "bk-force-fin").unwrap();
    api.mark_job_succeeded(
        TEST_NS,
        bk_b.status.as_ref().unwrap().job_name.as_deref().unwrap(),
        None,
    );
    reconcile_backup(&bk_b, &api, &cfg, &clock).await.unwrap();
    api.mark_backup_deleting(TEST_NS, "bk-force-fin", now);
    let bk_b = api.backup(TEST_NS, "bk-force-fin").unwrap();
    reconcile_backup(&bk_b, &api, &cfg, &clock).await.unwrap();
    let bk_b = api.backup(TEST_NS, "bk-force-fin").unwrap();
    let cleanup_b = bk_b
        .status
        .as_ref()
        .unwrap()
        .cleanup_job_name
        .clone()
        .expect("cleanup job created for bk-force-fin");
    api.mark_job_failed(
        TEST_NS,
        &cleanup_b,
        "BackoffLimitExceeded",
        Some(
            r#"{"operation":"cleanup","ok":false,"message":"AccessDenied deleting objects"}"#
                .into(),
        ),
    );
    let err = reconcile_backup(&bk_b, &api, &cfg, &clock)
        .await
        .expect_err("non-bucket cleanup failure must retain finalizer");
    assert!(err.to_string().contains("AccessDenied"));
    assert!(api
        .backup(TEST_NS, "bk-force-fin")
        .unwrap()
        .metadata
        .finalizers
        .as_deref()
        .unwrap_or_default()
        .contains(&BACKUP_CLEANUP_FINALIZER.to_string()));

    // Annotate agistack.io/force-finalize=true -> immediately releases finalizer with Warning event!
    api.annotate_backup(
        TEST_NS,
        "bk-force-fin",
        "agistack.io/force-finalize",
        "true",
    );
    let bk_b = api.backup(TEST_NS, "bk-force-fin").unwrap();
    let dec = reconcile_backup(&bk_b, &api, &cfg, &clock)
        .await
        .expect("force-finalize releases finalizer");
    assert_eq!(dec, ReconcileDecision::AwaitChange);
    assert!(api.backup(TEST_NS, "bk-force-fin").is_none());
    assert!(api
        .events()
        .iter()
        .any(|e| e.event.reason == "RemoteCleanupSkippedForceFinalize"));

    // Case C: Cleanup Job fails with NoSuchBucket message -> releases finalizer cleanly.
    let bk_c = api.put_backup(sample_backup_cr("bk-no-bucket", true));
    reconcile_backup(&bk_c, &api, &cfg, &clock).await.unwrap();
    let bk_c = api.backup(TEST_NS, "bk-no-bucket").unwrap();
    assert_eq!(bk_c.status.as_ref().unwrap().phase, BackupPhase::Running);
    api.mark_job_succeeded(
        TEST_NS,
        bk_c.status.as_ref().unwrap().job_name.as_deref().unwrap(),
        None,
    );
    reconcile_backup(&bk_c, &api, &cfg, &clock).await.unwrap();
    api.mark_backup_deleting(TEST_NS, "bk-no-bucket", now);
    let bk_c = api.backup(TEST_NS, "bk-no-bucket").unwrap();
    reconcile_backup(&bk_c, &api, &cfg, &clock).await.unwrap();
    let bk_c = api.backup(TEST_NS, "bk-no-bucket").unwrap();
    let cleanup_c = bk_c
        .status
        .as_ref()
        .unwrap()
        .cleanup_job_name
        .clone()
        .expect("cleanup job created for bk-no-bucket");
    api.mark_job_failed(
        TEST_NS,
        &cleanup_c,
        "BackoffLimitExceeded",
        Some(r#"{"operation":"cleanup","ok":false,"message":"NoSuchBucket: bucket gone"}"#.into()),
    );
    let dec = reconcile_backup(&bk_c, &api, &cfg, &clock)
        .await
        .expect("NoSuchBucket releases finalizer cleanly");
    assert_eq!(dec, ReconcileDecision::AwaitChange);
    assert!(api.backup(TEST_NS, "bk-no-bucket").is_none());
    assert!(bk_c.name_any() == "bk-no-bucket");
}

#[tokio::test]
async fn backup_deletion_delays_cleanup_while_backup_job_has_none_status_until_terminal_or_force_finalize(
) {
    let api = FakeK8sApiPort::new();
    let cfg = ControllerConfig::default();
    let now = t0();
    let clock = || now;
    boot_ready_cluster(&api, sample_cluster("v1.0.0"), now).await;

    // 1. Start backup Job: newly created Job has status: None (pre-Pod startup window).
    let bk = api.put_backup(sample_backup_cr("bk-prepod", true));
    reconcile_backup(&bk, &api, &cfg, &clock)
        .await
        .expect("create backup job");
    let bk = api.backup(TEST_NS, "bk-prepod").unwrap();
    let backup_job_name = bk.status.as_ref().unwrap().job_name.clone().unwrap();
    assert!(
        api.job(TEST_NS, &backup_job_name).unwrap().status.is_none(),
        "freshly created backup Job starts with status: None"
    );

    // 2. Request deletion immediately before kube-controller-manager populates Job status ->
    // MUST requeue without launching cleanup-exec!
    api.mark_backup_deleting(TEST_NS, "bk-prepod", now);
    let bk = api.backup(TEST_NS, "bk-prepod").unwrap();
    let dec = reconcile_backup(&bk, &api, &cfg, &clock)
        .await
        .expect("requeue while backup Job status is None");
    assert!(matches!(dec, ReconcileDecision::RequeueAfter(_)));
    let bk = api
        .backup(TEST_NS, "bk-prepod")
        .expect("finalizer retained");
    assert!(
        bk.status.as_ref().unwrap().cleanup_job_name.is_none(),
        "must not start cleanup job while backup job is non-terminal (status: None)"
    );

    // 3. Even with status: Some(JobStatus { active: Some(0), .. }) (neither succeeded nor failed),
    // deletion MUST continue waiting.
    api.mark_job_active(TEST_NS, &backup_job_name, 0);
    let dec = reconcile_backup(&bk, &api, &cfg, &clock)
        .await
        .expect("requeue while backup Job active=0 and non-terminal");
    assert!(matches!(dec, ReconcileDecision::RequeueAfter(_)));
    assert!(api
        .backup(TEST_NS, "bk-prepod")
        .unwrap()
        .status
        .as_ref()
        .unwrap()
        .cleanup_job_name
        .is_none());

    // 4. Once backup Job reaches a terminal state (Failed), deletion now launches cleanup-exec.
    api.mark_job_failed(TEST_NS, &backup_job_name, "BackoffLimitExceeded", None);
    let bk = api.backup(TEST_NS, "bk-prepod").unwrap();
    let dec = reconcile_backup(&bk, &api, &cfg, &clock)
        .await
        .expect("launch cleanup job after backup Job becomes terminal");
    assert!(matches!(dec, ReconcileDecision::RequeueAfter(_)));
    assert!(api
        .backup(TEST_NS, "bk-prepod")
        .unwrap()
        .status
        .as_ref()
        .unwrap()
        .cleanup_job_name
        .is_some());

    // 5. Force-finalize still breaks out immediately even if a backup Job is stuck in status: None.
    let bk2 = api.put_backup(sample_backup_cr("bk-prepod-force", true));
    reconcile_backup(&bk2, &api, &cfg, &clock).await.unwrap();
    api.mark_backup_deleting(TEST_NS, "bk-prepod-force", now);
    api.annotate_backup(
        TEST_NS,
        "bk-prepod-force",
        "agistack.io/force-finalize",
        "true",
    );
    let bk2 = api.backup(TEST_NS, "bk-prepod-force").unwrap();
    let dec = reconcile_backup(&bk2, &api, &cfg, &clock)
        .await
        .expect("force-finalize unlocks even when backup Job has status: None");
    assert_eq!(dec, ReconcileDecision::AwaitChange);
    assert!(api.backup(TEST_NS, "bk-prepod-force").is_none());
}
