use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use agistack_runtime::{
    RuntimeResult, SandboxExecRequest, SandboxExecResult, SandboxFsRequest, SandboxFsResult,
    ScopedSecretPort,
};
use agistack_sandbox_provider::workspace_store_port::{
    CommitSandboxAttachSpec, CompleteReconcileSpec, CreateWorkspaceSpec, MarkReconcilingSpec,
    PersistenceStatusUpdate, ReconcilingWorkspaceRecord, SandboxTokenSecretPort,
    UpdateActiveSandboxStateSpec, WorkspaceCoordinationPort, WorkspaceLeaseAcquireResult,
    WorkspaceLeaseGrant, WorkspaceRecord, WorkspaceSessionBinding, WorkspaceVolumeGcRecord,
};
use agistack_sandbox_provider::{
    CloudSandboxProvider, ProviderHealth, SandboxCreateSpec, SandboxInstance,
    SandboxProviderCapabilities, SandboxProviderError, SandboxProviderResult, SandboxState,
    VolumeInfo, VolumeMountSpec, META_CREATE_INTENT_ID, META_LEASE_EPOCH, META_PROJECT_ID,
    META_TENANT_ID, META_VOLUME_ID, META_WORKSPACE_ID,
};
use async_trait::async_trait;

use super::*;

#[derive(Default)]
struct InMemorySecretPort {
    map: Mutex<HashMap<(String, String, String), String>>,
}

#[async_trait]
impl ScopedSecretPort for InMemorySecretPort {
    async fn set_secret(
        &self,
        tenant_id: &str,
        plugin_id: &str,
        key: &str,
        value: &str,
    ) -> RuntimeResult<()> {
        self.map.lock().unwrap().insert(
            (tenant_id.into(), plugin_id.into(), key.into()),
            value.into(),
        );
        Ok(())
    }

    async fn get_secret(
        &self,
        tenant_id: &str,
        plugin_id: &str,
        key: &str,
    ) -> RuntimeResult<Option<String>> {
        Ok(self
            .map
            .lock()
            .unwrap()
            .get(&(tenant_id.into(), plugin_id.into(), key.into()))
            .cloned())
    }

    async fn delete_secret(
        &self,
        tenant_id: &str,
        plugin_id: &str,
        key: &str,
    ) -> RuntimeResult<bool> {
        Ok(self
            .map
            .lock()
            .unwrap()
            .remove(&(tenant_id.into(), plugin_id.into(), key.into()))
            .is_some())
    }
}

#[tokio::test]
async fn sandbox_token_secret_key_validates_sandbox_id_and_uses_vault_isolation() {
    assert_eq!(
        format_sandbox_token_secret_key("sbx-123_abc").unwrap(),
        "ws_sbx_token:sbx-123_abc"
    );
    assert!(format_sandbox_token_secret_key("").is_err());
    assert!(format_sandbox_token_secret_key("../escape").is_err());
    assert!(format_sandbox_token_secret_key("sbx:colon").is_err());
    assert!(format_sandbox_token_secret_key(&"a".repeat(129)).is_err());

    let secrets = Arc::new(InMemorySecretPort::default());
    let vault = PgSandboxTokenVault::new(Arc::clone(&secrets) as Arc<dyn ScopedSecretPort>);

    assert!(vault.save_token("t1", "sbx-1", "").await.is_err());
    vault
        .save_token("t1", "sbx-1", "envd-secret-xyz")
        .await
        .unwrap();
    assert_eq!(
        vault.load_token("t1", "sbx-1").await.unwrap().as_deref(),
        Some("envd-secret-xyz")
    );
    // Cross-tenant isolation: tenant t2 cannot read t1's encrypted sandbox token.
    assert_eq!(vault.load_token("t2", "sbx-1").await.unwrap(), None);
    // Stored under strict (tenant, "agistack.cloud-sandbox", "ws_sbx_token:<sandbox_id>").
    assert_eq!(
        secrets
            .map
            .lock()
            .unwrap()
            .get(&(
                "t1".into(),
                CLOUD_SANDBOX_PLUGIN_ID.into(),
                "ws_sbx_token:sbx-1".into()
            ))
            .map(String::as_str),
        Some("envd-secret-xyz")
    );

    vault.delete_token("t1", "sbx-1").await.unwrap();
    assert_eq!(vault.load_token("t1", "sbx-1").await.unwrap(), None);
}

#[derive(Default)]
struct InMemoryCoordState {
    workspaces: HashMap<(String, String, String), WorkspaceRecord>,
    gc_queue: HashMap<(String, String, String, String), WorkspaceVolumeGcRecord>,
}

struct InMemoryCoordinator {
    state: Mutex<InMemoryCoordState>,
    vault: PgSandboxTokenVault,
}

impl InMemoryCoordinator {
    fn new(secrets: Arc<dyn ScopedSecretPort>) -> Self {
        Self {
            state: Mutex::new(InMemoryCoordState::default()),
            vault: PgSandboxTokenVault::new(secrets),
        }
    }
}

#[async_trait]
impl WorkspaceCoordinationPort for InMemoryCoordinator {
    fn replica_id(&self) -> &str {
        "pod-reconciler"
    }
    fn default_project_id(&self) -> &str {
        "proj-1"
    }
    fn token_vault(&self) -> &dyn SandboxTokenSecretPort {
        &self.vault
    }
    async fn find_workspace_for_session(
        &self,
        _tenant_id: &str,
        _project_id: &str,
        _session_id: &str,
    ) -> SandboxProviderResult<Option<(WorkspaceRecord, WorkspaceSessionBinding)>> {
        Ok(None)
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
        _spec: CreateWorkspaceSpec,
    ) -> SandboxProviderResult<WorkspaceRecord> {
        Err(SandboxProviderError::Execution("unused".into()))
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
        _binding: WorkspaceSessionBinding,
    ) -> SandboxProviderResult<()> {
        Ok(())
    }
    async fn claim_initial_session_binding(
        &self,
        binding: WorkspaceSessionBinding,
    ) -> SandboxProviderResult<(WorkspaceSessionBinding, bool)> {
        Ok((binding, true))
    }
    async fn acquire_lease(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        owner: &str,
        _ttl_ms: i64,
    ) -> SandboxProviderResult<WorkspaceLeaseAcquireResult> {
        let s = self.state.lock().unwrap();
        let next_epoch = s
            .workspaces
            .get(&(tenant_id.into(), project_id.into(), workspace_id.into()))
            .and_then(|ws| ws.pending_create_lease_epoch)
            .map_or(1, |e| e + 1);
        Ok(WorkspaceLeaseAcquireResult::Acquired(WorkspaceLeaseGrant {
            lease_owner: owner.into(),
            lease_epoch: next_epoch,
            lease_expires_at_ms: i64::MAX,
            took_over_expired: false,
            dirty_exec_in_flight: false,
        }))
    }
    async fn renew_lease(
        &self,
        _tenant_id: &str,
        _project_id: &str,
        _workspace_id: &str,
        _lease_owner: &str,
        _lease_epoch: i64,
        _ttl_ms: i64,
    ) -> SandboxProviderResult<Option<i64>> {
        Ok(Some(i64::MAX))
    }
    async fn release_lease(
        &self,
        _tenant_id: &str,
        _project_id: &str,
        _workspace_id: &str,
        _lease_owner: &str,
        _lease_epoch: i64,
    ) -> SandboxProviderResult<bool> {
        Ok(true)
    }
    async fn set_dirty_exec(
        &self,
        _tenant_id: &str,
        _project_id: &str,
        _workspace_id: &str,
        _lease_owner: &str,
        _lease_epoch: i64,
        _dirty: bool,
    ) -> SandboxProviderResult<bool> {
        Ok(true)
    }
    async fn tx_record_create_intent(
        &self,
        _tenant_id: &str,
        _project_id: &str,
        _workspace_id: &str,
        _lease_owner: &str,
        _lease_epoch: i64,
        _intent_id: &str,
    ) -> SandboxProviderResult<i64> {
        Ok(1)
    }
    async fn tx_commit_sandbox_attach(
        &self,
        _spec: CommitSandboxAttachSpec,
    ) -> SandboxProviderResult<()> {
        Ok(())
    }
    async fn tx_clear_create_intent_on_definite_rejection(
        &self,
        _tenant_id: &str,
        _project_id: &str,
        _workspace_id: &str,
        _lease_owner: &str,
        _lease_epoch: i64,
        _intent_id: &str,
    ) -> SandboxProviderResult<bool> {
        Ok(true)
    }
    async fn tx_mark_reconciling(&self, _spec: MarkReconcilingSpec) -> SandboxProviderResult<bool> {
        Ok(true)
    }
    async fn tx_complete_reconcile_condition_a(
        &self,
        spec: CompleteReconcileSpec,
    ) -> SandboxProviderResult<bool> {
        let mut s = self.state.lock().unwrap();
        if let Some(ws) =
            s.workspaces
                .get_mut(&(spec.tenant_id, spec.project_id, spec.workspace_id))
        {
            if ws.pending_create_intent_id != spec.expected_intent_id {
                return Ok(false);
            }
            ws.lifecycle_state = "ready".into();
            ws.pending_create_intent_id = None;
            ws.active_sandbox_id = None;
            return Ok(true);
        }
        Ok(false)
    }
    async fn tx_admin_recover_reconciling(
        &self,
        _tenant_id: &str,
        _project_id: &str,
        _workspace_id: &str,
        _expected_intent_id: Option<&str>,
    ) -> SandboxProviderResult<bool> {
        Ok(true)
    }
    async fn tx_clear_stale_active_sandbox(
        &self,
        _tenant_id: &str,
        _project_id: &str,
        _workspace_id: &str,
        _lease_owner: &str,
        _lease_epoch: i64,
        _expected_sandbox_id: &str,
    ) -> SandboxProviderResult<bool> {
        Ok(true)
    }
    async fn tx_update_active_sandbox_state(
        &self,
        _spec: UpdateActiveSandboxStateSpec,
    ) -> SandboxProviderResult<bool> {
        Ok(true)
    }
    async fn update_persistence_status(
        &self,
        _update: PersistenceStatusUpdate,
    ) -> SandboxProviderResult<()> {
        Ok(())
    }
    async fn list_reconciling_workspaces(
        &self,
        _limit: i64,
    ) -> SandboxProviderResult<Vec<ReconcilingWorkspaceRecord>> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .workspaces
            .values()
            .filter(|w| w.lifecycle_state == "reconciling")
            .cloned()
            .map(|workspace| ReconcilingWorkspaceRecord {
                lease_epoch: workspace.pending_create_lease_epoch.unwrap_or(1),
                workspace,
            })
            .collect())
    }
    async fn list_stale_provisioning_workspaces(
        &self,
        _older_than_ms: i64,
        _limit: i64,
    ) -> SandboxProviderResult<Vec<WorkspaceRecord>> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .workspaces
            .values()
            .filter(|w| w.lifecycle_state == "provisioning")
            .cloned()
            .collect())
    }
    async fn mark_deleting_and_enqueue_volume_gc(
        &self,
        _tenant_id: &str,
        _project_id: &str,
        _workspace_id: &str,
        _cube_volume_id: &str,
        _reason: &str,
    ) -> SandboxProviderResult<bool> {
        Ok(true)
    }
    async fn list_pending_volume_gc(
        &self,
        limit: i64,
    ) -> SandboxProviderResult<Vec<WorkspaceVolumeGcRecord>> {
        let mut rows: Vec<_> = self
            .state
            .lock()
            .unwrap()
            .gc_queue
            .values()
            .cloned()
            .collect();
        rows.sort_by_key(|r| {
            (
                agistack_storage_pg::volume_gc_next_due_ms(r.last_attempt_ms, r.attempt_count),
                r.attempt_count,
                r.enqueued_at_ms,
                r.tenant_id.clone(),
                r.project_id.clone(),
                r.workspace_id.clone(),
                r.cube_volume_id.clone(),
            )
        });
        rows.truncate(usize::try_from(limit.clamp(1, 500)).unwrap_or(64));
        Ok(rows)
    }
    async fn record_volume_gc_attempt(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        cube_volume_id: &str,
        last_error: Option<&str>,
    ) -> SandboxProviderResult<bool> {
        let mut s = self.state.lock().unwrap();
        if let Some(entry) = s.gc_queue.get_mut(&(
            tenant_id.into(),
            project_id.into(),
            workspace_id.into(),
            cube_volume_id.into(),
        )) {
            entry.attempt_count += 1;
            entry.last_attempt_ms = Some(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0),
            );
            entry.last_error = last_error.map(str::to_string);
            return Ok(true);
        }
        Ok(false)
    }
    async fn confirm_volume_deleted(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        cube_volume_id: &str,
    ) -> SandboxProviderResult<bool> {
        let mut s = self.state.lock().unwrap();
        s.gc_queue.remove(&(
            tenant_id.into(),
            project_id.into(),
            workspace_id.into(),
            cube_volume_id.into(),
        ));
        if let Some(ws) =
            s.workspaces
                .get_mut(&(tenant_id.into(), project_id.into(), workspace_id.into()))
        {
            ws.lifecycle_state = "deleted".into();
        }
        Ok(true)
    }
}

#[derive(Default)]
struct ReconcileMockProvider {
    sandboxes: Mutex<HashMap<String, SandboxInstance>>,
    volumes: Mutex<HashMap<String, VolumeInfo>>,
    failing_volumes: Mutex<std::collections::HashSet<String>>,
    delete_volume_calls: Mutex<Vec<String>>,
}

#[async_trait]
impl CloudSandboxProvider for ReconcileMockProvider {
    fn provider_id(&self) -> &str {
        "cubesandbox"
    }
    fn display_name(&self) -> &str {
        "Mock Cube"
    }
    fn capabilities(&self) -> SandboxProviderCapabilities {
        SandboxProviderCapabilities {
            supports_volumes: true,
            supports_pause_resume: true,
            supports_snapshots: true,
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
    async fn create_sandbox(
        &self,
        _spec: SandboxCreateSpec,
    ) -> SandboxProviderResult<SandboxInstance> {
        Err(SandboxProviderError::Execution("unused".into()))
    }
    async fn get_sandbox(
        &self,
        sandbox_id: &str,
    ) -> SandboxProviderResult<Option<SandboxInstance>> {
        Ok(self.sandboxes.lock().unwrap().get(sandbox_id).cloned())
    }
    async fn list_sandboxes(
        &self,
        _tenant_id: Option<&str>,
    ) -> SandboxProviderResult<Vec<SandboxInstance>> {
        Ok(self.sandboxes.lock().unwrap().values().cloned().collect())
    }
    async fn list_remote_sandboxes(&self) -> SandboxProviderResult<Vec<SandboxInstance>> {
        Ok(self.sandboxes.lock().unwrap().values().cloned().collect())
    }
    async fn destroy_sandbox(&self, sandbox_id: &str) -> SandboxProviderResult<()> {
        self.sandboxes.lock().unwrap().remove(sandbox_id);
        Ok(())
    }
    async fn exec(
        &self,
        _sandbox_id: &str,
        _req: SandboxExecRequest,
    ) -> SandboxProviderResult<SandboxExecResult> {
        Err(SandboxProviderError::Execution("unused".into()))
    }
    async fn fs_op(
        &self,
        _sandbox_id: &str,
        _req: SandboxFsRequest,
    ) -> SandboxProviderResult<SandboxFsResult> {
        Err(SandboxProviderError::Execution("unused".into()))
    }
    async fn get_volume(&self, volume_id: &str) -> SandboxProviderResult<Option<VolumeInfo>> {
        Ok(self.volumes.lock().unwrap().get(volume_id).cloned())
    }
    async fn delete_volume(&self, volume_id: &str) -> SandboxProviderResult<()> {
        self.delete_volume_calls
            .lock()
            .unwrap()
            .push(volume_id.to_string());
        if self.failing_volumes.lock().unwrap().contains(volume_id) {
            return Err(SandboxProviderError::Execution(format!(
                "simulated persistent failure deleting volume '{volume_id}'"
            )));
        }
        let in_use = self
            .sandboxes
            .lock()
            .unwrap()
            .values()
            .any(|s| s.volume_mounts.iter().any(|m| m.volume_id == volume_id));
        if in_use {
            return Err(SandboxProviderError::VolumeInUse(format!(
                "volume '{volume_id}' still mounted"
            )));
        }
        self.volumes.lock().unwrap().remove(volume_id);
        Ok(())
    }
}

fn sample_ws(id: &str, vol: &str, state: &str, intent: Option<&str>) -> WorkspaceRecord {
    WorkspaceRecord {
        tenant_id: "t1".into(),
        project_id: "proj-1".into(),
        workspace_id: id.into(),
        owner_user_id: "u1".into(),
        name: id.into(),
        visibility: "private".into(),
        provider_id: "cubesandbox".into(),
        persistence_mode: "durable_volume".into(),
        cube_volume_id: Some(vol.into()),
        volume_driver: Some("juicefs".into()),
        mount_path: "/workspace".into(),
        writeback_mode: "sync_on_close".into(),
        active_sandbox_id: None,
        active_sandbox_state: None,
        active_sandbox_backend: None,
        active_pause_snapshot_id: None,
        active_pause_remote_status: None,
        pending_create_intent_id: intent.map(str::to_string),
        pending_create_lease_epoch: intent.map(|_| 2),
        pending_create_started_at_ms: intent.map(|_| 1000),
        lifecycle_state: state.into(),
        persistence_status: "interrupted".into(),
        quota_max_bytes: None,
        created_at_ms: 1000,
        updated_at_ms: 1000,
    }
}

#[tokio::test]
async fn reconciler_holds_fail_closed_on_empty_list_unlocks_on_condition_a_and_drains_volume_gc() {
    let secrets = Arc::new(InMemorySecretPort::default());
    let coord = InMemoryCoordinator::new(Arc::clone(&secrets) as Arc<dyn ScopedSecretPort>);
    let provider = ReconcileMockProvider::default();

    // Seed:
    // 1. Reconciling workspace with pending intent (empty GET /sandboxes initially).
    // 2. Two stale provisioning workspaces (one live volume, one missing volume).
    // 3. One deleting workspace in GC queue mounted by an orphan RO sandbox (409 VolumeInUse).
    {
        let mut s = coord.state.lock().unwrap();
        s.workspaces.insert(
            ("t1".into(), "proj-1".into(), "ws-rec".into()),
            sample_ws("ws-rec", "ws-vol-rec", "reconciling", Some("intent-late")),
        );
        s.workspaces.insert(
            ("t1".into(), "proj-1".into(), "ws-prov-ok".into()),
            sample_ws("ws-prov-ok", "ws-vol-ok", "provisioning", None),
        );
        s.workspaces.insert(
            ("t1".into(), "proj-1".into(), "ws-prov-miss".into()),
            sample_ws("ws-prov-miss", "ws-vol-miss", "provisioning", None),
        );
        s.workspaces.insert(
            ("t1".into(), "proj-1".into(), "ws-del".into()),
            sample_ws("ws-del", "ws-vol-del", "deleting", None),
        );
        s.gc_queue.insert(
            (
                "t1".into(),
                "proj-1".into(),
                "ws-del".into(),
                "ws-vol-del".into(),
            ),
            WorkspaceVolumeGcRecord {
                tenant_id: "t1".into(),
                project_id: "proj-1".into(),
                workspace_id: "ws-del".into(),
                cube_volume_id: "ws-vol-del".into(),
                reason: "user_delete".into(),
                enqueued_at_ms: 1000,
                last_attempt_ms: None,
                attempt_count: 0,
                last_error: None,
            },
        );
    }
    provider.volumes.lock().unwrap().insert(
        "ws-vol-ok".into(),
        VolumeInfo {
            volume_id: "ws-vol-ok".into(),
            name: "ws-vol-ok".into(),
            driver: Some("juicefs".into()),
            token: None,
        },
    );
    provider.volumes.lock().unwrap().insert(
        "ws-vol-del".into(),
        VolumeInfo {
            volume_id: "ws-vol-del".into(),
            name: "ws-vol-del".into(),
            driver: Some("juicefs".into()),
            token: None,
        },
    );
    provider.sandboxes.lock().unwrap().insert(
        "sbx-orphan-ro".into(),
        SandboxInstance {
            sandbox_id: "sbx-orphan-ro".into(),
            provider_id: "cubesandbox".into(),
            tenant_id: "t1".into(),
            session_id: "s-ro".into(),
            template_id: "tmpl".into(),
            state: SandboxState::Running,
            workdir: "/workspace".into(),
            access_token: None,
            endpoint: None,
            created_at_ms: 1000,
            last_used_at_ms: 1000,
            volume_mounts: vec![VolumeMountSpec {
                volume_id: "ws-vol-del".into(),
                mount_path: "/workspace".into(),
                read_only: true,
            }],
            backend: Some("jfs".into()),
            pause_snapshot_id: None,
            pause_remote_status: None,
            metadata: BTreeMap::new(),
        },
    );
    coord
        .token_vault()
        .save_token("t1", "sbx-orphan-ro", "tok-orphan")
        .await
        .unwrap();

    // Pass 1: empty list for `ws-rec` MUST HOLD fail-closed!
    // Meanwhile `ws-prov-ok` -> ready, `ws-prov-miss` -> failed, and `ws-del` recovers from 409 VolumeInUse!
    let r1 = run_workspace_reconcile_pass(&coord, &provider).await;
    assert_eq!(r1.reconciled_held, 1);
    assert_eq!(r1.reconciled_cleared, 0);
    assert_eq!(r1.provisioning_recovered_ready, 1);
    assert_eq!(r1.provisioning_marked_failed, 1);
    assert_eq!(r1.volumes_gc_deleted, 1);
    assert_eq!(
        coord
            .get_workspace("t1", "proj-1", "ws-rec")
            .await
            .unwrap()
            .unwrap()
            .lifecycle_state,
        "reconciling"
    );
    assert_eq!(
        coord
            .get_workspace("t1", "proj-1", "ws-del")
            .await
            .unwrap()
            .unwrap()
            .lifecycle_state,
        "deleted"
    );
    assert_eq!(
        coord
            .token_vault()
            .load_token("t1", "sbx-orphan-ro")
            .await
            .unwrap(),
        None
    );

    // Delayed sandbox finally appears on CubeAPI `GET /sandboxes` matching `intent-late`.
    let mut meta = BTreeMap::new();
    meta.insert(META_TENANT_ID.into(), "t1".into());
    meta.insert(META_PROJECT_ID.into(), "proj-1".into());
    meta.insert(META_WORKSPACE_ID.into(), "ws-rec".into());
    meta.insert(META_VOLUME_ID.into(), "ws-vol-rec".into());
    meta.insert(META_CREATE_INTENT_ID.into(), "intent-late".into());
    meta.insert(META_LEASE_EPOCH.into(), "2".into());
    provider.sandboxes.lock().unwrap().insert(
        "sbx-late-1".into(),
        SandboxInstance {
            sandbox_id: "sbx-late-1".into(),
            provider_id: "cubesandbox".into(),
            tenant_id: "t1".into(),
            session_id: "s-rec".into(),
            template_id: "tmpl".into(),
            state: SandboxState::Running,
            workdir: "/workspace".into(),
            access_token: None,
            endpoint: None,
            created_at_ms: 2000,
            last_used_at_ms: 2000,
            volume_mounts: vec![VolumeMountSpec {
                volume_id: "ws-vol-rec".into(),
                mount_path: "/workspace".into(),
                read_only: false,
            }],
            backend: Some("jfs".into()),
            pause_snapshot_id: None,
            pause_remote_status: None,
            metadata: meta,
        },
    );
    coord
        .token_vault()
        .save_token("t1", "sbx-late-1", "tok-late")
        .await
        .unwrap();

    // Pass 2: reconciler observes & deletes `sbx-late-1` (Condition A), purges vault token, unlocks `ws-rec`!
    let r2 = run_workspace_reconcile_pass(&coord, &provider).await;
    assert_eq!(r2.reconciled_cleared, 1);
    assert_eq!(r2.reconciled_held, 0);
    let ws_rec = coord
        .get_workspace("t1", "proj-1", "ws-rec")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ws_rec.lifecycle_state, "ready");
    assert_eq!(ws_rec.pending_create_intent_id, None);
    assert_eq!(
        coord
            .token_vault()
            .load_token("t1", "sbx-late-1")
            .await
            .unwrap(),
        None
    );
}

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
    assert!(super::reconciler::is_volume_gc_due(&future_skewed, 1_000));
}
