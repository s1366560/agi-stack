//! PR-3A TDD tests for `agistack-operator` domain metrics (OPS-1..OPS-3) and
//! watch-aware `/readyz` (P1-C4).

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::Utc;
use k8s_openapi::api::batch::v1::{Job, JobCondition, JobStatus};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use serde_json::Value;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use crate::controllers::fake_k8s::FakeK8sApiPort;
use crate::controllers::tests::{sample_backup_dest, sample_cluster};
use crate::controllers::{
    reconcile_backup, reconcile_cluster, reconcile_restore, ControllerConfig, K8sApiPort,
};
use crate::crd::{
    AgiStackBackup, AgiStackBackupSpec, AgiStackBackupStatus, AgiStackClusterStatus,
    AgiStackRestore, AgiStackRestoreSpec, AgiStackRestoreStatus, BackupPhase, ClusterPhase,
    RestorePhase, UpgradePhase,
};
use crate::metrics::{build_operator_http_router, ControllerKind, OperatorMetrics};
use crate::runtime::leader::{LeaseConfig, LeaseElector, LeaseError, LeasePort};

async fn read_body_string(resp: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), 128 * 1024)
        .await
        .expect("read body bytes");
    String::from_utf8(bytes.to_vec()).expect("utf-8 body")
}

struct FailingLeasePort;

#[async_trait::async_trait]
impl LeasePort for FailingLeasePort {
    async fn get_lease(
        &self,
        _ns: &str,
        _name: &str,
    ) -> Result<Option<k8s_openapi::api::coordination::v1::Lease>, LeaseError> {
        Err(LeaseError::Api("simulated apiserver timeout".into()))
    }

    async fn create_lease(
        &self,
        _ns: &str,
        _lease: &k8s_openapi::api::coordination::v1::Lease,
    ) -> Result<k8s_openapi::api::coordination::v1::Lease, LeaseError> {
        Err(LeaseError::Api("simulated create error".into()))
    }

    async fn replace_lease(
        &self,
        _ns: &str,
        _name: &str,
        _lease: &k8s_openapi::api::coordination::v1::Lease,
    ) -> Result<k8s_openapi::api::coordination::v1::Lease, LeaseError> {
        Err(LeaseError::Api("simulated replace error".into()))
    }
}

#[tokio::test]
async fn operator_domain_metrics_render_all_eight_metrics_and_deduplicate_terminals() {
    let metrics = Arc::new(OperatorMetrics::new());
    let app = build_operator_http_router(Arc::clone(&metrics));

    // 1. Reconcile duration histogram across controllers.
    metrics.record_reconcile_duration(ControllerKind::Cluster, Duration::from_millis(42));
    metrics.record_reconcile_duration(ControllerKind::Backup, Duration::from_millis(120));
    metrics.record_reconcile_duration(ControllerKind::Restore, Duration::from_millis(850));

    // 2. Backup terminal events deduplicate by UID/name; latest success updates timestamp & bytes.
    metrics.record_backup_terminal(
        "prod",
        "cluster-a",
        "bkp-uid-1",
        true,
        Some(1_735_000_000),
        Some(104_857_600),
    );
    // Repeated reconcile of same terminal backup MUST NOT double-count!
    metrics.record_backup_terminal(
        "prod",
        "cluster-a",
        "bkp-uid-1",
        true,
        Some(1_735_000_000),
        Some(104_857_600),
    );
    metrics.record_backup_terminal("prod", "cluster-a", "bkp-uid-2", false, None, None);
    metrics.record_backup_terminal("prod", "cluster-a", "bkp-uid-2", false, None, None);

    // 3. Restore terminal events deduplicate by UID/name.
    metrics.record_restore_terminal("prod", "cluster-a", "rst-uid-1", true);
    metrics.record_restore_terminal("prod", "cluster-a", "rst-uid-1", true);
    metrics.record_restore_terminal("prod", "cluster-a", "rst-uid-2", false);
    metrics.record_restore_terminal("prod", "cluster-a", "rst-uid-2", false);

    // 4. Cluster phase & maintenance lock (both maintenance_owner and active_restore_owner).
    let mut status = AgiStackClusterStatus {
        phase: ClusterPhase::Maintenance,
        maintenance_owner: Some("restore-1".into()),
        active_restore_owner: None,
        ..Default::default()
    };
    metrics.observe_cluster_status("prod", "cluster-a", &status);
    let text_maint = read_body_string(
        app.clone()
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert!(text_maint.contains(
        r#"agistack_cluster_maintenance_locked{namespace="prod",cluster="cluster-a"} 1"#
    ));
    assert!(text_maint.contains(
        r#"agistack_cluster_phase{namespace="prod",cluster="cluster-a",phase="Maintenance"} 1"#
    ));
    assert!(text_maint.contains(
        r#"agistack_cluster_phase{namespace="prod",cluster="cluster-a",phase="Ready"} 0"#
    ));

    // Engineering Call #4: active_restore_owner alone ALSO sets maintenance_locked = 1!
    status.phase = ClusterPhase::Ready;
    status.maintenance_owner = None;
    status.active_restore_owner = Some("restore-nonsuspended".into());
    metrics.observe_cluster_status("prod", "cluster-a", &status);
    let text_active_restore = read_body_string(
        app.clone()
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert!(text_active_restore.contains(
        r#"agistack_cluster_maintenance_locked{namespace="prod",cluster="cluster-a"} 1"#
    ));
    assert!(text_active_restore.contains(
        r#"agistack_cluster_phase{namespace="prod",cluster="cluster-a",phase="Ready"} 1"#
    ));
    assert!(text_active_restore.contains(
        r#"agistack_cluster_phase{namespace="prod",cluster="cluster-a",phase="Maintenance"} 0"#
    ));

    // Clearing both locks drops maintenance_locked to 0.
    status.active_restore_owner = None;
    metrics.observe_cluster_status("prod", "cluster-a", &status);
    metrics.record_lease_renew_error();
    metrics.record_lease_renew_error();

    let final_text = read_body_string(
        app.oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap(),
    )
    .await;
    for expected in [
        r#"agistack_operator_reconcile_duration_seconds_bucket{controller="cluster",le="0.05"} 1"#,
        r#"agistack_operator_reconcile_duration_seconds_count{controller="cluster"} 1"#,
        r#"agistack_operator_reconcile_duration_seconds_count{controller="backup"} 1"#,
        r#"agistack_operator_reconcile_duration_seconds_count{controller="restore"} 1"#,
        r#"agistack_backup_last_success_timestamp_seconds{namespace="prod",cluster="cluster-a"} 1735000000"#,
        r#"agistack_backups_total{namespace="prod",cluster="cluster-a",outcome="succeeded"} 1"#,
        r#"agistack_backups_total{namespace="prod",cluster="cluster-a",outcome="failed"} 1"#,
        r#"agistack_backup_postgres_dump_bytes{namespace="prod",cluster="cluster-a"} 104857600"#,
        r#"agistack_cluster_maintenance_locked{namespace="prod",cluster="cluster-a"} 0"#,
        r#"agistack_restores_total{namespace="prod",cluster="cluster-a",outcome="succeeded"} 1"#,
        r#"agistack_restores_total{namespace="prod",cluster="cluster-a",outcome="failed"} 1"#,
        "agistack_operator_lease_renew_errors_total 2\n",
    ] {
        assert!(
            final_text.contains(expected),
            "expected metric line `{expected}` in:\n{final_text}"
        );
    }
}

#[tokio::test]
async fn watch_errors_flip_readyz_to_503_and_watch_ok_recovers_to_200() {
    let metrics = Arc::new(OperatorMetrics::new());
    let app = build_operator_http_router(Arc::clone(&metrics));

    // Initially healthy -> 200 OK with watch_healthy=true.
    let resp0 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/readyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp0.status(), StatusCode::OK);
    let body0: Value = serde_json::from_str(&read_body_string(resp0).await).unwrap();
    assert_eq!(body0["ready"], true);
    assert_eq!(body0["watch_healthy"], true);

    // 2 consecutive errors stay below threshold (3).
    metrics.record_watch_error(ControllerKind::Cluster);
    metrics.record_watch_error(ControllerKind::Cluster);
    assert!(metrics.is_watch_healthy());
    assert!(metrics.is_ready());

    // 3rd consecutive watch error trips readiness to 503 with watch_healthy=false.
    metrics.record_watch_error(ControllerKind::Cluster);
    assert!(!metrics.is_watch_healthy());
    assert!(!metrics.is_ready());

    let resp_bad = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/readyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_bad.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body_bad: Value = serde_json::from_str(&read_body_string(resp_bad).await).unwrap();
    assert_eq!(body_bad["ready"], false);
    assert_eq!(body_bad["watch_healthy"], false);

    // Next successful watch event / reconcile recovers /readyz cleanly to 200 OK.
    metrics.record_watch_ok(ControllerKind::Cluster);
    assert!(metrics.is_watch_healthy());
    assert!(metrics.is_ready());

    let resp_ok = app
        .oneshot(
            Request::builder()
                .uri("/readyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_ok.status(), StatusCode::OK);
    let body_ok: Value = serde_json::from_str(&read_body_string(resp_ok).await).unwrap();
    assert_eq!(body_ok["ready"], true);
    assert_eq!(body_ok["watch_healthy"], true);
}

#[tokio::test]
async fn leader_renew_loop_increments_lease_renew_errors_counter_on_rpc_failure() {
    let metrics = Arc::new(OperatorMetrics::new());
    let mut cfg = LeaseConfig::new("op-lease", "agistack-system", "pod-1");
    cfg.renew_deadline = Duration::from_millis(90);
    cfg.retry_period = Duration::from_millis(20);
    let elector = LeaseElector::new(Arc::new(FailingLeasePort), cfg);

    let shutdown = CancellationToken::new();
    let controller_cancel = CancellationToken::new();
    let _exit = elector
        .run_renew_loop(
            Instant::now(),
            Arc::clone(&metrics),
            shutdown,
            controller_cancel,
        )
        .await;

    assert!(
        metrics.lease_renew_errors() >= 1,
        "expected lease renew error counter >= 1, got {}",
        metrics.lease_renew_errors()
    );
}

#[tokio::test]
async fn controllers_record_terminal_backup_restore_and_upgrade_failures_explicitly() {
    let metrics = Arc::new(OperatorMetrics::new());
    let cfg = ControllerConfig {
        metrics: Some(Arc::clone(&metrics)),
        ..ControllerConfig::default()
    };
    let k8s = FakeK8sApiPort::new();
    let now = Utc::now();
    let clock = move || now;

    // 1. Backup referencing missing cluster transitions to BackupPhase::Failed and records failure!
    let backup = k8s.put_backup(AgiStackBackup {
        metadata: ObjectMeta {
            name: Some("bkp-fail-1".into()),
            namespace: Some("prod".into()),
            uid: Some("uid-bkp-fail-1".into()),
            generation: Some(1),
            ..Default::default()
        },
        spec: AgiStackBackupSpec {
            cluster_ref: "missing-cluster".into(),
            destination: Some(sample_backup_dest()),
            tools_image: None,
            include_s3_artifacts: true,
            delete_remote_on_delete: false,
            active_deadline_seconds: 600,
        },
        status: None,
    });
    reconcile_backup(&backup, &k8s, &cfg, &clock)
        .await
        .expect("reconcile_backup transitions to Failed without error return");

    // 2. Restore referencing missing cluster transitions to RestorePhase::Failed and records failure!
    let restore = k8s.put_restore(AgiStackRestore {
        metadata: ObjectMeta {
            name: Some("rst-fail-1".into()),
            namespace: Some("prod".into()),
            uid: Some("uid-rst-fail-1".into()),
            generation: Some(1),
            ..Default::default()
        },
        spec: AgiStackRestoreSpec {
            cluster_ref: "missing-cluster".into(),
            backup_ref: Some("bkp-fail-1".into()),
            external_source: None,
            tools_image: None,
            restore_s3_artifacts: true,
            suspend_cluster_during_restore: true,
            run_post_restore_migration: true,
            purge_s3_prefix_before_restore: false,
            ignore_s3_prefix_mismatch: false,
            ignore_vault_key_mismatch: false,
            active_deadline_seconds: 600,
        },
        status: None,
    });
    reconcile_restore(&restore, &k8s, &cfg, &clock)
        .await
        .expect("reconcile_restore transitions to Failed without error return");

    // 3. Cluster migration job failure transitions UpgradePhase::Failed and records cluster error!
    let mut cluster = sample_cluster("0.2.0");
    cluster.metadata.namespace = Some("prod".into());
    cluster.metadata.name = Some("clu-upg-fail".into());
    cluster.status = Some(AgiStackClusterStatus {
        phase: ClusterPhase::Upgrading,
        current_image: Some("ghcr.io/s1366560/agistack-host:0.1.9".into()),
        target_image: Some("ghcr.io/s1366560/agistack-host:0.2.0".into()),
        upgrade_phase: UpgradePhase::Migrating,
        active_migration_job: Some("mig-job-1".into()),
        ..Default::default()
    });
    let cluster = k8s.put_cluster(cluster);
    let failed_job = Job {
        metadata: ObjectMeta {
            name: Some("mig-job-1".into()),
            namespace: Some("prod".into()),
            ..Default::default()
        },
        status: Some(JobStatus {
            failed: Some(1),
            conditions: Some(vec![JobCondition {
                type_: "Failed".into(),
                status: "True".into(),
                reason: Some("BackoffLimitExceeded".into()),
                message: Some("migration failed".into()),
                ..Default::default()
            }]),
            ..Default::default()
        }),
        ..Default::default()
    };
    k8s.create_job("prod", &failed_job).await.unwrap();
    reconcile_cluster(&cluster, &k8s, &cfg, &clock)
        .await
        .expect("reconcile_cluster transitions upgrade to Failed");

    let text = metrics.render_prometheus();
    assert!(
        text.contains(
            r#"agistack_backups_total{namespace="prod",cluster="missing-cluster",outcome="failed"} 1"#
        ),
        "expected backup failure counter in:\n{text}"
    );
    assert!(
        text.contains(
            r#"agistack_restores_total{namespace="prod",cluster="missing-cluster",outcome="failed"} 1"#
        ),
        "expected restore failure counter in:\n{text}"
    );
    assert!(
        metrics.errors(ControllerKind::Backup) >= 1,
        "backup domain failure must increment reconcile_errors_total"
    );
    assert!(
        metrics.errors(ControllerKind::Restore) >= 1,
        "restore domain failure must increment reconcile_errors_total"
    );
    assert!(
        metrics.errors(ControllerKind::Cluster) >= 1,
        "upgrade domain failure must increment reconcile_errors_total"
    );
    assert!(
        text.contains(
            r#"agistack_cluster_phase{namespace="prod",cluster="clu-upg-fail",phase="Degraded"} 1"#
        ),
        "expected cluster phase Degraded after upgrade failure in:\n{text}"
    );

    // Re-reconciling already-terminal backup/restore MUST NOT double-count!
    let mut failed_backup = backup;
    failed_backup.status = Some(AgiStackBackupStatus {
        phase: BackupPhase::Failed,
        ..Default::default()
    });
    reconcile_backup(&failed_backup, &k8s, &cfg, &clock)
        .await
        .unwrap();
    let mut failed_restore = restore;
    failed_restore.status = Some(AgiStackRestoreStatus {
        phase: RestorePhase::Failed,
        ..Default::default()
    });
    reconcile_restore(&failed_restore, &k8s, &cfg, &clock)
        .await
        .unwrap();
    let text_after = metrics.render_prometheus();
    assert!(text_after.contains(
        r#"agistack_backups_total{namespace="prod",cluster="missing-cluster",outcome="failed"} 1"#
    ));
    assert!(text_after.contains(
        r#"agistack_restores_total{namespace="prod",cluster="missing-cluster",outcome="failed"} 1"#
    ));
}
