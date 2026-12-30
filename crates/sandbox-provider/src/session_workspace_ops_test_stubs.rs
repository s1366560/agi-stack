use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agistack_runtime::{SandboxExecRequest, SandboxExecResult, SandboxFsRequest, SandboxFsResult};
use async_trait::async_trait;

use crate::provider::{
    CloudSandboxProvider, ProviderHealth, SandboxCreateSpec, SandboxInstance,
    SandboxProviderCapabilities, SandboxProviderError, SandboxProviderResult,
};
use crate::provider_workspace::{
    RemotePersistenceStatus, VmSnapshotCreateSpec, VmSnapshotInfo, VolumeMountSpec,
};
use crate::workspace_store_port::{
    CommitSandboxAttachSpec, CompleteReconcileSpec, CreateWorkspaceSpec, MarkReconcilingSpec,
    PersistenceStatusUpdate, ReconcilingWorkspaceRecord, SandboxTokenSecretPort,
    UpdateActiveSandboxStateSpec, WorkspaceActorContext, WorkspaceCoordinationPort,
    WorkspaceLeaseAcquireResult, WorkspaceRecord, WorkspaceSessionBinding,
    WorkspaceVmSnapshotRecord, WorkspaceVolumeGcRecord, WorkspaceVolumeVersionRecord,
};

#[derive(Default)]
pub(super) struct StubTokenVault {
    pub(super) tokens: Mutex<HashMap<(String, String), String>>,
}

#[async_trait]
impl SandboxTokenSecretPort for StubTokenVault {
    async fn save_token(
        &self,
        tenant_id: &str,
        sandbox_id: &str,
        token: &str,
    ) -> SandboxProviderResult<()> {
        self.tokens
            .lock()
            .unwrap()
            .insert((tenant_id.into(), sandbox_id.into()), token.into());
        Ok(())
    }
    async fn load_token(
        &self,
        tenant_id: &str,
        sandbox_id: &str,
    ) -> SandboxProviderResult<Option<String>> {
        Ok(self
            .tokens
            .lock()
            .unwrap()
            .get(&(tenant_id.into(), sandbox_id.into()))
            .cloned())
    }
    async fn delete_token(&self, tenant_id: &str, sandbox_id: &str) -> SandboxProviderResult<()> {
        self.tokens
            .lock()
            .unwrap()
            .remove(&(tenant_id.into(), sandbox_id.into()));
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct StubCoordState {
    pub(super) workspaces: HashMap<(String, String, String), WorkspaceRecord>,
    pub(super) leases: HashMap<(String, String, String), (String, i64)>,
    pub(super) next_epoch: i64,
    pub(super) gc_queue: HashMap<(String, String, String), WorkspaceVolumeGcRecord>,
    pub(super) snapshots: Vec<WorkspaceVmSnapshotRecord>,
    pub(super) versions: Vec<WorkspaceVolumeVersionRecord>,
}

pub(super) struct StubCoordinator {
    pub(super) state: Mutex<StubCoordState>,
    pub(super) vault: StubTokenVault,
}

impl StubCoordinator {
    pub(super) fn new(workspaces: Vec<WorkspaceRecord>) -> Arc<Self> {
        let mut st = StubCoordState::default();
        for ws in workspaces {
            st.workspaces.insert(
                (
                    ws.tenant_id.clone(),
                    ws.project_id.clone(),
                    ws.workspace_id.clone(),
                ),
                ws,
            );
        }
        Arc::new(Self {
            state: Mutex::new(st),
            vault: StubTokenVault::default(),
        })
    }
}

#[async_trait]
impl WorkspaceCoordinationPort for StubCoordinator {
    fn replica_id(&self) -> &str {
        "pod-test"
    }
    fn default_project_id(&self) -> &str {
        "default"
    }
    fn token_vault(&self) -> &dyn SandboxTokenSecretPort {
        &self.vault
    }
    async fn find_workspace_for_session(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> SandboxProviderResult<Option<(WorkspaceRecord, WorkspaceSessionBinding)>> {
        Ok(None)
    }
    async fn get_workspace(
        &self,
        t: &str,
        p: &str,
        w: &str,
    ) -> SandboxProviderResult<Option<WorkspaceRecord>> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .workspaces
            .get(&(t.into(), p.into(), w.into()))
            .cloned())
    }
    async fn get_workspace_for_actor(
        &self,
        actor: &WorkspaceActorContext,
        w: &str,
    ) -> SandboxProviderResult<Option<WorkspaceRecord>> {
        Ok(self
            .get_workspace(&actor.tenant_id, &actor.project_id, w)
            .await?
            .filter(|ws| actor.can_read(ws)))
    }
    async fn list_workspaces_for_actor(
        &self,
        actor: &WorkspaceActorContext,
        _: i64,
    ) -> SandboxProviderResult<Vec<WorkspaceRecord>> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .workspaces
            .values()
            .filter(|w| w.lifecycle_state != "deleted" && actor.can_read(w))
            .cloned()
            .collect())
    }
    async fn create_workspace(
        &self,
        _: CreateWorkspaceSpec,
    ) -> SandboxProviderResult<WorkspaceRecord> {
        unreachable!()
    }
    async fn mark_workspace_ready(&self, _: &str, _: &str, _: &str) -> SandboxProviderResult<bool> {
        Ok(true)
    }
    async fn mark_workspace_failed(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> SandboxProviderResult<bool> {
        Ok(true)
    }
    async fn upsert_session_binding(
        &self,
        _: WorkspaceSessionBinding,
    ) -> SandboxProviderResult<()> {
        Ok(())
    }
    async fn claim_initial_session_binding(
        &self,
        b: WorkspaceSessionBinding,
    ) -> SandboxProviderResult<(WorkspaceSessionBinding, bool)> {
        Ok((b, true))
    }
    async fn acquire_lease(
        &self,
        t: &str,
        p: &str,
        w: &str,
        owner: &str,
        _: i64,
    ) -> SandboxProviderResult<WorkspaceLeaseAcquireResult> {
        let mut st = self.state.lock().unwrap();
        let key = (t.into(), p.into(), w.into());
        if let Some((cur, ep)) = st.leases.get(&key) {
            if cur != owner {
                return Ok(WorkspaceLeaseAcquireResult::Held {
                    owner: cur.clone(),
                    lease_expires_at_ms: i64::MAX,
                });
            }
            return Ok(WorkspaceLeaseAcquireResult::Acquired(
                crate::workspace_store_port::WorkspaceLeaseGrant {
                    lease_owner: cur.clone(),
                    lease_epoch: *ep,
                    lease_expires_at_ms: i64::MAX,
                    took_over_expired: false,
                    dirty_exec_in_flight: false,
                },
            ));
        }
        st.next_epoch += 1;
        let ep = st.next_epoch;
        st.leases.insert(key, (owner.into(), ep));
        Ok(WorkspaceLeaseAcquireResult::Acquired(
            crate::workspace_store_port::WorkspaceLeaseGrant {
                lease_owner: owner.into(),
                lease_epoch: ep,
                lease_expires_at_ms: i64::MAX,
                took_over_expired: false,
                dirty_exec_in_flight: false,
            },
        ))
    }
    async fn renew_lease(
        &self,
        t: &str,
        p: &str,
        w: &str,
        owner: &str,
        ep: i64,
        _: i64,
    ) -> SandboxProviderResult<Option<i64>> {
        let st = self.state.lock().unwrap();
        Ok(st
            .leases
            .get(&(t.into(), p.into(), w.into()))
            .filter(|(o, e)| o == owner && *e == ep)
            .map(|_| i64::MAX))
    }
    async fn release_lease(
        &self,
        t: &str,
        p: &str,
        w: &str,
        owner: &str,
        ep: i64,
    ) -> SandboxProviderResult<bool> {
        let mut st = self.state.lock().unwrap();
        let key = (t.into(), p.into(), w.into());
        if st
            .leases
            .get(&key)
            .is_some_and(|(o, e)| o == owner && *e == ep)
        {
            st.leases.remove(&key);
            return Ok(true);
        }
        Ok(false)
    }
    async fn set_dirty_exec(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: i64,
        _: bool,
    ) -> SandboxProviderResult<bool> {
        Ok(true)
    }
    async fn tx_record_create_intent(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: i64,
        _: &str,
    ) -> SandboxProviderResult<i64> {
        Ok(0)
    }
    async fn tx_commit_sandbox_attach(
        &self,
        _: CommitSandboxAttachSpec,
    ) -> SandboxProviderResult<()> {
        Ok(())
    }
    async fn tx_clear_create_intent_on_definite_rejection(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: i64,
        _: &str,
    ) -> SandboxProviderResult<bool> {
        Ok(true)
    }
    async fn tx_mark_reconciling(&self, _: MarkReconcilingSpec) -> SandboxProviderResult<bool> {
        Ok(true)
    }
    async fn tx_complete_reconcile_condition_a(
        &self,
        _: CompleteReconcileSpec,
    ) -> SandboxProviderResult<bool> {
        Ok(true)
    }
    async fn tx_admin_recover_reconciling(
        &self,
        t: &str,
        p: &str,
        w: &str,
        expected_intent_id: Option<&str>,
    ) -> SandboxProviderResult<bool> {
        let mut st = self.state.lock().unwrap();
        let key = (t.into(), p.into(), w.into());
        if st.leases.contains_key(&key) {
            return Ok(false);
        }
        let Some(ws) = st.workspaces.get_mut(&key) else {
            return Ok(false);
        };
        if ws.lifecycle_state != "reconciling"
            || ws.pending_create_intent_id.as_deref() != expected_intent_id
        {
            return Ok(false);
        }
        ws.lifecycle_state = "ready".into();
        ws.active_sandbox_id = None;
        ws.pending_create_intent_id = None;
        Ok(true)
    }
    async fn tx_clear_stale_active_sandbox(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: i64,
        _: &str,
    ) -> SandboxProviderResult<bool> {
        Ok(true)
    }
    async fn tx_update_active_sandbox_state(
        &self,
        _: UpdateActiveSandboxStateSpec,
    ) -> SandboxProviderResult<bool> {
        Ok(true)
    }
    async fn update_persistence_status(
        &self,
        _: PersistenceStatusUpdate,
    ) -> SandboxProviderResult<()> {
        Ok(())
    }
    async fn list_reconciling_workspaces(
        &self,
        _: i64,
    ) -> SandboxProviderResult<Vec<ReconcilingWorkspaceRecord>> {
        Ok(Vec::new())
    }
    async fn list_stale_provisioning_workspaces(
        &self,
        _: i64,
        _: i64,
    ) -> SandboxProviderResult<Vec<WorkspaceRecord>> {
        Ok(Vec::new())
    }
    async fn mark_deleting_and_enqueue_volume_gc(
        &self,
        t: &str,
        p: &str,
        w: &str,
        vol: &str,
        reason: &str,
    ) -> SandboxProviderResult<bool> {
        let mut st = self.state.lock().unwrap();
        let key = (t.into(), p.into(), w.into());
        let Some(ws) = st.workspaces.get_mut(&key) else {
            return Ok(false);
        };
        ws.lifecycle_state = "deleting".into();
        st.gc_queue.entry(key).or_insert(WorkspaceVolumeGcRecord {
            tenant_id: t.into(),
            project_id: p.into(),
            workspace_id: w.into(),
            cube_volume_id: vol.into(),
            reason: reason.into(),
            enqueued_at_ms: 1,
            last_attempt_ms: None,
            attempt_count: 0,
            last_error: None,
        });
        Ok(true)
    }
    async fn list_pending_volume_gc(
        &self,
        _: i64,
    ) -> SandboxProviderResult<Vec<WorkspaceVolumeGcRecord>> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .gc_queue
            .values()
            .cloned()
            .collect())
    }
    async fn record_volume_gc_attempt(
        &self,
        t: &str,
        p: &str,
        w: &str,
        _: &str,
        err: Option<&str>,
    ) -> SandboxProviderResult<bool> {
        let mut st = self.state.lock().unwrap();
        if let Some(row) = st.gc_queue.get_mut(&(t.into(), p.into(), w.into())) {
            row.attempt_count += 1;
            row.last_error = err.map(str::to_string);
            return Ok(true);
        }
        Ok(false)
    }
    async fn confirm_volume_deleted(
        &self,
        t: &str,
        p: &str,
        w: &str,
        _: &str,
    ) -> SandboxProviderResult<bool> {
        let mut st = self.state.lock().unwrap();
        let key = (t.into(), p.into(), w.into());
        st.gc_queue.remove(&key);
        if let Some(ws) = st.workspaces.get_mut(&key) {
            ws.lifecycle_state = "deleted".into();
            ws.active_sandbox_id = None;
            ws.pending_create_intent_id = None;
            return Ok(true);
        }
        Ok(false)
    }
    async fn get_volume_gc_entry(
        &self,
        t: &str,
        p: &str,
        w: &str,
    ) -> SandboxProviderResult<Option<WorkspaceVolumeGcRecord>> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .gc_queue
            .get(&(t.into(), p.into(), w.into()))
            .cloned())
    }
    async fn mark_workspace_deleted_no_volume(
        &self,
        t: &str,
        p: &str,
        w: &str,
        lease_owner: &str,
        lease_epoch: i64,
    ) -> SandboxProviderResult<bool> {
        let mut st = self.state.lock().unwrap();
        let key = (t.into(), p.into(), w.into());
        if st.leases.get(&key) != Some(&(lease_owner.to_string(), lease_epoch)) {
            return Err(SandboxProviderError::Conflict(
                "WORKSPACE_LEASE_FENCE_MISMATCH".into(),
            ));
        }
        if let Some(ws) = st.workspaces.get_mut(&key) {
            if ws.cube_volume_id.is_some() {
                return Err(SandboxProviderError::DurabilityViolation(
                    "durable volume must use 3-phase GC".into(),
                ));
            }
            if ws.pending_create_intent_id.is_some() {
                return Err(SandboxProviderError::Conflict(
                    "WORKSPACE_RECONCILING: unresolved pending_create_intent_id".into(),
                ));
            }
            ws.lifecycle_state = "deleted".into();
            ws.active_sandbox_id = None;
            return Ok(true);
        }
        Ok(false)
    }
    async fn record_vm_snapshot(
        &self,
        record: &WorkspaceVmSnapshotRecord,
    ) -> SandboxProviderResult<()> {
        if record.covers_external_volume {
            return Err(SandboxProviderError::DurabilityViolation(
                "covers_external_volume must be false".into(),
            ));
        }
        self.state.lock().unwrap().snapshots.push(record.clone());
        Ok(())
    }
    async fn list_vm_snapshots(
        &self,
        t: &str,
        p: &str,
        w: &str,
        _: i64,
    ) -> SandboxProviderResult<Vec<WorkspaceVmSnapshotRecord>> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .snapshots
            .iter()
            .filter(|s| s.tenant_id == t && s.project_id == p && s.workspace_id == w)
            .cloned()
            .collect())
    }
    async fn list_volume_versions(
        &self,
        t: &str,
        p: &str,
        w: &str,
        _: i64,
    ) -> SandboxProviderResult<Vec<WorkspaceVolumeVersionRecord>> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .versions
            .iter()
            .filter(|v| v.tenant_id == t && v.project_id == p && v.workspace_id == w)
            .cloned()
            .collect())
    }
}

#[derive(Default)]
pub(super) struct StubProviderState {
    pub(super) remote_sandboxes: Vec<SandboxInstance>,
    pub(super) delete_volume_in_use: bool,
    pub(super) deleted_volumes: Vec<String>,
    pub(super) destroyed_sandboxes: Vec<String>,
    pub(super) snapshot_backend: Option<String>,
    pub(super) snapshot_remote_status: RemotePersistenceStatus,
}

pub(super) struct StubCubeProvider {
    pub(super) state: Mutex<StubProviderState>,
}

impl StubCubeProvider {
    pub(super) fn new(st: StubProviderState) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(st),
        })
    }
}

#[async_trait]
impl CloudSandboxProvider for StubCubeProvider {
    fn provider_id(&self) -> &str {
        "cubesandbox"
    }
    fn display_name(&self) -> &str {
        "CubeSandbox Stub"
    }
    fn capabilities(&self) -> SandboxProviderCapabilities {
        SandboxProviderCapabilities {
            hardware_isolated: true,
            supports_pause_resume: true,
            supports_snapshots: true,
            supports_remote_fs: true,
            supports_persistent_session: true,
            supports_volumes: true,
            supports_durable_workspace: true,
            ..Default::default()
        }
    }
    async fn health_check(&self) -> SandboxProviderResult<ProviderHealth> {
        Ok(ProviderHealth {
            provider_id: "cubesandbox".into(),
            healthy: true,
            latency_ms: 1,
            message: "ok".into(),
        })
    }
    async fn create_sandbox(&self, _: SandboxCreateSpec) -> SandboxProviderResult<SandboxInstance> {
        unreachable!()
    }
    async fn get_sandbox(&self, _: &str) -> SandboxProviderResult<Option<SandboxInstance>> {
        Ok(None)
    }
    async fn pause_sandbox(&self, _: &str) -> SandboxProviderResult<()> {
        Ok(())
    }
    async fn resume_sandbox(&self, _: &str) -> SandboxProviderResult<SandboxInstance> {
        unreachable!()
    }
    async fn destroy_sandbox(&self, sandbox_id: &str) -> SandboxProviderResult<()> {
        let mut st = self.state.lock().unwrap();
        st.destroyed_sandboxes.push(sandbox_id.into());
        st.remote_sandboxes.retain(|s| s.sandbox_id != sandbox_id);
        Ok(())
    }
    async fn list_sandboxes(&self, _: Option<&str>) -> SandboxProviderResult<Vec<SandboxInstance>> {
        Ok(self.state.lock().unwrap().remote_sandboxes.clone())
    }
    async fn list_remote_sandboxes(&self) -> SandboxProviderResult<Vec<SandboxInstance>> {
        Ok(self.state.lock().unwrap().remote_sandboxes.clone())
    }
    async fn delete_volume(&self, volume_id: &str) -> SandboxProviderResult<()> {
        let mut st = self.state.lock().unwrap();
        if st.delete_volume_in_use {
            return Err(SandboxProviderError::VolumeInUse(volume_id.into()));
        }
        st.deleted_volumes.push(volume_id.into());
        Ok(())
    }
    async fn create_vm_snapshot(
        &self,
        sandbox_id: &str,
        spec: VmSnapshotCreateSpec,
    ) -> SandboxProviderResult<VmSnapshotInfo> {
        let st = self.state.lock().unwrap();
        Ok(VmSnapshotInfo {
            snapshot_id: spec.name.unwrap_or_else(|| "snap-1".into()),
            name: None,
            sandbox_id: Some(sandbox_id.into()),
            mode: spec.mode,
            backend: st.snapshot_backend.clone(),
            remote_status: st.snapshot_remote_status,
            covers_external_volume: false,
            volume_mounts: vec![VolumeMountSpec {
                volume_id: "ws-000000000001-vol1".into(),
                mount_path: "/workspace".into(),
                read_only: false,
            }],
            expires_at_ms: None,
            created_at_ms: Some(1234),
        })
    }
    async fn exec(
        &self,
        _: &str,
        _: SandboxExecRequest,
    ) -> SandboxProviderResult<SandboxExecResult> {
        unreachable!()
    }
    async fn fs_op(&self, _: &str, _: SandboxFsRequest) -> SandboxProviderResult<SandboxFsResult> {
        unreachable!()
    }
}
