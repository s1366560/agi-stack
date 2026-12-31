//! Shared in-memory `WorkspaceCoordinationPort` + `SandboxTokenSecretPort` stub
//! for non-ignored RFC 0002 loopback wire integration tests.

#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agistack_runtime::{SandboxExecRequest, SandboxExecResult, SandboxFsRequest, SandboxFsResult};
use agistack_sandbox_provider::{
    CloudSandboxProvider, CommitSandboxAttachSpec, CompleteReconcileSpec, CreateWorkspaceSpec,
    MarkReconcilingSpec, PersistenceStatusUpdate, ProviderHealth, ReconcilingWorkspaceRecord,
    SandboxCreateSpec, SandboxInstance, SandboxProviderCapabilities, SandboxProviderError,
    SandboxProviderResult, SandboxTokenSecretPort, UpdateActiveSandboxStateSpec,
    WorkspaceActorContext, WorkspaceCoordinationPort, WorkspaceLeaseAcquireResult,
    WorkspaceLeaseGrant, WorkspaceRecord, WorkspaceSessionBinding, WorkspaceVmSnapshotRecord,
    WorkspaceVolumeGcRecord, WorkspaceVolumeVersionRecord,
};
use async_trait::async_trait;

pub struct CountingDindProvider {
    pub create_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl CloudSandboxProvider for CountingDindProvider {
    fn provider_id(&self) -> &str {
        "docker"
    }
    fn display_name(&self) -> &str {
        "Docker DinD Fallback"
    }
    fn capabilities(&self) -> SandboxProviderCapabilities {
        SandboxProviderCapabilities::default()
    }
    async fn health_check(&self) -> SandboxProviderResult<ProviderHealth> {
        Ok(ProviderHealth {
            provider_id: "docker".into(),
            healthy: true,
            latency_ms: 1,
            message: "mock dind".into(),
        })
    }
    async fn create_sandbox(&self, _: SandboxCreateSpec) -> SandboxProviderResult<SandboxInstance> {
        self.create_calls.fetch_add(1, Ordering::SeqCst);
        unreachable!("WS-V4: durable mode MUST NEVER fall back to DinD!")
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
    async fn destroy_sandbox(&self, _: &str) -> SandboxProviderResult<()> {
        Ok(())
    }
    async fn list_sandboxes(&self, _: Option<&str>) -> SandboxProviderResult<Vec<SandboxInstance>> {
        Ok(Vec::new())
    }
    async fn get_sandbox(&self, _: &str) -> SandboxProviderResult<Option<SandboxInstance>> {
        Ok(None)
    }
}

#[derive(Default)]
pub struct InMemoryTokenVault {
    pub tokens: Mutex<HashMap<(String, String), String>>,
}

#[async_trait]
impl SandboxTokenSecretPort for InMemoryTokenVault {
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
pub struct SharedCoordState {
    pub workspaces: HashMap<(String, String, String), WorkspaceRecord>,
    pub bindings: HashMap<(String, String, String), WorkspaceSessionBinding>,
    pub leases: HashMap<(String, String, String), (String, i64)>,
    pub gc_queue: HashMap<(String, String, String), WorkspaceVolumeGcRecord>,
    pub snapshots: Vec<WorkspaceVmSnapshotRecord>,
    pub versions: Vec<WorkspaceVolumeVersionRecord>,
    pub next_epoch: i64,
    pub workspace_read_barrier: Option<Arc<tokio::sync::Barrier>>,
}

pub struct SharedInMemoryCoordinator {
    replica_id: String,
    project_id: String,
    state: Arc<Mutex<SharedCoordState>>,
    vault: Arc<InMemoryTokenVault>,
}

impl SharedInMemoryCoordinator {
    pub fn new(
        replica_id: &str,
        project_id: &str,
        state: Arc<Mutex<SharedCoordState>>,
        vault: Arc<InMemoryTokenVault>,
    ) -> Arc<Self> {
        Arc::new(Self {
            replica_id: replica_id.into(),
            project_id: project_id.into(),
            state,
            vault,
        })
    }
}

#[async_trait]
impl WorkspaceCoordinationPort for SharedInMemoryCoordinator {
    fn replica_id(&self) -> &str {
        &self.replica_id
    }

    fn default_project_id(&self) -> &str {
        &self.project_id
    }

    fn token_vault(&self) -> &dyn SandboxTokenSecretPort {
        self.vault.as_ref()
    }

    async fn find_workspace_for_session(
        &self,
        tenant_id: &str,
        project_id: &str,
        session_id: &str,
    ) -> SandboxProviderResult<Option<(WorkspaceRecord, WorkspaceSessionBinding)>> {
        let st = self.state.lock().unwrap();
        let Some(b) = st
            .bindings
            .get(&(tenant_id.into(), project_id.into(), session_id.into()))
            .cloned()
        else {
            return Ok(None);
        };
        let ws = st
            .workspaces
            .get(&(tenant_id.into(), project_id.into(), b.workspace_id.clone()))
            .cloned();
        Ok(ws.map(|w| (w, b)))
    }

    async fn get_workspace(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
    ) -> SandboxProviderResult<Option<WorkspaceRecord>> {
        let barrier = self.state.lock().unwrap().workspace_read_barrier.take();
        if let Some(barrier) = barrier {
            barrier.wait().await;
            barrier.wait().await;
        }
        Ok(self
            .state
            .lock()
            .unwrap()
            .workspaces
            .get(&(tenant_id.into(), project_id.into(), workspace_id.into()))
            .cloned())
    }

    async fn get_workspace_for_actor(
        &self,
        actor: &WorkspaceActorContext,
        workspace_id: &str,
    ) -> SandboxProviderResult<Option<WorkspaceRecord>> {
        Ok(self
            .get_workspace(&actor.tenant_id, &actor.project_id, workspace_id)
            .await?
            .filter(|ws| actor.can_read(ws)))
    }

    async fn list_workspaces_for_actor(
        &self,
        actor: &WorkspaceActorContext,
        limit: i64,
    ) -> SandboxProviderResult<Vec<WorkspaceRecord>> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .workspaces
            .values()
            .filter(|ws| ws.lifecycle_state != "deleted" && actor.can_read(ws))
            .take(limit.clamp(1, 500) as usize)
            .cloned()
            .collect())
    }

    async fn create_workspace(
        &self,
        spec: CreateWorkspaceSpec,
    ) -> SandboxProviderResult<WorkspaceRecord> {
        let mut st = self.state.lock().unwrap();
        let row = WorkspaceRecord {
            tenant_id: spec.tenant_id.clone(),
            project_id: spec.project_id.clone(),
            workspace_id: spec.workspace_id.clone(),
            owner_user_id: spec.owner_user_id,
            name: spec.name,
            visibility: spec.visibility,
            provider_id: spec.provider_id,
            persistence_mode: spec.persistence_mode,
            cube_volume_id: spec.cube_volume_id,
            volume_driver: spec.volume_driver,
            mount_path: spec.mount_path,
            writeback_mode: spec.writeback_mode,
            active_sandbox_id: None,
            active_sandbox_state: None,
            active_sandbox_backend: None,
            active_pause_snapshot_id: None,
            active_pause_remote_status: None,
            pending_create_intent_id: None,
            pending_create_lease_epoch: None,
            pending_create_started_at_ms: None,
            lifecycle_state: spec.lifecycle_state,
            persistence_status: spec.persistence_status,
            quota_max_bytes: spec.quota_max_bytes,
            created_at_ms: 1000,
            updated_at_ms: 1000,
        };
        st.workspaces.insert(
            (spec.tenant_id, spec.project_id, spec.workspace_id),
            row.clone(),
        );
        Ok(row)
    }

    async fn mark_workspace_ready(&self, t: &str, p: &str, w: &str) -> SandboxProviderResult<bool> {
        let mut st = self.state.lock().unwrap();
        if let Some(ws) = st.workspaces.get_mut(&(t.into(), p.into(), w.into())) {
            ws.lifecycle_state = "ready".into();
            return Ok(true);
        }
        Ok(false)
    }

    async fn mark_workspace_failed(
        &self,
        t: &str,
        p: &str,
        w: &str,
    ) -> SandboxProviderResult<bool> {
        let mut st = self.state.lock().unwrap();
        if let Some(ws) = st.workspaces.get_mut(&(t.into(), p.into(), w.into())) {
            ws.lifecycle_state = "failed".into();
            return Ok(true);
        }
        Ok(false)
    }

    async fn upsert_session_binding(
        &self,
        binding: WorkspaceSessionBinding,
    ) -> SandboxProviderResult<()> {
        self.state.lock().unwrap().bindings.insert(
            (
                binding.tenant_id.clone(),
                binding.project_id.clone(),
                binding.session_id.clone(),
            ),
            binding,
        );
        Ok(())
    }

    async fn claim_initial_session_binding(
        &self,
        binding: WorkspaceSessionBinding,
    ) -> SandboxProviderResult<(WorkspaceSessionBinding, bool)> {
        let mut st = self.state.lock().unwrap();
        let key = (
            binding.tenant_id.clone(),
            binding.project_id.clone(),
            binding.session_id.clone(),
        );
        if let Some(existing) = st.bindings.get(&key).cloned() {
            return Ok((existing, false));
        }
        st.bindings.insert(key, binding.clone());
        Ok((binding, true))
    }

    async fn acquire_lease(
        &self,
        t: &str,
        p: &str,
        w: &str,
        holder: &str,
        _ttl_ms: i64,
    ) -> SandboxProviderResult<WorkspaceLeaseAcquireResult> {
        let mut st = self.state.lock().unwrap();
        let key = (t.into(), p.into(), w.into());
        if let Some((cur, epoch)) = st.leases.get(&key) {
            if cur != holder {
                return Ok(WorkspaceLeaseAcquireResult::Held {
                    owner: cur.clone(),
                    lease_expires_at_ms: i64::MAX,
                });
            }
            return Ok(WorkspaceLeaseAcquireResult::Acquired(WorkspaceLeaseGrant {
                lease_owner: cur.clone(),
                lease_epoch: *epoch,
                lease_expires_at_ms: i64::MAX,
                took_over_expired: false,
                dirty_exec_in_flight: false,
            }));
        }
        st.next_epoch += 1;
        let epoch = st.next_epoch;
        st.leases.insert(key, (holder.into(), epoch));
        Ok(WorkspaceLeaseAcquireResult::Acquired(WorkspaceLeaseGrant {
            lease_owner: holder.into(),
            lease_epoch: epoch,
            lease_expires_at_ms: i64::MAX,
            took_over_expired: false,
            dirty_exec_in_flight: false,
        }))
    }

    async fn renew_lease(
        &self,
        t: &str,
        p: &str,
        w: &str,
        holder: &str,
        epoch: i64,
        _ttl_ms: i64,
    ) -> SandboxProviderResult<Option<i64>> {
        let st = self.state.lock().unwrap();
        Ok(st
            .leases
            .get(&(t.into(), p.into(), w.into()))
            .filter(|(h, e)| h == holder && *e == epoch)
            .map(|_| i64::MAX))
    }

    async fn release_lease(
        &self,
        t: &str,
        p: &str,
        w: &str,
        holder: &str,
        epoch: i64,
    ) -> SandboxProviderResult<bool> {
        let mut st = self.state.lock().unwrap();
        let key = (t.into(), p.into(), w.into());
        if st
            .leases
            .get(&key)
            .is_some_and(|(h, e)| h == holder && *e == epoch)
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
        t: &str,
        p: &str,
        w: &str,
        _: &str,
        epoch: i64,
        intent_id: &str,
    ) -> SandboxProviderResult<i64> {
        let mut st = self.state.lock().unwrap();
        let ws = st
            .workspaces
            .get_mut(&(t.into(), p.into(), w.into()))
            .ok_or_else(|| SandboxProviderError::NotFound("workspace missing".into()))?;
        if ws.lifecycle_state == "reconciling" || ws.pending_create_intent_id.is_some() {
            return Err(SandboxProviderError::Conflict(
                "WORKSPACE_RECONCILING: pending create intent active".into(),
            ));
        }
        ws.pending_create_intent_id = Some(intent_id.into());
        ws.pending_create_lease_epoch = Some(epoch);
        Ok(epoch)
    }

    async fn tx_commit_sandbox_attach(
        &self,
        spec: CommitSandboxAttachSpec,
    ) -> SandboxProviderResult<()> {
        let mut st = self.state.lock().unwrap();
        let ws = st
            .workspaces
            .get_mut(&(spec.tenant_id, spec.project_id, spec.workspace_id))
            .ok_or_else(|| SandboxProviderError::NotFound("workspace missing".into()))?;
        ws.active_sandbox_id = Some(spec.sandbox_id);
        ws.active_sandbox_state = Some(spec.sandbox_state);
        ws.active_sandbox_backend = spec.sandbox_backend;
        ws.pending_create_intent_id = None;
        ws.pending_create_lease_epoch = None;
        ws.lifecycle_state = "attached".into();
        Ok(())
    }

    async fn tx_clear_create_intent_on_definite_rejection(
        &self,
        t: &str,
        p: &str,
        w: &str,
        _: &str,
        _: i64,
        _: &str,
    ) -> SandboxProviderResult<bool> {
        let mut st = self.state.lock().unwrap();
        if let Some(ws) = st.workspaces.get_mut(&(t.into(), p.into(), w.into())) {
            ws.pending_create_intent_id = None;
            ws.pending_create_lease_epoch = None;
            return Ok(true);
        }
        Ok(false)
    }

    async fn tx_mark_reconciling(&self, spec: MarkReconcilingSpec) -> SandboxProviderResult<bool> {
        let mut st = self.state.lock().unwrap();
        if let Some(ws) =
            st.workspaces
                .get_mut(&(spec.tenant_id, spec.project_id, spec.workspace_id))
        {
            ws.lifecycle_state = "reconciling".into();
            ws.persistence_status = "interrupted".into();
            return Ok(true);
        }
        Ok(false)
    }

    async fn tx_complete_reconcile_condition_a(
        &self,
        spec: CompleteReconcileSpec,
    ) -> SandboxProviderResult<bool> {
        let mut st = self.state.lock().unwrap();
        if let Some(ws) =
            st.workspaces
                .get_mut(&(spec.tenant_id, spec.project_id, spec.workspace_id))
        {
            ws.lifecycle_state = "ready".into();
            ws.active_sandbox_id = None;
            ws.pending_create_intent_id = None;
            return Ok(true);
        }
        Ok(false)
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
        t: &str,
        p: &str,
        w: &str,
        _: &str,
        _: i64,
        _: &str,
    ) -> SandboxProviderResult<bool> {
        let mut st = self.state.lock().unwrap();
        if let Some(ws) = st.workspaces.get_mut(&(t.into(), p.into(), w.into())) {
            ws.active_sandbox_id = None;
            ws.lifecycle_state = "ready".into();
            return Ok(true);
        }
        Ok(false)
    }

    async fn tx_update_active_sandbox_state(
        &self,
        spec: UpdateActiveSandboxStateSpec,
    ) -> SandboxProviderResult<bool> {
        let mut st = self.state.lock().unwrap();
        if let Some(ws) =
            st.workspaces
                .get_mut(&(spec.tenant_id, spec.project_id, spec.workspace_id))
        {
            ws.active_sandbox_state = Some(spec.sandbox_state);
            return Ok(true);
        }
        Ok(false)
    }

    async fn update_persistence_status(
        &self,
        spec: PersistenceStatusUpdate,
    ) -> SandboxProviderResult<()> {
        let mut st = self.state.lock().unwrap();
        if let Some(ws) =
            st.workspaces
                .get_mut(&(spec.tenant_id, spec.project_id, spec.workspace_id))
        {
            ws.persistence_status = spec.persistence_status;
            ws.active_pause_snapshot_id = spec.active_pause_snapshot_id;
            ws.active_pause_remote_status = spec.active_pause_remote_status;
        }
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
            enqueued_at_ms: 1000,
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
        last_error: Option<&str>,
    ) -> SandboxProviderResult<bool> {
        let mut st = self.state.lock().unwrap();
        if let Some(entry) = st.gc_queue.get_mut(&(t.into(), p.into(), w.into())) {
            entry.attempt_count += 1;
            entry.last_error = last_error.map(str::to_string);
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

    async fn record_vm_snapshot(
        &self,
        record: &WorkspaceVmSnapshotRecord,
    ) -> SandboxProviderResult<()> {
        if record.covers_external_volume {
            return Err(SandboxProviderError::DurabilityViolation(
                "VM snapshots MUST NOT claim covers_external_volume=true".into(),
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
        limit: i64,
    ) -> SandboxProviderResult<Vec<WorkspaceVmSnapshotRecord>> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .snapshots
            .iter()
            .filter(|s| s.tenant_id == t && s.project_id == p && s.workspace_id == w)
            .take(limit.clamp(1, 500) as usize)
            .cloned()
            .collect())
    }

    async fn record_volume_version(
        &self,
        record: &WorkspaceVolumeVersionRecord,
    ) -> SandboxProviderResult<()> {
        self.state.lock().unwrap().versions.push(record.clone());
        Ok(())
    }

    async fn list_volume_versions(
        &self,
        t: &str,
        p: &str,
        w: &str,
        limit: i64,
    ) -> SandboxProviderResult<Vec<WorkspaceVolumeVersionRecord>> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .versions
            .iter()
            .filter(|v| v.tenant_id == t && v.project_id == p && v.workspace_id == w)
            .take(limit.clamp(1, 500) as usize)
            .cloned()
            .collect())
    }
}
