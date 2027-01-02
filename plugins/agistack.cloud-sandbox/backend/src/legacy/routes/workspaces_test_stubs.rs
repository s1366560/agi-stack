use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agistack_runtime::{SandboxExecRequest, SandboxExecResult, SandboxFsRequest, SandboxFsResult};
use agistack_sandbox_provider::{
    CloudSandboxProvider, CommitSandboxAttachSpec, CompleteReconcileSpec, CreateWorkspaceSpec,
    MarkReconcilingSpec, PersistenceStatusUpdate, ProviderHealth, ReconcilingWorkspaceRecord,
    RemotePersistenceStatus, SandboxCreateSpec, SandboxInstance, SandboxProviderCapabilities,
    SandboxProviderError, SandboxProviderResult, SandboxTokenSecretPort,
    UpdateActiveSandboxStateSpec, VmSnapshotCreateSpec, VmSnapshotInfo, VolumeMountSpec,
    WorkspaceActorContext, WorkspaceCoordinationPort, WorkspaceLeaseAcquireResult, WorkspaceRecord,
    WorkspaceSessionBinding, WorkspaceVmSnapshotRecord, WorkspaceVolumeGcRecord,
    WorkspaceVolumeVersionRecord,
};
use async_trait::async_trait;

#[derive(Default)]
pub(super) struct MemVault {
    pub(super) tokens: Mutex<HashMap<(String, String), String>>,
}

#[async_trait]
impl SandboxTokenSecretPort for MemVault {
    async fn save_token(&self, t: &str, s: &str, tok: &str) -> SandboxProviderResult<()> {
        self.tokens
            .lock()
            .unwrap()
            .insert((t.into(), s.into()), tok.into());
        Ok(())
    }
    async fn load_token(&self, t: &str, s: &str) -> SandboxProviderResult<Option<String>> {
        Ok(self
            .tokens
            .lock()
            .unwrap()
            .get(&(t.into(), s.into()))
            .cloned())
    }
    async fn delete_token(&self, t: &str, s: &str) -> SandboxProviderResult<()> {
        self.tokens.lock().unwrap().remove(&(t.into(), s.into()));
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct MemCoordState {
    pub(super) workspaces: HashMap<(String, String, String), WorkspaceRecord>,
    pub(super) leases: HashMap<(String, String, String), (String, i64)>,
    pub(super) next_epoch: i64,
    pub(super) gc: HashMap<(String, String, String), WorkspaceVolumeGcRecord>,
    pub(super) snaps: Vec<WorkspaceVmSnapshotRecord>,
    pub(super) versions: Vec<WorkspaceVolumeVersionRecord>,
}

pub(super) struct MemCoordinator {
    pub(super) state: Mutex<MemCoordState>,
    pub(super) vault: MemVault,
}

impl MemCoordinator {
    pub(super) fn new(list: Vec<WorkspaceRecord>) -> Arc<Self> {
        let mut st = MemCoordState::default();
        for w in list {
            st.workspaces.insert(
                (
                    w.tenant_id.clone(),
                    w.project_id.clone(),
                    w.workspace_id.clone(),
                ),
                w,
            );
        }
        Arc::new(Self {
            state: Mutex::new(st),
            vault: MemVault::default(),
        })
    }
}

#[async_trait]
impl WorkspaceCoordinationPort for MemCoordinator {
    fn replica_id(&self) -> &str {
        "pod-a"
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
                agistack_sandbox_provider::WorkspaceLeaseGrant {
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
            agistack_sandbox_provider::WorkspaceLeaseGrant {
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
        ws.pending_create_intent_id = None;
        ws.active_sandbox_id = None;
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
        let k = (t.into(), p.into(), w.into());
        if let Some(ws) = st.workspaces.get_mut(&k) {
            ws.lifecycle_state = "deleting".into();
            st.gc.entry(k).or_insert(WorkspaceVolumeGcRecord {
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
            return Ok(true);
        }
        Ok(false)
    }
    async fn list_pending_volume_gc(
        &self,
        _: i64,
    ) -> SandboxProviderResult<Vec<WorkspaceVolumeGcRecord>> {
        Ok(self.state.lock().unwrap().gc.values().cloned().collect())
    }
    async fn record_volume_gc_attempt(
        &self,
        t: &str,
        p: &str,
        w: &str,
        _: &str,
        err: Option<&str>,
    ) -> SandboxProviderResult<bool> {
        if let Some(row) = self
            .state
            .lock()
            .unwrap()
            .gc
            .get_mut(&(t.into(), p.into(), w.into()))
        {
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
        let k = (t.into(), p.into(), w.into());
        st.gc.remove(&k);
        if let Some(ws) = st.workspaces.get_mut(&k) {
            ws.lifecycle_state = "deleted".into();
            ws.active_sandbox_id = None;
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
            .gc
            .get(&(t.into(), p.into(), w.into()))
            .cloned())
    }
    async fn mark_workspace_deleted_no_volume(
        &self,
        t: &str,
        p: &str,
        w: &str,
        _lease_owner: &str,
        _lease_epoch: i64,
    ) -> SandboxProviderResult<bool> {
        if let Some(ws) =
            self.state
                .lock()
                .unwrap()
                .workspaces
                .get_mut(&(t.into(), p.into(), w.into()))
        {
            ws.lifecycle_state = "deleted".into();
            return Ok(true);
        }
        Ok(false)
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
            .snaps
            .iter()
            .filter(|s| s.tenant_id == t && s.project_id == p && s.workspace_id == w)
            .cloned()
            .collect())
    }
    async fn record_vm_snapshot(
        &self,
        rec: &WorkspaceVmSnapshotRecord,
    ) -> SandboxProviderResult<()> {
        if rec.covers_external_volume {
            return Err(SandboxProviderError::DurabilityViolation(
                "covers_external_volume must be false".into(),
            ));
        }
        self.state.lock().unwrap().snaps.push(rec.clone());
        Ok(())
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
    async fn record_volume_version(
        &self,
        rec: &WorkspaceVolumeVersionRecord,
    ) -> SandboxProviderResult<()> {
        self.state.lock().unwrap().versions.push(rec.clone());
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct FakeCubeState {
    pub(super) remote_sandboxes: Vec<SandboxInstance>,
    pub(super) delete_volume_in_use: bool,
    pub(super) snap_backend: Option<String>,
    pub(super) snap_remote: RemotePersistenceStatus,
}

pub(super) struct FakeCubeProvider {
    pub(super) state: Mutex<FakeCubeState>,
}

impl FakeCubeProvider {
    pub(super) fn new(st: FakeCubeState) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(st),
        })
    }
}

#[async_trait]
impl CloudSandboxProvider for FakeCubeProvider {
    fn provider_id(&self) -> &str {
        "cubesandbox"
    }
    fn display_name(&self) -> &str {
        "Fake Cube"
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
    async fn destroy_sandbox(&self, id: &str) -> SandboxProviderResult<()> {
        self.state
            .lock()
            .unwrap()
            .remote_sandboxes
            .retain(|s| s.sandbox_id != id);
        Ok(())
    }
    async fn list_sandboxes(&self, _: Option<&str>) -> SandboxProviderResult<Vec<SandboxInstance>> {
        Ok(self.state.lock().unwrap().remote_sandboxes.clone())
    }
    async fn list_remote_sandboxes(&self) -> SandboxProviderResult<Vec<SandboxInstance>> {
        Ok(self.state.lock().unwrap().remote_sandboxes.clone())
    }
    async fn delete_volume(&self, vol: &str) -> SandboxProviderResult<()> {
        if self.state.lock().unwrap().delete_volume_in_use {
            return Err(SandboxProviderError::VolumeInUse(vol.into()));
        }
        Ok(())
    }
    async fn create_vm_snapshot(
        &self,
        sbx: &str,
        spec: VmSnapshotCreateSpec,
    ) -> SandboxProviderResult<VmSnapshotInfo> {
        let st = self.state.lock().unwrap();
        Ok(VmSnapshotInfo {
            snapshot_id: spec.name.unwrap_or_else(|| "snap-generated".into()),
            name: None,
            sandbox_id: Some(sbx.into()),
            mode: spec.mode,
            backend: st.snap_backend.clone(),
            remote_status: st.snap_remote,
            covers_external_volume: false,
            volume_mounts: vec![VolumeMountSpec {
                volume_id: "ws-000000000001-vol1".into(),
                mount_path: "/workspace".into(),
                read_only: false,
            }],
            expires_at_ms: None,
            created_at_ms: Some(100),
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
