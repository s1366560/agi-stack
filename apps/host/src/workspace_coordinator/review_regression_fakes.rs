//! Targeted offline regression tests for PR-5A review findings C1, I1, I4, I5, and M1.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agistack_core::ports::CoreError;
use agistack_sandbox_provider::workspace_store_port::{
    CommitSandboxAttachSpec, CompleteReconcileSpec, CreateWorkspaceSpec, MarkReconcilingSpec,
    PersistenceStatusUpdate, ReconcilingWorkspaceRecord, SandboxTokenSecretPort,
    UpdateActiveSandboxStateSpec, WorkspaceCoordinationPort, WorkspaceLeaseAcquireResult,
    WorkspaceLeaseGrant, WorkspaceRecord, WorkspaceSessionBinding, WorkspaceVolumeGcRecord,
};
use agistack_sandbox_provider::{SandboxProviderError, SandboxProviderResult};
use async_trait::async_trait;

use super::super::map_core_err;

#[derive(Default)]
pub(super) struct FaultyTokenVault {
    tokens: Mutex<HashMap<(String, String), String>>,
    pub(super) fail_save: AtomicBool,
}

#[async_trait]
impl SandboxTokenSecretPort for FaultyTokenVault {
    async fn save_token(
        &self,
        tenant_id: &str,
        sandbox_id: &str,
        token: &str,
    ) -> SandboxProviderResult<()> {
        if self.fail_save.load(Ordering::SeqCst) {
            return Err(SandboxProviderError::Execution(
                "vault write failure".into(),
            ));
        }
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

#[derive(Clone)]
pub(super) struct LeaseSlot {
    pub(super) owner: Option<String>,
    pub(super) epoch: i64,
    expires_at: Option<Instant>,
    pub(super) dirty_exec_in_flight: bool,
}

#[derive(Default)]
pub(super) struct FakeCoordState {
    pub(super) workspaces: HashMap<(String, String, String), WorkspaceRecord>,
    pub(super) leases: HashMap<(String, String, String), LeaseSlot>,
    bindings: HashMap<(String, String, String), WorkspaceSessionBinding>,
    pub(super) renew_count: usize,
    pub(super) release_count: usize,
    pub(super) fail_commit_expired: bool,
    pub(super) last_acquire_owner: Option<String>,
}

pub(super) struct FakeCoordinator {
    pub(super) state: Arc<Mutex<FakeCoordState>>,
    pub(super) vault: Arc<FaultyTokenVault>,
    replica: String,
    ttl_ms: i64,
    provider_fencing: bool,
}

impl FakeCoordinator {
    pub(super) fn new(ttl_ms: i64, provider_fencing: bool) -> Arc<Self> {
        Arc::new(Self {
            state: Arc::new(Mutex::new(FakeCoordState::default())),
            vault: Arc::new(FaultyTokenVault::default()),
            replica: "pod-reg".into(),
            ttl_ms,
            provider_fencing,
        })
    }

    pub(super) fn as_peer(&self, replica_id: &str) -> Arc<Self> {
        Arc::new(Self {
            state: Arc::clone(&self.state),
            vault: Arc::clone(&self.vault),
            replica: replica_id.into(),
            ttl_ms: self.ttl_ms,
            provider_fencing: self.provider_fencing,
        })
    }
}

#[async_trait]
impl WorkspaceCoordinationPort for FakeCoordinator {
    fn replica_id(&self) -> &str {
        &self.replica
    }
    fn default_project_id(&self) -> &str {
        "proj-reg"
    }
    fn lease_ttl_ms(&self) -> i64 {
        self.ttl_ms
    }
    fn provider_enforced_fencing(&self) -> bool {
        self.provider_fencing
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
        let s = self.state.lock().unwrap();
        let Some(b) = s
            .bindings
            .get(&(tenant_id.into(), project_id.into(), session_id.into()))
            .cloned()
        else {
            return Ok(None);
        };
        let Some(w) = s
            .workspaces
            .get(&(tenant_id.into(), project_id.into(), b.workspace_id.clone()))
            .cloned()
        else {
            return Ok(None);
        };
        Ok(Some((w, b)))
    }

    async fn get_workspace(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
    ) -> SandboxProviderResult<Option<WorkspaceRecord>> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .workspaces
            .get(&(tenant_id.into(), project_id.into(), workspace_id.into()))
            .cloned())
    }

    async fn create_workspace(
        &self,
        spec: CreateWorkspaceSpec,
    ) -> SandboxProviderResult<WorkspaceRecord> {
        let mut s = self.state.lock().unwrap();
        let key = (
            spec.tenant_id.clone(),
            spec.project_id.clone(),
            spec.workspace_id.clone(),
        );
        let ws = WorkspaceRecord {
            tenant_id: spec.tenant_id,
            project_id: spec.project_id,
            workspace_id: spec.workspace_id,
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
            created_at_ms: 1,
            updated_at_ms: 1,
        };
        s.workspaces.insert(key.clone(), ws.clone());
        s.leases.entry(key).or_insert(LeaseSlot {
            owner: None,
            epoch: 0,
            expires_at: None,
            dirty_exec_in_flight: false,
        });
        Ok(ws)
    }

    async fn mark_workspace_ready(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
    ) -> SandboxProviderResult<bool> {
        let mut s = self.state.lock().unwrap();
        if let Some(ws) =
            s.workspaces
                .get_mut(&(tenant_id.into(), project_id.into(), workspace_id.into()))
        {
            ws.lifecycle_state = "ready".into();
            return Ok(true);
        }
        Ok(false)
    }

    async fn mark_workspace_failed(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
    ) -> SandboxProviderResult<bool> {
        let mut s = self.state.lock().unwrap();
        if let Some(ws) =
            s.workspaces
                .get_mut(&(tenant_id.into(), project_id.into(), workspace_id.into()))
        {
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
        let mut s = self.state.lock().unwrap();
        let key = (
            binding.tenant_id.clone(),
            binding.project_id.clone(),
            binding.session_id.clone(),
        );
        if let Some(existing) = s.bindings.get(&key).cloned() {
            return Ok((existing, false));
        }
        s.bindings.insert(key, binding.clone());
        Ok((binding, true))
    }

    async fn acquire_lease(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        owner: &str,
        ttl_ms: i64,
    ) -> SandboxProviderResult<WorkspaceLeaseAcquireResult> {
        let mut s = self.state.lock().unwrap();
        let key = (tenant_id.into(), project_id.into(), workspace_id.into());
        s.last_acquire_owner = Some(owner.into());
        let slot = s.leases.entry(key).or_insert(LeaseSlot {
            owner: None,
            epoch: 0,
            expires_at: None,
            dirty_exec_in_flight: false,
        });
        let now = Instant::now();
        if let Some(ref cur) = slot.owner {
            if cur != owner && slot.expires_at.is_some_and(|exp| exp > now) {
                return Ok(WorkspaceLeaseAcquireResult::Held {
                    owner: cur.clone(),
                    lease_expires_at_ms: 9_999,
                });
            }
        }
        let took_over_expired = slot.owner.is_some() && slot.expires_at.is_some_and(|e| e <= now);
        let prev_dirty = slot.dirty_exec_in_flight;
        slot.owner = Some(owner.into());
        slot.epoch += 1;
        slot.expires_at = Some(now + Duration::from_millis(ttl_ms.max(100) as u64));
        Ok(WorkspaceLeaseAcquireResult::Acquired(WorkspaceLeaseGrant {
            lease_owner: owner.into(),
            lease_epoch: slot.epoch,
            lease_expires_at_ms: 9_999,
            took_over_expired,
            dirty_exec_in_flight: prev_dirty,
        }))
    }

    async fn renew_lease(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        owner: &str,
        epoch: i64,
        ttl_ms: i64,
    ) -> SandboxProviderResult<Option<i64>> {
        let mut s = self.state.lock().unwrap();
        let key = (tenant_id.into(), project_id.into(), workspace_id.into());
        let now = Instant::now();
        let ok = s.leases.get_mut(&key).is_some_and(|slot| {
            if slot.owner.as_deref() == Some(owner)
                && slot.epoch == epoch
                && slot.expires_at.is_some_and(|exp| exp > now)
            {
                slot.expires_at = Some(now + Duration::from_millis(ttl_ms.max(100) as u64));
                true
            } else {
                false
            }
        });
        if ok {
            s.renew_count += 1;
            Ok(Some(9_999))
        } else {
            Ok(None)
        }
    }

    async fn release_lease(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        owner: &str,
        epoch: i64,
    ) -> SandboxProviderResult<bool> {
        let mut s = self.state.lock().unwrap();
        let key = (tenant_id.into(), project_id.into(), workspace_id.into());
        let released = s.leases.get_mut(&key).is_some_and(|slot| {
            if slot.owner.as_deref() == Some(owner) && slot.epoch == epoch {
                slot.owner = None;
                slot.expires_at = None;
                slot.dirty_exec_in_flight = false;
                true
            } else {
                false
            }
        });
        if released {
            s.release_count += 1;
        }
        Ok(released)
    }

    async fn set_dirty_exec(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        owner: &str,
        epoch: i64,
        dirty: bool,
    ) -> SandboxProviderResult<bool> {
        let mut s = self.state.lock().unwrap();
        let key = (tenant_id.into(), project_id.into(), workspace_id.into());
        let ok = s.leases.get_mut(&key).is_some_and(|slot| {
            if slot.owner.as_deref() == Some(owner) && slot.epoch == epoch {
                slot.dirty_exec_in_flight = dirty;
                true
            } else {
                false
            }
        });
        Ok(ok)
    }

    async fn tx_record_create_intent(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        _: &str,
        lease_epoch: i64,
        intent_id: &str,
    ) -> SandboxProviderResult<i64> {
        let mut s = self.state.lock().unwrap();
        let ws = s
            .workspaces
            .get_mut(&(tenant_id.into(), project_id.into(), workspace_id.into()))
            .unwrap();
        if ws.lifecycle_state == "reconciling" || ws.pending_create_intent_id.is_some() {
            return Err(SandboxProviderError::Conflict(
                "WORKSPACE_RECONCILING".into(),
            ));
        }
        ws.pending_create_intent_id = Some(intent_id.into());
        ws.pending_create_lease_epoch = Some(lease_epoch);
        Ok(1)
    }

    async fn tx_commit_sandbox_attach(
        &self,
        spec: CommitSandboxAttachSpec,
    ) -> SandboxProviderResult<()> {
        let mut s = self.state.lock().unwrap();
        if s.fail_commit_expired {
            return Err(map_core_err(CoreError::Storage(
                "WORKSPACE_LEASE_EXPIRED: simulated expiry".into(),
            )));
        }
        let ws = s
            .workspaces
            .get_mut(&(spec.tenant_id, spec.project_id, spec.workspace_id))
            .unwrap();
        ws.active_sandbox_id = Some(spec.sandbox_id);
        ws.active_sandbox_state = Some(spec.sandbox_state);
        ws.lifecycle_state = "attached".into();
        ws.pending_create_intent_id = None;
        ws.pending_create_lease_epoch = None;
        Ok(())
    }

    async fn tx_clear_create_intent_on_definite_rejection(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        _: &str,
        _: i64,
        _: &str,
    ) -> SandboxProviderResult<bool> {
        let mut s = self.state.lock().unwrap();
        if let Some(ws) =
            s.workspaces
                .get_mut(&(tenant_id.into(), project_id.into(), workspace_id.into()))
        {
            ws.pending_create_intent_id = None;
            return Ok(true);
        }
        Ok(false)
    }

    async fn tx_mark_reconciling(&self, spec: MarkReconcilingSpec) -> SandboxProviderResult<bool> {
        let mut s = self.state.lock().unwrap();
        let key = (spec.tenant_id, spec.project_id, spec.workspace_id);
        let now = Instant::now();
        let lease_live = s
            .leases
            .get(&key)
            .is_some_and(|l| l.owner.is_some() && l.expires_at.is_some_and(|e| e > now));
        if spec.caller_lease_owner.is_some() || spec.caller_lease_epoch.is_some() {
            let matches = s.leases.get(&key).is_some_and(|l| {
                l.owner == spec.caller_lease_owner && Some(l.epoch) == spec.caller_lease_epoch
            });
            if !matches {
                return Ok(false);
            }
        } else if lease_live {
            return Ok(false);
        }
        if let Some(ws) = s.workspaces.get_mut(&key) {
            if ws.pending_create_intent_id != spec.expected_intent_id {
                return Ok(false);
            }
            ws.lifecycle_state = "reconciling".into();
            return Ok(true);
        }
        Ok(false)
    }

    async fn tx_complete_reconcile_condition_a(
        &self,
        spec: CompleteReconcileSpec,
    ) -> SandboxProviderResult<bool> {
        let mut s = self.state.lock().unwrap();
        let key = (spec.tenant_id, spec.project_id, spec.workspace_id);
        if spec.caller_lease_owner.is_some() != spec.caller_lease_epoch.is_some() {
            return Ok(false);
        }
        let now = Instant::now();
        let lease_is_live = s
            .leases
            .get(&key)
            .is_some_and(|l| l.owner.is_some() && l.expires_at.is_some_and(|e| e > now));
        let lease_absent_or_expired = !lease_is_live;
        let owned = match (spec.caller_lease_owner.as_deref(), spec.caller_lease_epoch) {
            (Some(o), Some(ep)) => s
                .leases
                .get(&key)
                .is_some_and(|l| lease_is_live && l.owner.as_deref() == Some(o) && l.epoch == ep),
            _ => false,
        };
        if let Some(caller_ep) = spec.caller_lease_epoch {
            if s.leases.get(&key).is_none_or(|l| l.epoch != caller_ep) {
                return Ok(false);
            }
        }
        if lease_is_live && !owned {
            return Ok(false);
        }
        let Some(ws) = s.workspaces.get_mut(&key) else {
            return Ok(false);
        };
        if ws.lifecycle_state != "reconciling"
            && !(ws.pending_create_intent_id.is_some() && (lease_absent_or_expired || owned))
        {
            return Ok(false);
        }
        if ws.pending_create_intent_id != spec.expected_intent_id {
            return Ok(false);
        }
        ws.lifecycle_state = "ready".into();
        ws.pending_create_intent_id = None;
        ws.active_sandbox_id = None;
        Ok(true)
    }

    async fn tx_admin_recover_reconciling(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: Option<&str>,
    ) -> SandboxProviderResult<bool> {
        Ok(true)
    }

    async fn tx_clear_stale_active_sandbox(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        lease_owner: &str,
        lease_epoch: i64,
        expected_sandbox_id: &str,
    ) -> SandboxProviderResult<bool> {
        let mut s = self.state.lock().unwrap();
        let key = (tenant_id.into(), project_id.into(), workspace_id.into());
        let now = Instant::now();
        let valid_lease = s.leases.get(&key).is_some_and(|l| {
            l.owner.as_deref() == Some(lease_owner)
                && l.epoch == lease_epoch
                && l.expires_at.is_some_and(|e| e > now)
        });
        if !valid_lease {
            return Err(SandboxProviderError::Conflict(
                "WORKSPACE_LEASE_EXPIRED".into(),
            ));
        }
        if let Some(ws) = s.workspaces.get_mut(&key) {
            if ws.active_sandbox_id.as_deref() == Some(expected_sandbox_id) {
                ws.active_sandbox_id = None;
                ws.active_sandbox_state = None;
                ws.lifecycle_state = "ready".into();
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn tx_update_active_sandbox_state(
        &self,
        spec: UpdateActiveSandboxStateSpec,
    ) -> SandboxProviderResult<bool> {
        let mut s = self.state.lock().unwrap();
        if let Some(ws) =
            s.workspaces
                .get_mut(&(spec.tenant_id, spec.project_id, spec.workspace_id))
        {
            if ws.active_sandbox_id.as_deref() == Some(spec.expected_sandbox_id.as_str()) {
                ws.active_sandbox_state = Some(spec.sandbox_state);
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn update_persistence_status(
        &self,
        _: PersistenceStatusUpdate,
    ) -> SandboxProviderResult<()> {
        Ok(())
    }

    async fn list_reconciling_workspaces(
        &self,
        _limit: i64,
    ) -> SandboxProviderResult<Vec<ReconcilingWorkspaceRecord>> {
        let s = self.state.lock().unwrap();
        let now = Instant::now();
        Ok(s.workspaces
            .iter()
            .filter_map(|(k, w)| {
                let slot = s.leases.get(k);
                let live_epoch = slot.map(|l| l.epoch).unwrap_or(0);
                let expired = slot
                    .is_none_or(|l| l.owner.is_none() || l.expires_at.is_none_or(|exp| exp <= now));
                let include = w.lifecycle_state == "reconciling"
                    || (w.pending_create_intent_id.is_some()
                        && !matches!(w.lifecycle_state.as_str(), "deleting" | "deleted")
                        && expired);
                include.then(|| ReconcilingWorkspaceRecord {
                    workspace: w.clone(),
                    lease_epoch: live_epoch,
                })
            })
            .collect())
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
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> SandboxProviderResult<bool> {
        Ok(true)
    }
    async fn list_pending_volume_gc(
        &self,
        _: i64,
    ) -> SandboxProviderResult<Vec<WorkspaceVolumeGcRecord>> {
        Ok(Vec::new())
    }
    async fn record_volume_gc_attempt(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: Option<&str>,
    ) -> SandboxProviderResult<bool> {
        Ok(true)
    }
    async fn confirm_volume_deleted(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> SandboxProviderResult<bool> {
        Ok(true)
    }
}
