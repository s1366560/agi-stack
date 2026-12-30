//! Targeted offline regression tests for PR-5A review findings C1, I1, I4, I5, and M1.

#[path = "review_regression_fakes.rs"]
mod fakes;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agistack_core::ports::CoreError;
use agistack_runtime::{SandboxExecRequest, SandboxExecResult, SandboxFsRequest, SandboxFsResult};
use agistack_sandbox_provider::workspace_store_port::{
    CommitSandboxAttachSpec, CompleteReconcileSpec, CreateWorkspaceSpec, WorkspaceCoordinationPort,
    WorkspaceLeaseAcquireResult,
};
use agistack_sandbox_provider::{
    CloudSandboxProvider, ProviderHealth, SandboxCreateSpec, SandboxInstance, SandboxLifecycleMode,
    SandboxProviderCapabilities, SandboxProviderError, SandboxProviderRegistry,
    SandboxProviderResult, SandboxState, SessionSandboxConfig, SessionSandboxManager,
    VolumeCreateSpec, VolumeInfo,
};
use async_trait::async_trait;

use self::fakes::FakeCoordinator;
use super::{map_core_err, run_workspace_reconcile_pass};

#[derive(Default)]
struct ControlledProvider {
    sandboxes: Mutex<HashMap<String, SandboxInstance>>,
    volumes: Mutex<HashMap<String, VolumeInfo>>,
    volume_create_calls: AtomicUsize,
    destroy_calls: AtomicUsize,
    fail_destroy: AtomicBool,
    exec_delay_ms: Mutex<u64>,
    seq: AtomicUsize,
}

#[async_trait]
impl CloudSandboxProvider for ControlledProvider {
    fn provider_id(&self) -> &str {
        "cubesandbox"
    }
    fn display_name(&self) -> &str {
        "Controlled CubeSandbox"
    }
    fn capabilities(&self) -> SandboxProviderCapabilities {
        SandboxProviderCapabilities {
            supports_volumes: true,
            supports_durable_workspace: true,
            supports_pause_resume: true,
            ..Default::default()
        }
    }
    async fn health_check(&self) -> SandboxProviderResult<ProviderHealth> {
        Ok(ProviderHealth {
            provider_id: "cubesandbox".into(),
            healthy: true,
            message: "ok".into(),
            latency_ms: 1,
        })
    }
    async fn create_volume(&self, spec: VolumeCreateSpec) -> SandboxProviderResult<VolumeInfo> {
        self.volume_create_calls.fetch_add(1, Ordering::SeqCst);
        let info = VolumeInfo {
            volume_id: spec.name.clone(),
            name: spec.name.clone(),
            driver: spec.driver,
            token: None,
        };
        self.volumes.lock().unwrap().insert(spec.name, info.clone());
        Ok(info)
    }
    async fn get_volume(&self, volume_id: &str) -> SandboxProviderResult<Option<VolumeInfo>> {
        Ok(self.volumes.lock().unwrap().get(volume_id).cloned())
    }
    async fn create_sandbox(
        &self,
        spec: SandboxCreateSpec,
    ) -> SandboxProviderResult<SandboxInstance> {
        let id = format!("sbx-{}", self.seq.fetch_add(1, Ordering::SeqCst) + 1);
        let inst = SandboxInstance {
            sandbox_id: id.clone(),
            provider_id: "cubesandbox".into(),
            tenant_id: spec.tenant_id,
            session_id: spec.session_id,
            template_id: spec.template_id.unwrap_or_else(|| "base".into()),
            state: SandboxState::Running,
            workdir: spec.workdir.unwrap_or_else(|| "/workspace".into()),
            access_token: Some(format!("tok-{id}")),
            endpoint: None,
            created_at_ms: 1,
            last_used_at_ms: 1,
            volume_mounts: spec.volume_mounts,
            backend: Some("jfs".into()),
            pause_snapshot_id: None,
            pause_remote_status: None,
            metadata: spec.metadata,
        };
        self.sandboxes.lock().unwrap().insert(id, inst.clone());
        Ok(inst)
    }
    async fn get_sandbox(
        &self,
        sandbox_id: &str,
    ) -> SandboxProviderResult<Option<SandboxInstance>> {
        Ok(self.sandboxes.lock().unwrap().get(sandbox_id).cloned())
    }
    async fn list_sandboxes(
        &self,
        tenant_id: Option<&str>,
    ) -> SandboxProviderResult<Vec<SandboxInstance>> {
        Ok(self
            .sandboxes
            .lock()
            .unwrap()
            .values()
            .filter(|s| tenant_id.is_none_or(|t| s.tenant_id == t))
            .cloned()
            .collect())
    }
    async fn list_remote_sandboxes(&self) -> SandboxProviderResult<Vec<SandboxInstance>> {
        Ok(self.sandboxes.lock().unwrap().values().cloned().collect())
    }
    async fn exec(
        &self,
        _: &str,
        _: SandboxExecRequest,
    ) -> SandboxProviderResult<SandboxExecResult> {
        let delay = *self.exec_delay_ms.lock().unwrap();
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        Ok(SandboxExecResult {
            exit_code: 0,
            stdout: "ok".into(),
            ..Default::default()
        })
    }
    async fn fs_op(&self, _: &str, _: SandboxFsRequest) -> SandboxProviderResult<SandboxFsResult> {
        Ok(SandboxFsResult {
            ok: true,
            exists: true,
            ..Default::default()
        })
    }
    async fn pause_sandbox(&self, sandbox_id: &str) -> SandboxProviderResult<()> {
        if let Some(inst) = self.sandboxes.lock().unwrap().get_mut(sandbox_id) {
            inst.state = SandboxState::Paused;
            return Ok(());
        }
        Err(SandboxProviderError::NotFound(sandbox_id.into()))
    }
    async fn resume_sandbox(&self, sandbox_id: &str) -> SandboxProviderResult<SandboxInstance> {
        if let Some(inst) = self.sandboxes.lock().unwrap().get_mut(sandbox_id) {
            inst.state = SandboxState::Running;
            return Ok(inst.clone());
        }
        Err(SandboxProviderError::NotFound(sandbox_id.into()))
    }
    async fn destroy_sandbox(&self, sandbox_id: &str) -> SandboxProviderResult<()> {
        self.destroy_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_destroy.load(Ordering::SeqCst) {
            return Err(SandboxProviderError::Execution("500 destroy failed".into()));
        }
        self.sandboxes.lock().unwrap().remove(sandbox_id);
        Ok(())
    }
}

fn durable_manager(
    provider: Arc<ControlledProvider>,
    coord: Arc<FakeCoordinator>,
) -> SessionSandboxManager {
    let reg = SandboxProviderRegistry::new();
    let cfg = SessionSandboxConfig {
        lifecycle: SandboxLifecycleMode::PerSession,
        fallback_enabled: false,
        fallback_provider: None,
        ..Default::default()
    };
    SessionSandboxManager::new_durable(reg, provider, cfg)
        .unwrap()
        .with_workspace_coordinator(coord)
}

#[tokio::test]
async fn c1_healthy_inflight_intent_is_never_reconciled_and_stale_complete_is_rejected() {
    let coord = FakeCoordinator::new(30_000, false);
    let provider = Arc::new(ControlledProvider::default());
    let ws = coord
        .create_workspace(CreateWorkspaceSpec {
            tenant_id: "t1".into(),
            project_id: "proj-reg".into(),
            workspace_id: "ws-inflight".into(),
            owner_user_id: "u1".into(),
            name: "Inflight".into(),
            visibility: "private".into(),
            provider_id: "cubesandbox".into(),
            persistence_mode: "durable_volume".into(),
            cube_volume_id: Some("ws-000000000000-vol1".into()),
            volume_driver: Some("juicefs".into()),
            mount_path: "/workspace".into(),
            writeback_mode: "sync_on_close".into(),
            lifecycle_state: "ready".into(),
            persistence_status: "unavailable".into(),
            quota_max_bytes: None,
        })
        .await
        .unwrap();
    let WorkspaceLeaseAcquireResult::Acquired(grant) = coord
        .acquire_lease("t1", "proj-reg", &ws.workspace_id, "pod-a", 30_000)
        .await
        .unwrap()
    else {
        panic!("expected acquired");
    };
    coord
        .tx_record_create_intent(
            "t1",
            "proj-reg",
            &ws.workspace_id,
            "pod-a",
            grant.lease_epoch,
            "intent-live",
        )
        .await
        .unwrap();

    // Healthy in-flight creation must NOT be touched by background reconciler.
    let report = run_workspace_reconcile_pass(coord.as_ref(), provider.as_ref()).await;
    assert_eq!(report.reconciled_cleared, 0);
    assert_eq!(report.reconciled_held, 0);
    assert_eq!(provider.destroy_calls.load(Ordering::SeqCst), 0);

    // Attach sandbox, then assert stale intent-fenced completion returns Ok(false) and preserves active_sandbox_id.
    coord
        .tx_commit_sandbox_attach(CommitSandboxAttachSpec {
            tenant_id: "t1".into(),
            project_id: "proj-reg".into(),
            workspace_id: ws.workspace_id.clone(),
            lease_owner: "pod-a".into(),
            lease_epoch: grant.lease_epoch,
            intent_id: "intent-live".into(),
            sandbox_id: "sbx-live".into(),
            sandbox_state: "running".into(),
            sandbox_backend: Some("jfs".into()),
        })
        .await
        .unwrap();
    assert!(!coord
        .tx_complete_reconcile_condition_a(CompleteReconcileSpec {
            tenant_id: "t1".into(),
            project_id: "proj-reg".into(),
            workspace_id: ws.workspace_id.clone(),
            expected_intent_id: Some("intent-live".into()),
            caller_lease_owner: None,
            preserve_interrupted: false,
        })
        .await
        .unwrap());
    let cur = coord
        .get_workspace("t1", "proj-reg", &ws.workspace_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cur.active_sandbox_id.as_deref(), Some("sbx-live"));
    assert_eq!(cur.lifecycle_state, "attached");
}

#[tokio::test]
async fn i1_post_create_failure_recovers_to_ready_on_confirmed_delete_and_holds_on_delete_error() {
    // WORKSPACE_LEASE_EXPIRED maps to Conflict (HTTP 409).
    let mapped = map_core_err(CoreError::Storage(
        "WORKSPACE_LEASE_EXPIRED: expired".into(),
    ));
    assert!(matches!(mapped, SandboxProviderError::Conflict(_)));

    // 1. save_token() failure + confirmed destroy -> cleanly unlocked back to 'ready'.
    let coord = FakeCoordinator::new(30_000, false);
    coord.vault.fail_save.store(true, Ordering::SeqCst);
    let provider = Arc::new(ControlledProvider::default());
    let mgr = durable_manager(Arc::clone(&provider), Arc::clone(&coord));
    assert!(mgr
        .ensure_session_sandbox("t1", "s-i1-ok", None, None)
        .await
        .is_err());
    let (ws, _) = coord
        .find_workspace_for_session("t1", "proj-reg", "s-i1-ok")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        ws.lifecycle_state, "ready",
        "confirmed destroy must unlock back to ready"
    );
    assert!(ws.pending_create_intent_id.is_none());

    // 2. TX-Commit WORKSPACE_LEASE_EXPIRED + confirmed destroy -> cleanly unlocked back to 'ready'.
    coord.vault.fail_save.store(false, Ordering::SeqCst);
    coord.state.lock().unwrap().fail_commit_expired = true;
    let err = mgr
        .ensure_session_sandbox("t1", "s-i1-exp", None, None)
        .await
        .err()
        .expect("expected expired commit conflict");
    assert!(matches!(err, SandboxProviderError::Conflict(_)));
    let (ws_exp, _) = coord
        .find_workspace_for_session("t1", "proj-reg", "s-i1-exp")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ws_exp.lifecycle_state, "ready");
    assert!(ws_exp.pending_create_intent_id.is_none());

    // 3. save_token() failure + failed destroy -> stays Fail-Closed in 'reconciling'.
    coord.state.lock().unwrap().fail_commit_expired = false;
    coord.vault.fail_save.store(true, Ordering::SeqCst);
    provider.fail_destroy.store(true, Ordering::SeqCst);
    assert!(mgr
        .ensure_session_sandbox("t1", "s-i1-fail", None, None)
        .await
        .is_err());
    let (ws_hold, _) = coord
        .find_workspace_for_session("t1", "proj-reg", "s-i1-fail")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ws_hold.lifecycle_state, "reconciling");
    assert!(ws_hold.pending_create_intent_id.is_some());
}

#[tokio::test]
async fn i4_coordinated_resume_destroy_and_slow_exec_heartbeat_work_cleanly() {
    let coord = FakeCoordinator::new(240, false);
    let provider = Arc::new(ControlledProvider::default());
    let mgr = durable_manager(Arc::clone(&provider), Arc::clone(&coord));

    let (_, lease) = mgr
        .ensure_session_sandbox("t1", "s-i4", None, None)
        .await
        .unwrap();
    let (ws_before, _) = coord
        .find_workspace_for_session("t1", "proj-reg", "s-i4")
        .await
        .unwrap()
        .unwrap();

    // Pause + Resume in PG-coordinated mode succeeds and updates active_sandbox_state.
    mgr.pause_sandbox_by_id("t1", &lease.sandbox_id)
        .await
        .unwrap();
    let ws_paused = coord
        .get_workspace("t1", "proj-reg", &ws_before.workspace_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ws_paused.active_sandbox_state.as_deref(), Some("paused"));

    let resumed = mgr
        .resume_sandbox_by_id("t1", &lease.sandbox_id)
        .await
        .unwrap();
    assert_eq!(resumed.state, SandboxState::Running);
    let ws_resumed = coord
        .get_workspace("t1", "proj-reg", &ws_before.workspace_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ws_resumed.active_sandbox_state.as_deref(), Some("running"));

    // Slow exec (360ms > 240ms TTL) stays alive via scoped heartbeat renewing every 80ms!
    let renews_before = coord.state.lock().unwrap().renew_count;
    *provider.exec_delay_ms.lock().unwrap() = 360;
    let out = mgr
        .exec_for_session(
            "t1",
            Some("s-i4"),
            SandboxExecRequest {
                command: "sleep".into(),
                args: vec!["0.36".into()],
                session_id: Some("s-i4".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(out.exit_code, 0);
    let renews_after = coord.state.lock().unwrap().renew_count;
    assert!(
        renews_after >= renews_before + 2,
        "expected >=2 heartbeat renewals during slow exec, got {} -> {}",
        renews_before,
        renews_after
    );

    // destroy_sandbox_by_id deletes encrypted token, clears active_sandbox_id, and releases PG lease.
    mgr.destroy_sandbox_by_id("t1", &lease.sandbox_id)
        .await
        .unwrap();
    assert!(coord
        .token_vault()
        .load_token("t1", &lease.sandbox_id)
        .await
        .unwrap()
        .is_none());
    let ws_after = coord
        .get_workspace("t1", "proj-reg", &ws_before.workspace_id)
        .await
        .unwrap()
        .unwrap();
    assert!(ws_after.active_sandbox_id.is_none());
    assert!(coord.state.lock().unwrap().release_count >= 1);
}

#[tokio::test]
async fn i5_reconciler_uses_live_lease_epoch_for_condition_b_and_m1_deduplicates_initial_volume() {
    // I5: Condition B with provider_enforced_fencing=true unlocks when live lease_epoch > pending epoch.
    let coord = FakeCoordinator::new(30_000, true);
    let provider = Arc::new(ControlledProvider::default());
    let ws = coord
        .create_workspace(CreateWorkspaceSpec {
            tenant_id: "t1".into(),
            project_id: "proj-reg".into(),
            workspace_id: "ws-condb".into(),
            owner_user_id: "u1".into(),
            name: "CondB".into(),
            visibility: "private".into(),
            provider_id: "cubesandbox".into(),
            persistence_mode: "durable_volume".into(),
            cube_volume_id: Some("ws-000000000000-condb".into()),
            volume_driver: Some("juicefs".into()),
            mount_path: "/workspace".into(),
            writeback_mode: "sync_on_close".into(),
            lifecycle_state: "reconciling".into(),
            persistence_status: "interrupted".into(),
            quota_max_bytes: None,
        })
        .await
        .unwrap();
    {
        let mut s = coord.state.lock().unwrap();
        let entry = s
            .workspaces
            .get_mut(&("t1".into(), "proj-reg".into(), ws.workspace_id.clone()))
            .unwrap();
        entry.pending_create_intent_id = Some("intent-old".into());
        entry.pending_create_lease_epoch = Some(1);
        s.leases
            .get_mut(&("t1".into(), "proj-reg".into(), ws.workspace_id.clone()))
            .unwrap()
            .epoch = 2;
    }
    let report = run_workspace_reconcile_pass(coord.as_ref(), provider.as_ref()).await;
    assert_eq!(
        report.reconciled_cleared, 1,
        "Condition B must unlock using live lease_epoch=2 > pending=1"
    );
    let unlocked = coord
        .get_workspace("t1", "proj-reg", &ws.workspace_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unlocked.lifecycle_state, "ready");

    // M1: Concurrent managers sharing coord create strictly ONE volume for first-time session.
    let coord_m1 = FakeCoordinator::new(30_000, false);
    let prov_m1 = Arc::new(ControlledProvider::default());
    let m1 = Arc::new(durable_manager(Arc::clone(&prov_m1), Arc::clone(&coord_m1)));
    let m2 = Arc::new(durable_manager(Arc::clone(&prov_m1), Arc::clone(&coord_m1)));
    let (r1, r2) = tokio::join!(
        m1.ensure_session_sandbox("t1", "sess-m1-race", None, None),
        m2.ensure_session_sandbox("t1", "sess-m1-race", None, None),
    );
    assert!(r1.is_ok() || r2.is_ok());
    assert_eq!(
        prov_m1.volume_create_calls.load(Ordering::SeqCst),
        1,
        "claim_initial_session_binding must prevent orphan duplicate create_volume calls"
    );
}
