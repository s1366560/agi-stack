//! PR-2C TDD tests for monotonic leader election, 3s hard shutdown timeout + /healthz 503,
//! per-object exponential backoff + jitter, event deduplication, and JSON Patch finalizer guards.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{Duration as ChronoDuration, TimeZone, Utc};
use k8s_openapi::api::core::v1::ObjectReference;
use serde_json::Value;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use crate::controllers::event_dedup::{EventDeduplicator, DEFAULT_EVENT_DEDUP_COOLDOWN};
use crate::controllers::fake_k8s::FakeK8sApiPort;
use crate::controllers::k8s_port::{
    build_finalizer_json_patch, map_json_patch_err, K8sApiPort, K8sEventSpec,
};
use crate::controllers::ControllerError;
use crate::crd::{AgiStackBackup, AgiStackBackupSpec, BACKUP_CLEANUP_FINALIZER};
use crate::metrics::{build_operator_http_router, ControllerKind, OperatorMetrics};

use super::backoff::ObjectBackoffTracker;
use super::leader::{LeaderLoopExit, LeaseConfig, LeaseElector, LeaseOutcome, LeasePort};
use super::tests::FakeLeasePort;
use super::{supervise_controllers_with_leader, LEASE_LOSS_SHUTDOWN_TIMEOUT};

fn base_time() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 29, 12, 0, 0).unwrap()
}

#[tokio::test]
async fn leader_election_monotonic_clock_ignores_ntp_wall_clock_jumps_and_expires_after_duration() {
    let port = Arc::new(FakeLeasePort::new());
    let pod_a = LeaseElector::new(
        Arc::clone(&port),
        LeaseConfig::new("agistack-operator-leader", "op-ns", "pod-a"),
    );
    let pod_b = LeaseElector::new(
        Arc::clone(&port),
        LeaseConfig::new("agistack-operator-leader", "op-ns", "pod-b"),
    );

    let t0 = base_time();
    let m0 = Instant::now();
    assert_eq!(
        pod_a.try_acquire_or_renew_at(t0, m0).await.unwrap(),
        LeaseOutcome::Acquired { transitions: 0 }
    );

    // 1. Even if pod_b's wall clock is +2 hours ahead (NTP skew), first observation MUST NOT steal!
    let skewed_ahead = t0 + ChronoDuration::hours(2);
    let obs1 = pod_b
        .try_acquire_or_renew_at(skewed_ahead, m0)
        .await
        .unwrap();
    assert!(
        matches!(obs1, LeaseOutcome::HeldByOther { ref holder_id, .. } if holder_id == "pod-a"),
        "first observation must return HeldByOther regardless of wall-clock skew, got {obs1:?}"
    );

    // 2. Wall clock jumps forward +5 hours, but only 14s monotonic elapsed (< 15s) -> still HeldByOther!
    let m14 = m0 + Duration::from_secs(14);
    let obs2 = pod_b
        .try_acquire_or_renew_at(t0 + ChronoDuration::hours(5), m14)
        .await
        .unwrap();
    assert!(
        matches!(obs2, LeaseOutcome::HeldByOther { ref holder_id, .. } if holder_id == "pod-a"),
        "must not take over before local monotonic lease_duration elapses"
    );

    // 3. pod_a renews (even with a backward wall-clock jump) -> pod_b observes new renew_time,
    //    which MUST reset pod_b's local monotonic observation clock!
    let m14_5 = m0 + Duration::from_millis(14_500);
    assert_eq!(
        pod_a
            .try_acquire_or_renew_at(t0 - ChronoDuration::minutes(3), m14_5)
            .await
            .unwrap(),
        LeaseOutcome::Renewed { transitions: 0 }
    );
    let obs3 = pod_b
        .try_acquire_or_renew_at(t0 + ChronoDuration::hours(6), m14_5)
        .await
        .unwrap();
    assert!(matches!(obs3, LeaseOutcome::HeldByOther { .. }));

    // 4. 10s after the reset (m24.5, well past m0 + 15s, but < 15s since m14.5) -> STILL HeldByOther!
    let m24_5 = m14_5 + Duration::from_secs(10);
    let obs4 = pod_b
        .try_acquire_or_renew_at(t0 + ChronoDuration::hours(7), m24_5)
        .await
        .unwrap();
    assert!(
        matches!(obs4, LeaseOutcome::HeldByOther { .. }),
        "renew_time change must have reset monotonic observation window"
    );

    // 5. Once >= 15s local monotonic elapses with unchanged tuple (even if wall clock jumped backward!),
    //    pod_b takes over cleanly and increments transitions.
    let m29_5 = m14_5 + Duration::from_secs(15);
    let takeover = pod_b
        .try_acquire_or_renew_at(t0 - ChronoDuration::hours(1), m29_5)
        .await
        .unwrap();
    assert_eq!(takeover, LeaseOutcome::Acquired { transitions: 1 });
}

#[tokio::test(start_paused = true)]
async fn leader_renew_loop_treats_unexpected_acquired_as_lease_loss() {
    let port = Arc::new(FakeLeasePort::new());
    let mut cfg = LeaseConfig::new("agistack-operator-leader", "op-ns", "pod-a");
    cfg.lease_duration = Duration::from_secs(15);
    cfg.renew_deadline = Duration::from_secs(10);
    cfg.retry_period = Duration::from_secs(1);
    let pod_a = LeaseElector::new(Arc::clone(&port), cfg);

    let acquired_at = Instant::now();
    assert_eq!(
        pod_a
            .try_acquire_or_renew_at(Utc::now(), acquired_at)
            .await
            .unwrap(),
        LeaseOutcome::Acquired { transitions: 0 }
    );

    // Clear holder_identity externally (simulating another holder releasing/clearing the lease
    // while pod-a stalled) so renew-only check must detect LostLeadership WITHOUT re-writing
    // holder_identity = pod-a onto the Lease.
    let mut cleared = port.stored("op-ns", "agistack-operator-leader").unwrap();
    cleared.spec.as_mut().unwrap().holder_identity = None;
    let saved_cleared = port
        .replace_lease("op-ns", "agistack-operator-leader", &cleared)
        .await
        .unwrap();
    let cleared_rv = saved_cleared.metadata.resource_version.clone();

    let metrics = Arc::new(OperatorMetrics::new());
    metrics.set_leader(true);
    let shutdown = CancellationToken::new();
    let controller_cancel = CancellationToken::new();

    let exit = pod_a
        .run_renew_loop(
            acquired_at,
            Arc::clone(&metrics),
            shutdown,
            controller_cancel.clone(),
        )
        .await;

    assert_eq!(exit, LeaderLoopExit::LostLeadership);
    assert!(controller_cancel.is_cancelled());
    assert!(!metrics.is_leader());

    let after = port.stored("op-ns", "agistack-operator-leader").unwrap();
    assert_eq!(
        after
            .spec
            .as_ref()
            .and_then(|s| s.holder_identity.as_deref()),
        None,
        "run_renew_loop must not re-write holder_identity when lease was cleared"
    );
    assert_eq!(
        after.metadata.resource_version, cleared_rv,
        "run_renew_loop must not mutate a cleared lease before exiting"
    );
}

#[tokio::test(start_paused = true)]
async fn leader_renew_loop_loses_leadership_on_deleted_lease_without_recreating() {
    let port = Arc::new(FakeLeasePort::new());
    let mut cfg = LeaseConfig::new("agistack-operator-leader", "op-ns", "pod-a");
    cfg.lease_duration = Duration::from_secs(15);
    cfg.renew_deadline = Duration::from_secs(10);
    cfg.retry_period = Duration::from_secs(1);
    let pod_a = LeaseElector::new(Arc::clone(&port), cfg);

    let acquired_at = Instant::now();
    assert_eq!(
        pod_a
            .try_acquire_or_renew_at(Utc::now(), acquired_at)
            .await
            .unwrap(),
        LeaseOutcome::Acquired { transitions: 0 }
    );

    // Delete the Lease externally while pod-a is running.
    port.remove("op-ns", "agistack-operator-leader");

    let metrics = Arc::new(OperatorMetrics::new());
    metrics.set_leader(true);
    let shutdown = CancellationToken::new();
    let controller_cancel = CancellationToken::new();

    let exit = pod_a
        .run_renew_loop(
            acquired_at,
            Arc::clone(&metrics),
            shutdown,
            controller_cancel.clone(),
        )
        .await;

    assert_eq!(exit, LeaderLoopExit::LostLeadership);
    assert!(controller_cancel.is_cancelled());
    assert!(!metrics.is_leader());
    assert!(
        port.stored("op-ns", "agistack-operator-leader").is_none(),
        "run_renew_loop must NOT recreate a deleted Lease right before exiting"
    );
}

#[tokio::test(start_paused = true)]
async fn stuck_controller_on_lease_loss_hits_3s_hard_timeout_and_flips_healthz_to_503() {
    let metrics = Arc::new(OperatorMetrics::new());
    metrics.set_leader(true);
    let controller_cancel = CancellationToken::new();
    let renew_stop = CancellationToken::new();

    // Simulate renew task losing leadership immediately and cancelling controller_cancel.
    let cc = controller_cancel.clone();
    let m_renew = Arc::clone(&metrics);
    let renew_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        m_renew.set_leader(false);
        m_renew.mark_shutting_down();
        cc.cancel();
        LeaderLoopExit::LostLeadership
    });

    // Simulate a stuck controller that ignores controller_cancel forever.
    let stuck_controllers = async {
        std::future::pending::<()>().await;
    };

    let started = Instant::now();
    let err = supervise_controllers_with_leader(
        stuck_controllers,
        Some(renew_task),
        controller_cancel,
        renew_stop,
        &metrics,
        LEASE_LOSS_SHUTDOWN_TIMEOUT,
    )
    .await
    .expect_err("stuck controller must fail hard shutdown timeout");

    assert!(
        err.contains("leader") && err.contains("3"),
        "expected hard shutdown timeout error, got: {err}"
    );
    assert_eq!(
        started.elapsed(),
        Duration::from_millis(100) + LEASE_LOSS_SHUTDOWN_TIMEOUT
    );
    assert!(!metrics.is_healthy());
    assert_eq!(
        metrics.unhealthy_reason().as_deref(),
        Some("leader_lease_loss_shutdown_timeout")
    );

    let app = build_operator_http_router(Arc::clone(&metrics));
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(json["status"], "unhealthy");
    assert_eq!(json["reason"], "leader_lease_loss_shutdown_timeout");
}

#[test]
fn per_object_exponential_backoff_grows_to_300s_with_bounded_jitter_and_resets_on_success() {
    let tracker = ObjectBackoffTracker::new();
    let api_err = ControllerError::Api("apiserver 503".into());

    let expected_bases = [2u64, 4, 8, 16, 32, 64, 128, 256, 300, 300];
    for (idx, &base_secs) in expected_bases.iter().enumerate() {
        let d = tracker.next_backoff(ControllerKind::Backup, "prod", "bk-1", &api_err);
        let min_d = Duration::from_secs(base_secs);
        let max_d = Duration::from_millis((base_secs * 1100).min(300_000));
        assert!(
            d >= min_d && d <= max_d,
            "attempt {} expected in [{min_d:?}, {max_d:?}], got {d:?}",
            idx + 1
        );
    }
    assert_eq!(
        tracker.failure_count(ControllerKind::Backup, "prod", "bk-1"),
        10
    );

    // Independent object starts at attempt 1 (2s).
    let other = tracker.next_backoff(ControllerKind::Backup, "prod", "bk-2", &api_err);
    assert!(other >= Duration::from_secs(2) && other <= Duration::from_millis(2200));

    // Success resets bk-1 back to attempt 1.
    tracker.record_success(ControllerKind::Backup, "prod", "bk-1");
    assert_eq!(
        tracker.failure_count(ControllerKind::Backup, "prod", "bk-1"),
        0
    );
    let after_reset = tracker.next_backoff(ControllerKind::Backup, "prod", "bk-1", &api_err);
    assert!(after_reset >= Duration::from_secs(2) && after_reset <= Duration::from_millis(2200));
}

#[test]
fn event_deduplicator_suppresses_identical_events_within_cooldown_and_allows_after() {
    let dedup = EventDeduplicator::new(DEFAULT_EVENT_DEDUP_COOLDOWN);
    let obj = ObjectReference {
        uid: Some("uid-bk-1".into()),
        namespace: Some("prod".into()),
        name: Some("bk-1".into()),
        ..Default::default()
    };
    let ev = K8sEventSpec::warning("RemoteCleanupFailed", "Cleanup", "AccessDenied");
    let t0 = Instant::now();

    assert!(dedup.should_emit_at(&obj, &ev, t0));
    assert!(!dedup.should_emit_at(&obj, &ev, t0 + Duration::from_secs(15)));
    assert!(!dedup.should_emit_at(&obj, &ev, t0 + Duration::from_secs(299)));

    // Different message or different object is not suppressed.
    let ev_other_msg = K8sEventSpec::warning("RemoteCleanupFailed", "Cleanup", "Timeout");
    assert!(dedup.should_emit_at(&obj, &ev_other_msg, t0 + Duration::from_secs(15)));

    let other_obj = ObjectReference {
        uid: Some("uid-bk-2".into()),
        namespace: Some("prod".into()),
        name: Some("bk-2".into()),
        ..Default::default()
    };
    assert!(dedup.should_emit_at(&other_obj, &ev, t0 + Duration::from_secs(15)));

    // After cooldown expires (300s), identical event is emitted again.
    assert!(dedup.should_emit_at(&obj, &ev, t0 + DEFAULT_EVENT_DEDUP_COOLDOWN));
}

#[tokio::test]
async fn patch_backup_finalizers_uses_json_patch_test_guard_and_rejects_concurrent_mutation() {
    // 1. Observed non-empty finalizers -> JSON Patch tests /metadata/finalizers before replace.
    let patch_existing = build_finalizer_json_patch(
        Some(&["other.io/fin".to_string()]),
        Some("42"),
        &[
            "other.io/fin".to_string(),
            BACKUP_CLEANUP_FINALIZER.to_string(),
        ],
    );
    let ops = patch_existing.as_array().expect("json patch array");
    assert_eq!(ops.len(), 2);
    assert_eq!(ops[0]["op"], "test");
    assert_eq!(ops[0]["path"], "/metadata/finalizers");
    assert_eq!(ops[0]["value"], serde_json::json!(["other.io/fin"]));
    assert_eq!(ops[1]["op"], "replace");
    assert_eq!(ops[1]["path"], "/metadata/finalizers");

    // 2. Absent finalizers -> JSON Patch tests /metadata/resourceVersion before add.
    let patch_absent =
        build_finalizer_json_patch(None, Some("7"), &[BACKUP_CLEANUP_FINALIZER.to_string()]);
    let ops_absent = patch_absent.as_array().expect("json patch array");
    assert_eq!(ops_absent.len(), 2);
    assert_eq!(ops_absent[0]["op"], "test");
    assert_eq!(ops_absent[0]["path"], "/metadata/resourceVersion");
    assert_eq!(ops_absent[0]["value"], "7");
    assert_eq!(ops_absent[1]["op"], "add");
    assert_eq!(ops_absent[1]["path"], "/metadata/finalizers");

    // 3. Concurrent finalizer mutation by another controller MUST return Conflict, not clobber!
    let fake = FakeK8sApiPort::new();
    let bk = fake.put_backup(AgiStackBackup {
        metadata: k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta {
            name: Some("bk-fin".into()),
            namespace: Some("default".into()),
            ..Default::default()
        },
        spec: AgiStackBackupSpec {
            cluster_ref: "demo".into(),
            destination: None,
            tools_image: None,
            include_s3_artifacts: true,
            delete_remote_on_delete: true,
            active_deadline_seconds: 3600,
        },
        status: None,
    });
    let stale_snapshot = bk.clone();

    // Another controller adds its own finalizer first.
    let _ = fake
        .patch_backup_finalizers(&bk, vec!["other.io/keep".into()])
        .await
        .expect("other controller adds finalizer");

    // Stale snapshot attempting to add only our finalizer MUST fail with Conflict!
    let err = fake
        .patch_backup_finalizers(&stale_snapshot, vec![BACKUP_CLEANUP_FINALIZER.into()])
        .await
        .expect_err("stale finalizer patch must fail with Conflict");
    assert!(
        matches!(err, ControllerError::Conflict(_)),
        "expected Conflict, got {err:?}"
    );
    // Other controller's finalizer remains intact!
    let current = fake.backup("default", "bk-fin").unwrap();
    assert_eq!(
        current.metadata.finalizers.as_deref(),
        Some(&["other.io/keep".to_string()][..])
    );
}

#[test]
fn map_json_patch_err_classifies_evanphx_422_test_failed_as_conflict() {
    let status = kube::core::Status {
        code: 422,
        message: "the server rejected our request due to an error in our request: test failed"
            .to_string(),
        reason: "Invalid".to_string(),
        ..Default::default()
    };
    let mapped = map_json_patch_err(kube::Error::Api(status.boxed()));
    assert!(
        matches!(mapped, ControllerError::Conflict(_)),
        "expected evanphx/json-patch 422 'test failed' to map to Conflict, got {mapped:?}"
    );
}
