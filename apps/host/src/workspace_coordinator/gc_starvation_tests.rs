//! Reconciler anti-starvation and exponential backoff regression tests for
//! `workspace_volume_gc_queue`.

use std::sync::Arc;

use agistack_sandbox_provider::workspace_store_port::{
    WorkspaceCoordinationPort, WorkspaceVolumeGcRecord,
};

use super::reconciler::{is_volume_gc_due, run_workspace_reconcile_pass};
use super::tests::{sample_ws, InMemoryCoordinator, InMemorySecretPort, ReconcileMockProvider};

#[tokio::test]
async fn volume_gc_failed_entries_do_not_starve_newer_deletions_and_respect_backoff() {
    let secrets = Arc::new(InMemorySecretPort::default());
    let coord = InMemoryCoordinator::new(secrets);
    let provider = ReconcileMockProvider::default();

    // Enqueue 64 older failing volumes (filling the reconciler's fixed batch limit of 64)
    // followed by 2 newer healthy volumes that must NOT be starved.
    {
        let mut s = coord.state.lock().unwrap();
        let mut failing = provider.failing_volumes.lock().unwrap();
        for i in 0..64 {
            let ws_id = format!("ws-fail-{i:02}");
            let vol_id = format!("vol-fail-{i:02}");
            s.workspaces.insert(
                ("t1".into(), "proj-1".into(), ws_id.clone()),
                sample_ws(&ws_id, &vol_id, "deleting", None),
            );
            s.gc_queue.insert(
                ("t1".into(), "proj-1".into(), ws_id.clone(), vol_id.clone()),
                WorkspaceVolumeGcRecord {
                    tenant_id: "t1".into(),
                    project_id: "proj-1".into(),
                    workspace_id: ws_id,
                    cube_volume_id: vol_id.clone(),
                    reason: "user_delete".into(),
                    enqueued_at_ms: 1_000 + i64::from(i),
                    last_attempt_ms: None,
                    attempt_count: 0,
                    last_error: None,
                },
            );
            failing.insert(vol_id);
        }
        for i in 0..2 {
            let ws_id = format!("ws-ok-{i:02}");
            let vol_id = format!("vol-ok-{i:02}");
            s.workspaces.insert(
                ("t1".into(), "proj-1".into(), ws_id.clone()),
                sample_ws(&ws_id, &vol_id, "deleting", None),
            );
            s.gc_queue.insert(
                ("t1".into(), "proj-1".into(), ws_id.clone(), vol_id.clone()),
                WorkspaceVolumeGcRecord {
                    tenant_id: "t1".into(),
                    project_id: "proj-1".into(),
                    workspace_id: ws_id,
                    cube_volume_id: vol_id,
                    reason: "user_delete".into(),
                    enqueued_at_ms: 2_000 + i64::from(i),
                    last_attempt_ms: None,
                    attempt_count: 0,
                    last_error: None,
                },
            );
        }
    }

    // Pass 1: attempts the 64 oldest rows; all 64 fail and enter backoff.
    let r1 = run_workspace_reconcile_pass(&coord, &provider).await;
    assert_eq!(r1.volumes_gc_deleted, 0);
    assert_eq!(r1.volumes_gc_retried, 64);

    // Pass 2 (immediately afterward): MUST prioritize the 2 newer unattempted volumes, delete
    // both, and skip hammering the 64 backed-off volumes until their retry window elapses.
    provider.delete_volume_calls.lock().unwrap().clear();
    let r2 = run_workspace_reconcile_pass(&coord, &provider).await;
    assert_eq!(r2.volumes_gc_deleted, 2);
    assert_eq!(r2.volumes_gc_retried, 0);
    let mut pass2_calls = provider.delete_volume_calls.lock().unwrap().clone();
    pass2_calls.sort();
    assert_eq!(pass2_calls, vec!["vol-ok-00", "vol-ok-01"]);

    for ws_id in ["ws-ok-00", "ws-ok-01"] {
        assert_eq!(
            coord
                .get_workspace("t1", "proj-1", ws_id)
                .await
                .unwrap()
                .unwrap()
                .lifecycle_state,
            "deleted"
        );
    }

    // Once backoff expires, previously failing volumes become eligible again and recover.
    {
        let mut s = coord.state.lock().unwrap();
        let past_due_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
            - agistack_storage_pg::VOLUME_GC_BACKOFF_BASE_MS
            - 1_000;
        for entry in s.gc_queue.values_mut() {
            entry.last_attempt_ms = Some(past_due_ms);
        }
        let mut failing = provider.failing_volumes.lock().unwrap();
        failing.remove("vol-fail-00");
        failing.remove("vol-fail-63");
    }
    let r3 = run_workspace_reconcile_pass(&coord, &provider).await;
    assert_eq!(r3.volumes_gc_deleted, 2);
    assert_eq!(r3.volumes_gc_retried, 62);

    // Severe forward clock skew on `last_attempt_ms` still fails open to due so GC never stalls.
    let future_skewed = WorkspaceVolumeGcRecord {
        tenant_id: "t1".into(),
        project_id: "proj-1".into(),
        workspace_id: "ws-skew".into(),
        cube_volume_id: "vol-skew".into(),
        reason: "user_delete".into(),
        enqueued_at_ms: 1_000,
        last_attempt_ms: Some(10_000_000),
        attempt_count: 1,
        last_error: Some("err".into()),
    };
    assert!(is_volume_gc_due(&future_skewed, 1_000));
}
