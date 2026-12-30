//! PostgreSQL-backed [`WorkspaceCoordinationPort`] adapter, encrypted `envdAccessToken`
//! vault adapter, and 30-second background cluster reconciler for Cloud Agent Workspaces
//! (RFC 0002 Stages 3-5).

mod token_vault;

use std::sync::Arc;

use agistack_runtime::ScopedSecretPort;
use agistack_sandbox_provider::workspace_store_port::{
    CommitSandboxAttachSpec, CompleteReconcileSpec, CreateWorkspaceSpec, MarkReconcilingSpec,
    PersistenceStatusUpdate, ReconcilingWorkspaceRecord, SandboxTokenSecretPort,
    UpdateActiveSandboxStateSpec, WorkspaceActorContext, WorkspaceCoordinationPort,
    WorkspaceLeaseAcquireResult, WorkspaceLeaseGrant, WorkspaceRecord, WorkspaceSessionBinding,
    WorkspaceVmSnapshotRecord, WorkspaceVolumeGcRecord, WorkspaceVolumeVersionRecord,
    DEFAULT_WORKSPACE_LEASE_TTL_MS,
};
use agistack_sandbox_provider::{SandboxProviderError, SandboxProviderResult};
use agistack_storage_pg::{
    PgCommitSandboxAttach, PgCompleteReconcileInput, PgCreateWorkspaceInput,
    PgMarkReconcilingInput, PgPersistenceStatusUpdate, PgRecordVmSnapshot, PgRecordVolumeVersion,
    PgUpdateActiveSandboxState, PgWorkspaceLeaseAcquireOutcome, PgWorkspaceStore,
};
use async_trait::async_trait;

#[cfg(test)]
use crate::cloud_bootstrap::CLOUD_SANDBOX_PLUGIN_ID;
#[cfg(test)]
pub(crate) use token_vault::format_sandbox_token_secret_key;
pub use token_vault::{
    build_host_secret_port, validate_cubesandbox_volume_driver, PgSandboxTokenVault,
};
use token_vault::{
    map_actor_to_pg, map_binding_row, map_core_err, map_gc_row, map_reconciling_row,
    map_vm_snapshot_row, map_volume_version_row, map_ws_row,
};

fn resolve_default_volume_driver() -> String {
    for var in [
        "AGISTACK_CUBESANDBOX_VOLUME_DRIVER",
        "AGISTACK_WORKSPACE_VOLUME_DRIVER",
    ] {
        if let Ok(raw) = std::env::var(var) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                match validate_cubesandbox_volume_driver(trimmed) {
                    Ok(valid) => return valid,
                    Err(err) => {
                        tracing::warn!(env_var = var, error = %err, "ignoring invalid volume driver override; defaulting to juicefs");
                    }
                }
            }
        }
    }
    "juicefs".to_string()
}

/// Authoritative Cloud PostgreSQL + encrypted Vault implementation of [`WorkspaceCoordinationPort`].
#[derive(Clone)]
pub struct PgWorkspaceCoordinator {
    store: PgWorkspaceStore,
    token_vault: PgSandboxTokenVault,
    replica_id: String,
    default_project_id: String,
    default_volume_driver: String,
    lease_ttl_ms: i64,
    provider_enforced_fencing: bool,
}

impl PgWorkspaceCoordinator {
    pub fn new(
        store: PgWorkspaceStore,
        secrets: Arc<dyn ScopedSecretPort>,
        replica_id: impl Into<String>,
        default_project_id: impl Into<String>,
    ) -> Self {
        let default_volume_driver = resolve_default_volume_driver();
        let provider_enforced_fencing = crate::cloud_bootstrap::parse_bool_flag(
            std::env::var("AGISTACK_WORKSPACE_PROVIDER_ENFORCED_FENCING")
                .ok()
                .as_deref(),
        )
        .unwrap_or(false);
        Self {
            store,
            token_vault: PgSandboxTokenVault::new(secrets),
            replica_id: replica_id.into(),
            default_project_id: default_project_id.into(),
            default_volume_driver,
            lease_ttl_ms: DEFAULT_WORKSPACE_LEASE_TTL_MS,
            provider_enforced_fencing,
        }
    }

    #[cfg(test)]
    pub fn with_lease_ttl_ms(mut self, ttl_ms: i64) -> Self {
        self.lease_ttl_ms = ttl_ms.max(100);
        self
    }
}

#[async_trait]
impl WorkspaceCoordinationPort for PgWorkspaceCoordinator {
    fn replica_id(&self) -> &str {
        &self.replica_id
    }

    fn default_project_id(&self) -> &str {
        &self.default_project_id
    }

    fn default_volume_driver(&self) -> &str {
        &self.default_volume_driver
    }

    fn lease_ttl_ms(&self) -> i64 {
        self.lease_ttl_ms
    }

    fn provider_enforced_fencing(&self) -> bool {
        self.provider_enforced_fencing
    }

    fn token_vault(&self) -> &dyn SandboxTokenSecretPort {
        &self.token_vault
    }

    async fn find_workspace_for_session(
        &self,
        tenant_id: &str,
        project_id: &str,
        session_id: &str,
    ) -> SandboxProviderResult<Option<(WorkspaceRecord, WorkspaceSessionBinding)>> {
        self.store
            .find_workspace_for_session(tenant_id, project_id, session_id)
            .await
            .map(|opt| opt.map(|(w, b)| (map_ws_row(w), map_binding_row(b))))
            .map_err(map_core_err)
    }

    async fn get_workspace(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
    ) -> SandboxProviderResult<Option<WorkspaceRecord>> {
        self.store
            .get_workspace(tenant_id, project_id, workspace_id)
            .await
            .map(|opt| opt.map(map_ws_row))
            .map_err(map_core_err)
    }

    async fn create_workspace(
        &self,
        spec: CreateWorkspaceSpec,
    ) -> SandboxProviderResult<WorkspaceRecord> {
        self.store
            .create_workspace(PgCreateWorkspaceInput {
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
                lifecycle_state: spec.lifecycle_state,
                persistence_status: spec.persistence_status,
                quota_max_bytes: spec.quota_max_bytes,
            })
            .await
            .map(map_ws_row)
            .map_err(map_core_err)
    }

    async fn mark_workspace_ready(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
    ) -> SandboxProviderResult<bool> {
        self.store
            .mark_workspace_ready(tenant_id, project_id, workspace_id)
            .await
            .map_err(map_core_err)
    }

    async fn mark_workspace_failed(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
    ) -> SandboxProviderResult<bool> {
        self.store
            .mark_workspace_failed(tenant_id, project_id, workspace_id)
            .await
            .map_err(map_core_err)
    }

    async fn upsert_session_binding(
        &self,
        binding: WorkspaceSessionBinding,
    ) -> SandboxProviderResult<()> {
        self.store
            .upsert_session_binding(
                &binding.tenant_id,
                &binding.project_id,
                &binding.session_id,
                &binding.workspace_id,
                &binding.access_mode,
                &binding.task_state,
            )
            .await
            .map(|_| ())
            .map_err(map_core_err)
    }

    async fn claim_initial_session_binding(
        &self,
        binding: WorkspaceSessionBinding,
    ) -> SandboxProviderResult<(WorkspaceSessionBinding, bool)> {
        self.store
            .claim_initial_session_binding(
                &binding.tenant_id,
                &binding.project_id,
                &binding.session_id,
                &binding.workspace_id,
                &binding.access_mode,
                &binding.task_state,
            )
            .await
            .map(|(row, claimed)| (map_binding_row(row), claimed))
            .map_err(map_core_err)
    }

    async fn acquire_lease(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        lease_owner: &str,
        ttl_ms: i64,
    ) -> SandboxProviderResult<WorkspaceLeaseAcquireResult> {
        match self
            .store
            .acquire_lease(tenant_id, project_id, workspace_id, lease_owner, ttl_ms)
            .await
            .map_err(map_core_err)?
        {
            PgWorkspaceLeaseAcquireOutcome::Acquired {
                lease_epoch,
                lease_expires_at_ms,
                took_over_expired,
                dirty_exec_in_flight,
            } => Ok(WorkspaceLeaseAcquireResult::Acquired(WorkspaceLeaseGrant {
                lease_owner: lease_owner.to_string(),
                lease_epoch,
                lease_expires_at_ms,
                took_over_expired,
                dirty_exec_in_flight,
            })),
            PgWorkspaceLeaseAcquireOutcome::Held {
                owner,
                lease_expires_at_ms,
            } => Ok(WorkspaceLeaseAcquireResult::Held {
                owner,
                lease_expires_at_ms,
            }),
        }
    }

    async fn renew_lease(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        lease_owner: &str,
        lease_epoch: i64,
        ttl_ms: i64,
    ) -> SandboxProviderResult<Option<i64>> {
        self.store
            .renew_lease(
                tenant_id,
                project_id,
                workspace_id,
                lease_owner,
                lease_epoch,
                ttl_ms,
            )
            .await
            .map_err(map_core_err)
    }

    async fn release_lease(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        lease_owner: &str,
        lease_epoch: i64,
    ) -> SandboxProviderResult<bool> {
        self.store
            .release_lease(
                tenant_id,
                project_id,
                workspace_id,
                lease_owner,
                lease_epoch,
            )
            .await
            .map_err(map_core_err)
    }

    async fn set_dirty_exec(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        lease_owner: &str,
        lease_epoch: i64,
        dirty: bool,
    ) -> SandboxProviderResult<bool> {
        self.store
            .set_dirty_exec(
                tenant_id,
                project_id,
                workspace_id,
                lease_owner,
                lease_epoch,
                dirty,
            )
            .await
            .map_err(map_core_err)
    }

    async fn tx_record_create_intent(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        lease_owner: &str,
        lease_epoch: i64,
        intent_id: &str,
    ) -> SandboxProviderResult<i64> {
        self.store
            .tx_record_create_intent(
                tenant_id,
                project_id,
                workspace_id,
                lease_owner,
                lease_epoch,
                intent_id,
            )
            .await
            .map_err(map_core_err)
    }

    async fn tx_commit_sandbox_attach(
        &self,
        spec: CommitSandboxAttachSpec,
    ) -> SandboxProviderResult<()> {
        self.store
            .tx_commit_sandbox_attach(PgCommitSandboxAttach {
                tenant_id: spec.tenant_id,
                project_id: spec.project_id,
                workspace_id: spec.workspace_id,
                lease_owner: spec.lease_owner,
                lease_epoch: spec.lease_epoch,
                intent_id: spec.intent_id,
                sandbox_id: spec.sandbox_id,
                sandbox_state: spec.sandbox_state,
                sandbox_backend: spec.sandbox_backend,
            })
            .await
            .map_err(map_core_err)
    }

    async fn tx_clear_create_intent_on_definite_rejection(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        lease_owner: &str,
        lease_epoch: i64,
        intent_id: &str,
    ) -> SandboxProviderResult<bool> {
        self.store
            .tx_clear_create_intent_on_definite_rejection(
                tenant_id,
                project_id,
                workspace_id,
                lease_owner,
                lease_epoch,
                intent_id,
            )
            .await
            .map_err(map_core_err)
    }

    async fn tx_mark_reconciling(&self, spec: MarkReconcilingSpec) -> SandboxProviderResult<bool> {
        self.store
            .tx_mark_reconciling(PgMarkReconcilingInput {
                tenant_id: spec.tenant_id,
                project_id: spec.project_id,
                workspace_id: spec.workspace_id,
                expected_intent_id: spec.expected_intent_id,
                caller_lease_owner: spec.caller_lease_owner,
                caller_lease_epoch: spec.caller_lease_epoch,
            })
            .await
            .map_err(map_core_err)
    }

    async fn tx_complete_reconcile_condition_a(
        &self,
        spec: CompleteReconcileSpec,
    ) -> SandboxProviderResult<bool> {
        self.store
            .tx_complete_reconcile_condition_a(PgCompleteReconcileInput {
                tenant_id: spec.tenant_id,
                project_id: spec.project_id,
                workspace_id: spec.workspace_id,
                expected_intent_id: spec.expected_intent_id,
                caller_lease_owner: spec.caller_lease_owner,
                caller_lease_epoch: spec.caller_lease_epoch,
                preserve_interrupted: spec.preserve_interrupted,
            })
            .await
            .map_err(map_core_err)
    }

    async fn tx_admin_recover_reconciling(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        expected_intent_id: Option<&str>,
    ) -> SandboxProviderResult<bool> {
        self.store
            .tx_admin_recover_reconciling(tenant_id, project_id, workspace_id, expected_intent_id)
            .await
            .map_err(map_core_err)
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
        self.store
            .tx_clear_stale_active_sandbox(
                tenant_id,
                project_id,
                workspace_id,
                lease_owner,
                lease_epoch,
                expected_sandbox_id,
            )
            .await
            .map_err(map_core_err)
    }

    async fn tx_update_active_sandbox_state(
        &self,
        spec: UpdateActiveSandboxStateSpec,
    ) -> SandboxProviderResult<bool> {
        self.store
            .tx_update_active_sandbox_state(PgUpdateActiveSandboxState {
                tenant_id: spec.tenant_id,
                project_id: spec.project_id,
                workspace_id: spec.workspace_id,
                lease_owner: spec.lease_owner,
                lease_epoch: spec.lease_epoch,
                expected_sandbox_id: spec.expected_sandbox_id,
                sandbox_state: spec.sandbox_state,
            })
            .await
            .map_err(map_core_err)
    }

    async fn update_persistence_status(
        &self,
        update: PersistenceStatusUpdate,
    ) -> SandboxProviderResult<()> {
        self.store
            .update_workspace_persistence_status(PgPersistenceStatusUpdate {
                tenant_id: update.tenant_id,
                project_id: update.project_id,
                workspace_id: update.workspace_id,
                lease_owner: update.lease_owner,
                lease_epoch: update.lease_epoch,
                persistence_status: update.persistence_status,
                active_pause_snapshot_id: update.active_pause_snapshot_id,
                active_pause_remote_status: update.active_pause_remote_status,
                flushed_on_unmount: update.flushed_on_unmount,
            })
            .await
            .map_err(map_core_err)
    }

    async fn list_reconciling_workspaces(
        &self,
        limit: i64,
    ) -> SandboxProviderResult<Vec<ReconcilingWorkspaceRecord>> {
        self.store
            .list_reconciling_workspaces(limit)
            .await
            .map(|rows| rows.into_iter().map(map_reconciling_row).collect())
            .map_err(map_core_err)
    }

    async fn list_stale_provisioning_workspaces(
        &self,
        older_than_ms: i64,
        limit: i64,
    ) -> SandboxProviderResult<Vec<WorkspaceRecord>> {
        self.store
            .list_stale_provisioning_workspaces(older_than_ms, limit)
            .await
            .map(|rows| rows.into_iter().map(map_ws_row).collect())
            .map_err(map_core_err)
    }

    async fn mark_deleting_and_enqueue_volume_gc(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        cube_volume_id: &str,
        reason: &str,
    ) -> SandboxProviderResult<bool> {
        self.store
            .mark_deleting_and_enqueue_volume_gc(
                tenant_id,
                project_id,
                workspace_id,
                cube_volume_id,
                reason,
            )
            .await
            .map_err(map_core_err)
    }

    async fn list_pending_volume_gc(
        &self,
        limit: i64,
    ) -> SandboxProviderResult<Vec<WorkspaceVolumeGcRecord>> {
        self.store
            .list_pending_volume_gc(limit)
            .await
            .map(|rows| rows.into_iter().map(map_gc_row).collect())
            .map_err(map_core_err)
    }

    async fn record_volume_gc_attempt(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        cube_volume_id: &str,
        last_error: Option<&str>,
    ) -> SandboxProviderResult<bool> {
        self.store
            .record_volume_gc_attempt(
                tenant_id,
                project_id,
                workspace_id,
                cube_volume_id,
                last_error,
            )
            .await
            .map_err(map_core_err)
    }

    async fn confirm_volume_deleted(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        cube_volume_id: &str,
    ) -> SandboxProviderResult<bool> {
        self.store
            .confirm_volume_deleted(tenant_id, project_id, workspace_id, cube_volume_id)
            .await
            .map_err(map_core_err)
    }

    async fn list_workspaces_for_actor(
        &self,
        actor: &WorkspaceActorContext,
        limit: i64,
    ) -> SandboxProviderResult<Vec<WorkspaceRecord>> {
        let pg_actor = map_actor_to_pg(actor);
        self.store
            .list_workspaces_for_actor(&pg_actor, limit)
            .await
            .map(|rows| rows.into_iter().map(map_ws_row).collect())
            .map_err(map_core_err)
    }

    async fn get_workspace_for_actor(
        &self,
        actor: &WorkspaceActorContext,
        workspace_id: &str,
    ) -> SandboxProviderResult<Option<WorkspaceRecord>> {
        let pg_actor = map_actor_to_pg(actor);
        self.store
            .get_workspace_authorized(&pg_actor, workspace_id)
            .await
            .map(|opt| opt.map(map_ws_row))
            .map_err(map_core_err)
    }

    async fn list_vm_snapshots(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        limit: i64,
    ) -> SandboxProviderResult<Vec<WorkspaceVmSnapshotRecord>> {
        self.store
            .list_vm_snapshots_limited(tenant_id, project_id, workspace_id, limit)
            .await
            .map(|rows| rows.into_iter().map(map_vm_snapshot_row).collect())
            .map_err(map_core_err)
    }

    async fn record_vm_snapshot(
        &self,
        record: &WorkspaceVmSnapshotRecord,
    ) -> SandboxProviderResult<()> {
        if record.covers_external_volume {
            return Err(SandboxProviderError::DurabilityViolation(
                "VM snapshot invariant violation: covers_external_volume MUST be false".into(),
            ));
        }
        self.store
            .record_vm_snapshot(PgRecordVmSnapshot {
                tenant_id: record.tenant_id.clone(),
                project_id: record.project_id.clone(),
                workspace_id: record.workspace_id.clone(),
                vm_snapshot_id: record.vm_snapshot_id.clone(),
                mode: record.mode.clone(),
                backend: record.backend.clone(),
                remote_status: record.remote_status.clone(),
                attached_volume_ids_json: record.attached_volume_ids_json.clone(),
                expires_at_ms: record.expires_at_ms,
                created_by_user_id: record.created_by_user_id.clone(),
            })
            .await
            .map(|_| ())
            .map_err(map_core_err)
    }

    async fn list_volume_versions(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        limit: i64,
    ) -> SandboxProviderResult<Vec<WorkspaceVolumeVersionRecord>> {
        self.store
            .list_volume_versions_limited(tenant_id, project_id, workspace_id, limit)
            .await
            .map(|rows| rows.into_iter().map(map_volume_version_row).collect())
            .map_err(map_core_err)
    }

    async fn record_volume_version(
        &self,
        record: &WorkspaceVolumeVersionRecord,
    ) -> SandboxProviderResult<()> {
        if !matches!(
            record.version_kind.as_str(),
            "git_commit" | "storage_native_clone" | "backup_checkpoint"
        ) {
            return Err(SandboxProviderError::InvalidConfig(format!(
                "unsupported volume version_kind '{}' (expected git_commit, storage_native_clone, or backup_checkpoint)",
                record.version_kind
            )));
        }
        self.store
            .record_volume_version(PgRecordVolumeVersion {
                tenant_id: record.tenant_id.clone(),
                project_id: record.project_id.clone(),
                workspace_id: record.workspace_id.clone(),
                version_id: record.version_id.clone(),
                version_kind: record.version_kind.clone(),
                ref_value: record.ref_value.clone(),
                verified_durable: record.verified_durable,
                summary_json: record.summary_json.clone(),
                created_by_user_id: record.created_by_user_id.clone(),
            })
            .await
            .map(|_| ())
            .map_err(map_core_err)
    }

    async fn get_volume_gc_entry(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
    ) -> SandboxProviderResult<Option<WorkspaceVolumeGcRecord>> {
        self.store
            .get_volume_gc_entry(tenant_id, project_id, workspace_id)
            .await
            .map(|opt| opt.map(map_gc_row))
            .map_err(map_core_err)
    }

    async fn mark_workspace_deleted_no_volume(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        lease_owner: &str,
        lease_epoch: i64,
    ) -> SandboxProviderResult<bool> {
        self.store
            .mark_workspace_deleted_no_volume(
                tenant_id,
                project_id,
                workspace_id,
                lease_owner,
                lease_epoch,
            )
            .await
            .map_err(map_core_err)
    }
}

mod reconciler;
#[cfg(test)]
pub use reconciler::run_workspace_reconcile_pass;
pub use reconciler::{spawn_workspace_reconciler, DEFAULT_WORKSPACE_RECONCILE_INTERVAL};

#[cfg(test)]
mod gc_starvation_tests;
#[cfg(test)]
mod pg16_tests;
#[cfg(test)]
mod review_regression_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod ws_v1_v5_tests;
