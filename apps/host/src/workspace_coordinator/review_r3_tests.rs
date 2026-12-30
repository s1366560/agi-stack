//! Targeted offline regression tests for PR-5A Re-Review R2 findings (NEW-R2-C1, NEW-R2-I1, NEW-R2-M2).

use std::sync::atomic::Ordering;
use std::sync::Arc;

use agistack_sandbox_provider::workspace_store_port::{
    CreateWorkspaceSpec, WorkspaceCoordinationPort,
};
use agistack_sandbox_provider::{
    SandboxLifecycleMode, SandboxProviderError, SandboxProviderRegistry, SandboxState,
    SessionSandboxConfig, SessionSandboxManager,
};

use super::fakes::FakeCoordinator;
use super::{durable_manager, run_workspace_reconcile_pass, ControlledProvider};

fn idle_zero_durable_manager(
    provider: Arc<ControlledProvider>,
    coord: Arc<FakeCoordinator>,
) -> SessionSandboxManager {
    let reg = SandboxProviderRegistry::new();
    let cfg = SessionSandboxConfig {
        lifecycle: SandboxLifecycleMode::PerSession,
        idle_timeout_secs: 0,
        fallback_enabled: false,
        fallback_provider: None,
        ..Default::default()
    };
    SessionSandboxManager::new_durable(reg, provider, cfg)
        .unwrap()
        .with_workspace_coordinator(coord)
}

#[tokio::test]
async fn r3_new_c1_transient_error_on_renewed_lease_preserves_live_lease_and_dirty_exec() {
    let coord = FakeCoordinator::new(30_000, false);
    let provider = Arc::new(ControlledProvider::default());
    let mgr = durable_manager(Arc::clone(&provider), Arc::clone(&coord));

    let (_, lease1) = mgr
        .ensure_session_sandbox("t1", "s-r3-c1", None, None)
        .await
        .expect("initial provision must succeed");
    assert_eq!(lease1.state, SandboxState::Running);

    let (ws, _) = coord
        .find_workspace_for_session("t1", "proj-reg", "s-r3-c1")
        .await
        .unwrap()
        .unwrap();
    let ws_key = (
        "t1".to_string(),
        "proj-reg".to_string(),
        ws.workspace_id.clone(),
    );
    let (owner, epoch) = {
        let s = coord.state.lock().unwrap();
        let slot = s.leases.get(&ws_key).unwrap();
        (slot.owner.clone().unwrap(), slot.epoch)
    };

    // Simulate an active exec_for_session holding dirty_exec_in_flight = true.
    assert!(coord
        .set_dirty_exec("t1", "proj-reg", &ws.workspace_id, &owner, epoch, true)
        .await
        .unwrap());

    // A concurrent ensure_session_sandbox renews the live cached lease (newly_acquired = false)
    // and hits a transient get_sandbox error during Step B warm reconnect.
    provider.fail_get_sandbox_once.store(true, Ordering::SeqCst);
    let err = mgr
        .ensure_session_sandbox("t1", "s-r3-c1", None, None)
        .await
        .err()
        .expect("transient get_sandbox failure must surface error");
    assert!(matches!(err, SandboxProviderError::Unavailable(_, _)));

    // Live renewed PG lease AND dirty_exec_in_flight MUST remain intact!
    {
        let s = coord.state.lock().unwrap();
        let slot = s.leases.get(&ws_key).unwrap();
        assert_eq!(
            slot.owner.as_deref(),
            Some(owner.as_str()),
            "transient error on renewed lease must NOT release live PG lease"
        );
        assert_eq!(slot.epoch, epoch);
        assert!(
            slot.dirty_exec_in_flight,
            "transient error on renewed lease must NOT clear dirty_exec_in_flight"
        );
        assert_eq!(
            s.release_count, 0,
            "release_lease must NOT be called for a transient error on a renewed lease"
        );
    }

    // Contrast: a newly acquired lease that fails during Step C provisioning MUST release cleanly.
    let provider_c = Arc::new(ControlledProvider::default());
    let coord_c = FakeCoordinator::new(30_000, false);
    provider_c
        .fail_create_sandbox_once
        .store(true, Ordering::SeqCst);
    let mgr_c = durable_manager(Arc::clone(&provider_c), Arc::clone(&coord_c));
    assert!(mgr_c
        .ensure_session_sandbox("t1", "s-r3-stepc-fail", None, None)
        .await
        .is_err());
    {
        let s = coord_c.state.lock().unwrap();
        assert!(
            s.release_count >= 1,
            "newly acquired lease failing in Step C must still be released immediately"
        );
        assert!(
            s.leases.values().all(|slot| slot.owner.is_none()),
            "workspace lease must be unheld after Step C failure on newly acquired lease"
        );
    }
}

#[tokio::test]
async fn r3_new_i1_peer_pod_resumes_immediately_after_pause_and_reap_idle_zero_sleep() {
    // Use a full 30s TTL so any unreleased lease would deterministically fail with 409 WORKSPACE_LEASE_HELD.
    let coord_a = FakeCoordinator::new(30_000, false);
    let coord_b = coord_a.as_peer("pod-b");
    let provider = Arc::new(ControlledProvider::default());
    let pod_a = idle_zero_durable_manager(Arc::clone(&provider), Arc::clone(&coord_a));
    let pod_b = idle_zero_durable_manager(Arc::clone(&provider), Arc::clone(&coord_b));

    // 1. Pod A provisions and explicitly pauses via pause_sandbox_by_id.
    let (_, lease_a) = pod_a
        .ensure_session_sandbox("t1", "s-r3-i1", None, None)
        .await
        .unwrap();
    assert_eq!(lease_a.state, SandboxState::Running);
    pod_a
        .pause_sandbox_by_id("t1", &lease_a.sandbox_id)
        .await
        .unwrap();

    // Verify PG lease was released immediately after pause_sandbox_by_id.
    let (ws, _) = coord_a
        .find_workspace_for_session("t1", "proj-reg", "s-r3-i1")
        .await
        .unwrap()
        .unwrap();
    let ws_key = (
        "t1".to_string(),
        "proj-reg".to_string(),
        ws.workspace_id.clone(),
    );
    assert!(
        coord_a
            .state
            .lock()
            .unwrap()
            .leases
            .get(&ws_key)
            .unwrap()
            .owner
            .is_none(),
        "pause_sandbox_by_id must release the PG lease after syncing paused state"
    );

    // 2. Immediately (0ms sleep!), peer Pod B calls ensure_session_sandbox -> must resume cleanly!
    let (_, lease_b) = pod_b
        .ensure_session_sandbox("t1", "s-r3-i1", None, None)
        .await
        .expect("peer Pod B must immediately resume after Pod A pause_sandbox_by_id without 409 WORKSPACE_LEASE_HELD");
    assert_eq!(lease_b.sandbox_id, lease_a.sandbox_id);
    assert_eq!(lease_b.state, SandboxState::Running);

    // 3. Pod B reaps the idle sandbox (idle_timeout_secs = 0) -> must pause AND release PG lease!
    assert_eq!(pod_b.reap_idle().await, 1);
    assert!(
        coord_b
            .state
            .lock()
            .unwrap()
            .leases
            .get(&ws_key)
            .unwrap()
            .owner
            .is_none(),
        "reap_idle must release the PG lease after pausing an idle sandbox"
    );

    // 4. Immediately (0ms sleep!), Pod A calls ensure_session_sandbox -> must resume cleanly!
    let (_, lease_a2) = pod_a
        .ensure_session_sandbox("t1", "s-r3-i1", None, None)
        .await
        .expect(
            "Pod A must immediately resume after Pod B reap_idle without 409 WORKSPACE_LEASE_HELD",
        );
    assert_eq!(lease_a2.sandbox_id, lease_a.sandbox_id);
    assert_eq!(lease_a2.state, SandboxState::Running);
}

#[tokio::test]
async fn r3_new_m2_reconciler_owner_is_bounded_to_256_bytes() {
    let long_replica = format!("pod-{}", "r".repeat(320));
    let coord = FakeCoordinator::new(30_000, false).as_peer(&long_replica);
    let provider = Arc::new(ControlledProvider::default());
    let ws = coord
        .create_workspace(CreateWorkspaceSpec {
            tenant_id: "t1".into(),
            project_id: "proj-reg".into(),
            workspace_id: format!("ws-{}", "w".repeat(120)),
            owner_user_id: "u1".into(),
            name: "LongReplica".into(),
            visibility: "private".into(),
            provider_id: "cubesandbox".into(),
            persistence_mode: "durable_volume".into(),
            cube_volume_id: Some("ws-000000000000-volm2".into()),
            volume_driver: Some("juicefs".into()),
            mount_path: "/workspace".into(),
            writeback_mode: "sync_on_close".into(),
            lifecycle_state: "reconciling".into(),
            persistence_status: "interrupted".into(),
            quota_max_bytes: None,
        })
        .await
        .unwrap();

    let report = run_workspace_reconcile_pass(coord.as_ref(), provider.as_ref()).await;
    assert_eq!(report.reconciled_cleared, 1);
    assert_eq!(report.errors, 0);
    let refreshed = coord
        .get_workspace("t1", "proj-reg", &ws.workspace_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(refreshed.lifecycle_state, "ready");
    assert!(
        coord
            .state
            .lock()
            .unwrap()
            .last_acquire_owner
            .as_deref()
            .is_some_and(|o| o.len() <= 256 && o.starts_with("reconciler:") && !o.contains("ws-")),
        "reconciler lease_owner must be <= 256 bytes and omit workspace_id"
    );
}
