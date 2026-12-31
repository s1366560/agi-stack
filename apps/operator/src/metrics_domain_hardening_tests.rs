//! PR-3A review-hardening TDD tests for Operator metrics eviction (I-1), empty-list
//! watch `InitDone` `/readyz` recovery (I-2), non-positive RPO timestamp guard (I-3),
//! non-cumulative histogram monotonicity (I-5), and boot hydration / conflict safety (I-7).

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::Utc;
use futures::StreamExt;
use k8s_openapi::api::batch::v1::{Job, JobCondition, JobStatus};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, Time};
use kube::runtime::watcher;
use serde_json::Value;
use tower::ServiceExt;

use crate::controllers::fake_k8s::FakeK8sApiPort;
use crate::controllers::tests::{sample_backup_dest, sample_cluster};
use crate::controllers::{
    reconcile_backup, reconcile_cluster, reconcile_restore, ControllerConfig, ControllerError,
    K8sApiPort,
};
use crate::crd::{
    AgiStackBackup, AgiStackBackupSpec, AgiStackBackupStatus, AgiStackClusterStatus,
    AgiStackRestore, AgiStackRestoreSpec, AgiStackRestoreStatus, BackupPhase, ClusterPhase,
    RestorePhase, UpgradePhase,
};
use crate::metrics::{build_operator_http_router, ControllerKind, OperatorMetrics};

async fn read_body_string(resp: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), 128 * 1024)
        .await
        .expect("read body bytes");
    String::from_utf8(bytes.to_vec()).expect("utf-8 body")
}

#[tokio::test]
async fn deleted_cluster_evicts_gauges_on_reconcile_and_watch_delete_or_init_done() {
    let metrics = Arc::new(OperatorMetrics::new());
    let cfg = ControllerConfig {
        metrics: Some(Arc::clone(&metrics)),
        ..ControllerConfig::default()
    };
    let k8s = FakeK8sApiPort::new();
    let now = Utc::now();
    let clock = move || now;

    // 1. Seed a maintenance-locked cluster + backup RPO/dump gauges, then reconcile with deletionTimestamp.
    let mut del_cluster = sample_cluster("0.2.0");
    del_cluster.metadata.namespace = Some("prod".into());
    del_cluster.metadata.name = Some("clu-deleting".into());
    let locked_status = AgiStackClusterStatus {
        phase: ClusterPhase::Maintenance,
        maintenance_owner: Some("rst-stuck".into()),
        ..Default::default()
    };
    metrics.observe_cluster_status("prod", "clu-deleting", &locked_status);
    metrics.record_backup_terminal(
        "prod",
        "clu-deleting",
        "bkp-del-1",
        true,
        Some(1_735_000_000),
        Some(4096),
    );
    let before = metrics.render_prometheus();
    assert!(before.contains(
        r#"agistack_cluster_maintenance_locked{namespace="prod",cluster="clu-deleting"} 1"#
    ));
    assert!(before.contains(
        r#"agistack_backup_last_success_timestamp_seconds{namespace="prod",cluster="clu-deleting"} 1735000000"#
    ));

    del_cluster.metadata.deletion_timestamp = Some(Time(k8s_openapi::jiff::Timestamp::now()));
    reconcile_cluster(&del_cluster, &k8s, &cfg, &clock)
        .await
        .expect("reconcile deleting cluster");

    let after_del = metrics.render_prometheus();
    for ghost in [
        r#"agistack_cluster_phase{namespace="prod",cluster="clu-deleting""#,
        r#"agistack_cluster_maintenance_locked{namespace="prod",cluster="clu-deleting"}"#,
        r#"agistack_backup_last_success_timestamp_seconds{namespace="prod",cluster="clu-deleting"}"#,
        r#"agistack_backup_postgres_dump_bytes{namespace="prod",cluster="clu-deleting"}"#,
    ] {
        assert!(
            !after_del.contains(ghost),
            "deleted cluster gauge `{ghost}` leaked after deletion_timestamp:\n{after_del}"
        );
    }

    // 2. Seed clusters, delete one via watch Event::Delete, and evict another via InitDone prune.
    let mut c_keep = sample_cluster("0.2.0");
    c_keep.metadata.namespace = Some("prod".into());
    c_keep.metadata.name = Some("clu-keep".into());
    let mut c_watch_del = sample_cluster("0.2.0");
    c_watch_del.metadata.namespace = Some("prod".into());
    c_watch_del.metadata.name = Some("clu-watch-del".into());

    for name in ["clu-keep", "clu-watch-del", "clu-missed-during-disconnect"] {
        metrics.observe_cluster_status("prod", name, &locked_status);
        metrics.record_backup_terminal("prod", name, "bkp-1", true, Some(1_735_000_010), Some(128));
    }

    let events = vec![
        Ok(watcher::Event::Delete(c_watch_del)),
        Ok(watcher::Event::Init),
        Ok(watcher::Event::InitApply(c_keep)),
        Ok(watcher::Event::InitDone),
    ];
    let mut observed = crate::runtime::watch::observe_watch_stream(
        ControllerKind::Cluster,
        futures::stream::iter(events),
        Arc::clone(&metrics),
        true,
    );
    while observed.next().await.is_some() {}

    let after_watch = metrics.render_prometheus();
    assert!(after_watch
        .contains(r#"agistack_cluster_maintenance_locked{namespace="prod",cluster="clu-keep"} 1"#));
    for evicted in ["clu-watch-del", "clu-missed-during-disconnect"] {
        assert!(
            !after_watch.contains(&format!(
                r#"agistack_cluster_maintenance_locked{{namespace="prod",cluster="{evicted}"}}"#
            )),
            "evicted cluster `{evicted}` still present:\n{after_watch}"
        );
        assert!(
            !after_watch.contains(&format!(
                r#"agistack_backup_last_success_timestamp_seconds{{namespace="prod",cluster="{evicted}"}}"#
            )),
            "evicted cluster backup gauge `{evicted}` still present:\n{after_watch}"
        );
    }
}

#[tokio::test]
async fn empty_list_init_done_recovers_readyz_from_503_to_200_after_watch_errors() {
    let metrics = Arc::new(OperatorMetrics::new());
    let app = build_operator_http_router(Arc::clone(&metrics));

    // Simulate 3 consecutive watch errors on AgiStackRestore (a CRD with 0 live objects).
    let err_events: Vec<Result<watcher::Event<AgiStackRestore>, watcher::Error>> = vec![
        Err(watcher::Error::NoResourceVersion),
        Err(watcher::Error::NoResourceVersion),
        Err(watcher::Error::NoResourceVersion),
    ];
    let mut err_stream = crate::runtime::watch::observe_watch_stream(
        ControllerKind::Restore,
        futures::stream::iter(err_events),
        Arc::clone(&metrics),
        false,
    );
    while err_stream.next().await.is_some() {}

    let resp_503 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/readyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_503.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body_503: Value = serde_json::from_str(&read_body_string(resp_503).await).unwrap();
    assert_eq!(body_503["watch_healthy"], false);

    // Reconnect succeeds with an empty list: Init -> InitDone (zero objects!).
    let empty_init: Vec<Result<watcher::Event<AgiStackRestore>, watcher::Error>> =
        vec![Ok(watcher::Event::Init), Ok(watcher::Event::InitDone)];
    let mut ok_stream = crate::runtime::watch::observe_watch_stream(
        ControllerKind::Restore,
        futures::stream::iter(empty_init),
        Arc::clone(&metrics),
        false,
    );
    while ok_stream.next().await.is_some() {}

    let resp_200 = app
        .oneshot(
            Request::builder()
                .uri("/readyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_200.status(), StatusCode::OK);
    let body_200: Value = serde_json::from_str(&read_body_string(resp_200).await).unwrap();
    assert_eq!(body_200["ready"], true);
    assert_eq!(body_200["watch_healthy"], true);
}

#[tokio::test]
async fn boot_rehydration_does_not_inflate_counters_and_skips_nonpositive_rpo_and_conflict_metrics()
{
    let metrics = Arc::new(OperatorMetrics::new());
    let cfg = ControllerConfig {
        metrics: Some(Arc::clone(&metrics)),
        ..ControllerConfig::default()
    };
    let k8s = FakeK8sApiPort::new();
    let now = Utc::now();
    let clock = move || now;

    // 1. Pre-existing terminal Failed backup & restore reconciled on operator boot must NOT
    //    increment agistack_backups_total / agistack_restores_total (I-7).
    let old_failed_bkp = k8s.put_backup(AgiStackBackup {
        metadata: ObjectMeta {
            name: Some("old-failed-bkp".into()),
            namespace: Some("prod".into()),
            uid: Some("uid-old-fail-bkp".into()),
            ..Default::default()
        },
        spec: AgiStackBackupSpec {
            cluster_ref: "clu-boot".into(),
            destination: Some(sample_backup_dest()),
            tools_image: None,
            include_s3_artifacts: true,
            delete_remote_on_delete: false,
            active_deadline_seconds: 600,
        },
        status: Some(AgiStackBackupStatus {
            phase: BackupPhase::Failed,
            ..Default::default()
        }),
    });
    reconcile_backup(&old_failed_bkp, &k8s, &cfg, &clock)
        .await
        .unwrap();

    let old_failed_rst = k8s.put_restore(AgiStackRestore {
        metadata: ObjectMeta {
            name: Some("old-failed-rst".into()),
            namespace: Some("prod".into()),
            uid: Some("uid-old-fail-rst".into()),
            ..Default::default()
        },
        spec: AgiStackRestoreSpec {
            cluster_ref: "clu-boot".into(),
            backup_ref: Some("old-failed-bkp".into()),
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
        status: Some(AgiStackRestoreStatus {
            phase: RestorePhase::Failed,
            ..Default::default()
        }),
    });
    reconcile_restore(&old_failed_rst, &k8s, &cfg, &clock)
        .await
        .unwrap();

    // 2. Pre-existing Succeeded backup hydrates RPO/size gauges without incrementing counters,
    //    and rejects ts <= 0 (I-3, I-7).
    let old_ok_zero_ts = k8s.put_backup(AgiStackBackup {
        metadata: ObjectMeta {
            name: Some("old-ok-zero".into()),
            namespace: Some("prod".into()),
            uid: Some("uid-old-ok-zero".into()),
            ..Default::default()
        },
        spec: AgiStackBackupSpec {
            cluster_ref: "clu-zero".into(),
            destination: Some(sample_backup_dest()),
            tools_image: None,
            include_s3_artifacts: true,
            delete_remote_on_delete: false,
            active_deadline_seconds: 600,
        },
        status: Some(AgiStackBackupStatus {
            phase: BackupPhase::Succeeded,
            completed_at: Some("1970-01-01T00:00:00Z".into()),
            postgres_dump_bytes: None,
            ..Default::default()
        }),
    });
    reconcile_backup(&old_ok_zero_ts, &k8s, &cfg, &clock)
        .await
        .unwrap();

    let old_ok_bkp = k8s.put_backup(AgiStackBackup {
        metadata: ObjectMeta {
            name: Some("old-ok-bkp".into()),
            namespace: Some("prod".into()),
            uid: Some("uid-old-ok-bkp".into()),
            ..Default::default()
        },
        spec: AgiStackBackupSpec {
            cluster_ref: "clu-boot".into(),
            destination: Some(sample_backup_dest()),
            tools_image: None,
            include_s3_artifacts: true,
            delete_remote_on_delete: false,
            active_deadline_seconds: 600,
        },
        status: Some(AgiStackBackupStatus {
            phase: BackupPhase::Succeeded,
            completed_at: Some("2026-12-01T00:00:00Z".into()),
            postgres_dump_bytes: Some(8192),
            ..Default::default()
        }),
    });
    reconcile_backup(&old_ok_bkp, &k8s, &cfg, &clock)
        .await
        .unwrap();

    // 3. Reconcile durations across finite + overflow (>10s) buckets remain monotonic with +Inf == _count (I-5).
    metrics.record_reconcile_duration(ControllerKind::Cluster, Duration::from_millis(3));
    metrics.record_reconcile_duration(ControllerKind::Cluster, Duration::from_secs(15));

    let text = metrics.render_prometheus();
    assert!(
        !text.contains(r#"agistack_backups_total{namespace="prod",cluster="clu-boot""#),
        "boot re-hydration must NOT emit/increment agistack_backups_total:\n{text}"
    );
    assert!(
        !text.contains(r#"agistack_restores_total{namespace="prod",cluster="clu-boot""#),
        "boot re-hydration must NOT emit/increment agistack_restores_total:\n{text}"
    );
    assert!(
        !text.contains(
            r#"agistack_backup_last_success_timestamp_seconds{namespace="prod",cluster="clu-zero"}"#
        ),
        "non-positive timestamp <= 0 must not be emitted:\n{text}"
    );
    assert!(text.contains(
        r#"agistack_backup_postgres_dump_bytes{namespace="prod",cluster="clu-boot"} 8192"#
    ));
    assert!(text.contains(
        r#"agistack_operator_reconcile_duration_seconds_bucket{controller="cluster",le="0.005"} 1"#
    ));
    assert!(text.contains(
        r#"agistack_operator_reconcile_duration_seconds_bucket{controller="cluster",le="10"} 1"#
    ));
    assert!(text.contains(
        r#"agistack_operator_reconcile_duration_seconds_bucket{controller="cluster",le="+Inf"} 2"#
    ));
    assert!(text
        .contains(r#"agistack_operator_reconcile_duration_seconds_count{controller="cluster"} 2"#));

    // 4. Stale resourceVersion 409 Conflict on update_cluster_status MUST NOT mutate cluster phase
    //    or increment error counter before status persistence succeeds (I-7).
    let mut stale_cluster = sample_cluster("0.2.0");
    stale_cluster.metadata.namespace = Some("prod".into());
    stale_cluster.metadata.name = Some("clu-conflict".into());
    stale_cluster.status = Some(AgiStackClusterStatus {
        phase: ClusterPhase::Upgrading,
        current_image: Some("ghcr.io/s1366560/agistack-host:0.1.9".into()),
        target_image: Some("ghcr.io/s1366560/agistack-host:0.2.0".into()),
        upgrade_phase: UpgradePhase::Migrating,
        active_migration_job: Some("mig-conflict".into()),
        ..Default::default()
    });
    let mut stored = k8s.put_cluster(stale_cluster);
    let stale_snapshot = stored.clone();
    stored.metadata.resource_version = Some("999".into());
    k8s.put_cluster(stored);
    k8s.create_job(
        "prod",
        &Job {
            metadata: ObjectMeta {
                name: Some("mig-conflict".into()),
                namespace: Some("prod".into()),
                ..Default::default()
            },
            status: Some(JobStatus {
                failed: Some(1),
                conditions: Some(vec![JobCondition {
                    type_: "Failed".into(),
                    status: "True".into(),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let err = reconcile_cluster(&stale_snapshot, &k8s, &cfg, &clock)
        .await
        .expect_err("stale RV must return 409 Conflict");
    assert!(matches!(err, ControllerError::Conflict(_)));
    assert_eq!(
        metrics.errors(ControllerKind::Cluster),
        0,
        "failed status persistence must NOT increment upgrade-failure error counter"
    );
    let after_conflict = metrics.render_prometheus();
    assert!(
        !after_conflict.contains(r#"cluster="clu-conflict""#),
        "failed status persistence must NOT emit phantom cluster phase metrics:\n{after_conflict}"
    );
}
