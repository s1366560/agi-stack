//! PostgreSQL-backed [`WorkspaceCoordinationPort`] adapter, encrypted `envdAccessToken`
//! vault adapter, and 30-second background cluster reconciler for Cloud Agent Workspaces
//! (RFC 0002 Stages 3-4).

use agistack_core::ports::CoreError;
use agistack_runtime::ScopedSecretPort;
use agistack_sandbox_provider::workspace_store_port::{
    CommitSandboxAttachSpec, CompleteReconcileSpec, CreateWorkspaceSpec, MarkReconcilingSpec,
    PersistenceStatusUpdate, ReconcilingWorkspaceRecord, SandboxTokenSecretPort,
    UpdateActiveSandboxStateSpec, WorkspaceCoordinationPort, WorkspaceLeaseAcquireResult,
    WorkspaceLeaseGrant, WorkspaceRecord, WorkspaceSessionBinding, WorkspaceVolumeGcRecord,
    DEFAULT_WORKSPACE_LEASE_TTL_MS,
};
use agistack_sandbox_provider::{SandboxProviderError, SandboxProviderResult};
use agistack_storage_pg::{
    PgAgentWorkspaceRow, PgCommitSandboxAttach, PgCompleteReconcileInput, PgCreateWorkspaceInput,
    PgMarkReconcilingInput, PgPersistenceStatusUpdate, PgReconcilingWorkspaceRow, PgStore,
    PgUpdateActiveSandboxState, PgVolumeGcRow, PgWorkspaceLeaseAcquireOutcome,
    PgWorkspaceSessionBindingRow, PgWorkspaceStore,
};
use agistack_vault_auth::{ApplicationCredentialVault, SecretCipher};
use async_trait::async_trait;
use std::sync::Arc;

use crate::adapters::{PgScopedSecretAdapter, VaultScopedSecretAdapter};
use crate::cloud_bootstrap::CLOUD_SANDBOX_PLUGIN_ID;

/// Strict secret key prefix for per-sandbox encrypted `envdAccessToken` records stored in
/// `plugin_encrypted_secrets` under `(tenant_id, "agistack.cloud-sandbox")`.
pub const SANDBOX_TOKEN_SECRET_PREFIX: &str = "ws_sbx_token:";

/// Validate a sandbox identifier before forming an encrypted secret vault key.
pub fn validate_sandbox_secret_id(sandbox_id: &str) -> SandboxProviderResult<&str> {
    let trimmed = sandbox_id.trim();
    let valid = !trimmed.is_empty()
        && trimmed.len() <= 128
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !valid {
        return Err(SandboxProviderError::InvalidConfig(
            "invalid sandbox_id for encrypted envdAccessToken vault key".into(),
        ));
    }
    Ok(trimmed)
}

/// Format the scoped vault key (`ws_sbx_token:<sandbox_id>`) stored under
/// `(tenant_id, "agistack.cloud-sandbox")`.
pub fn format_sandbox_token_secret_key(sandbox_id: &str) -> SandboxProviderResult<String> {
    let clean = validate_sandbox_secret_id(sandbox_id)?;
    Ok(format!("{SANDBOX_TOKEN_SECRET_PREFIX}{clean}"))
}

/// Build the Host [`ScopedSecretPort`] (shared PostgreSQL AES-256-GCM vault when configured,
/// or local `ApplicationCredentialVault` fallback).
pub fn build_host_secret_port(
    cloud_pg: Option<&PgStore>,
    shared_vault_cipher: Option<SecretCipher>,
    local_vault: Option<Arc<ApplicationCredentialVault>>,
) -> Option<Arc<dyn ScopedSecretPort>> {
    if let (Some(pg), Some(cipher)) = (cloud_pg, shared_vault_cipher) {
        let adapter = Arc::new(PgScopedSecretAdapter::new(pg.secret_store(), cipher));
        tracing::info!(
            key_fingerprint = %adapter.key_fingerprint(),
            "attached multi-replica PostgreSQL encrypted secret vault"
        );
        return Some(adapter);
    }
    if cloud_pg.is_some() {
        tracing::warn!(
            "cloud PostgreSQL mode booting without AGISTACK_VAULT_MASTER_KEY; falling back to pod-local ApplicationCredentialVault (set AGISTACK_VAULT_MASTER_KEY + AGISTACK_REQUIRE_SHARED_VAULT=1 for multi-replica)"
        );
    }
    local_vault.map(|v| Arc::new(VaultScopedSecretAdapter::new(v)) as Arc<dyn ScopedSecretPort>)
}

/// Encrypted secret vault adapter strictly storing `envdAccessToken` inside
/// `plugin_encrypted_secrets` / `ApplicationCredentialVault` (never in `agent_workspaces` or logs).
#[derive(Clone)]
pub struct PgSandboxTokenVault {
    secrets: Arc<dyn ScopedSecretPort>,
}

impl PgSandboxTokenVault {
    pub fn new(secrets: Arc<dyn ScopedSecretPort>) -> Self {
        Self { secrets }
    }
}

#[async_trait]
impl SandboxTokenSecretPort for PgSandboxTokenVault {
    async fn save_token(
        &self,
        tenant_id: &str,
        sandbox_id: &str,
        token: &str,
    ) -> SandboxProviderResult<()> {
        let key = format_sandbox_token_secret_key(sandbox_id)?;
        if token.trim().is_empty() {
            return Err(SandboxProviderError::InvalidConfig(
                "refusing to persist empty envdAccessToken".into(),
            ));
        }
        self.secrets
            .set_secret(tenant_id, CLOUD_SANDBOX_PLUGIN_ID, &key, token)
            .await
            .map_err(|e| {
                SandboxProviderError::Execution(format!(
                    "failed to store encrypted sandbox access token: {e}"
                ))
            })
    }

    async fn load_token(
        &self,
        tenant_id: &str,
        sandbox_id: &str,
    ) -> SandboxProviderResult<Option<String>> {
        let key = format_sandbox_token_secret_key(sandbox_id)?;
        self.secrets
            .get_secret(tenant_id, CLOUD_SANDBOX_PLUGIN_ID, &key)
            .await
            .map_err(|e| {
                SandboxProviderError::Execution(format!(
                    "failed to load encrypted sandbox access token: {e}"
                ))
            })
    }

    async fn delete_token(&self, tenant_id: &str, sandbox_id: &str) -> SandboxProviderResult<()> {
        let key = format_sandbox_token_secret_key(sandbox_id)?;
        self.secrets
            .delete_secret(tenant_id, CLOUD_SANDBOX_PLUGIN_ID, &key)
            .await
            .map(|_| ())
            .map_err(|e| {
                SandboxProviderError::Execution(format!(
                    "failed to delete encrypted sandbox access token: {e}"
                ))
            })
    }
}

fn map_core_err(err: CoreError) -> SandboxProviderError {
    let msg = err.to_string();
    if msg.contains("WORKSPACE_RECONCILING")
        || msg.contains("WORKSPACE_LEASE_HELD")
        || msg.contains("WORKSPACE_LEASE_FENCE_REJECTED")
        || msg.contains("WORKSPACE_LEASE_EXPIRED")
        || msg.contains("WORKSPACE_INTENT_MISMATCH")
        || msg.contains("WORKSPACE_DELETING")
    {
        return SandboxProviderError::Conflict(msg);
    }
    if msg.contains("DURABILITY_VIOLATION") {
        return SandboxProviderError::DurabilityViolation(msg);
    }
    if msg.contains("WORKSPACE_NOT_FOUND") {
        return SandboxProviderError::NotFound(msg);
    }
    SandboxProviderError::Execution(msg)
}

fn map_ws_row(r: PgAgentWorkspaceRow) -> WorkspaceRecord {
    WorkspaceRecord {
        tenant_id: r.tenant_id,
        project_id: r.project_id,
        workspace_id: r.workspace_id,
        owner_user_id: r.owner_user_id,
        name: r.name,
        visibility: r.visibility,
        provider_id: r.provider_id,
        persistence_mode: r.persistence_mode,
        cube_volume_id: r.cube_volume_id,
        volume_driver: r.volume_driver,
        mount_path: r.mount_path,
        writeback_mode: r.writeback_mode,
        active_sandbox_id: r.active_sandbox_id,
        active_sandbox_state: r.active_sandbox_state,
        active_sandbox_backend: r.active_sandbox_backend,
        active_pause_snapshot_id: r.active_pause_snapshot_id,
        active_pause_remote_status: r.active_pause_remote_status,
        pending_create_intent_id: r.pending_create_intent_id,
        pending_create_lease_epoch: r.pending_create_lease_epoch,
        pending_create_started_at_ms: r.pending_create_started_at_ms,
        lifecycle_state: r.lifecycle_state,
        persistence_status: r.persistence_status,
        quota_max_bytes: r.quota_max_bytes,
        created_at_ms: r.created_at_ms,
        updated_at_ms: r.updated_at_ms,
    }
}

fn map_reconciling_row(r: PgReconcilingWorkspaceRow) -> ReconcilingWorkspaceRecord {
    ReconcilingWorkspaceRecord {
        workspace: map_ws_row(r.workspace),
        lease_epoch: r.lease_epoch,
    }
}

fn map_binding_row(r: PgWorkspaceSessionBindingRow) -> WorkspaceSessionBinding {
    WorkspaceSessionBinding {
        tenant_id: r.tenant_id,
        project_id: r.project_id,
        session_id: r.session_id,
        workspace_id: r.workspace_id,
        access_mode: r.access_mode,
        task_state: r.task_state,
        updated_at_ms: r.updated_at_ms,
    }
}

fn map_gc_row(r: PgVolumeGcRow) -> WorkspaceVolumeGcRecord {
    WorkspaceVolumeGcRecord {
        tenant_id: r.tenant_id,
        project_id: r.project_id,
        workspace_id: r.workspace_id,
        cube_volume_id: r.cube_volume_id,
        reason: r.reason,
        enqueued_at_ms: r.enqueued_at_ms,
        last_attempt_ms: r.last_attempt_ms,
        attempt_count: r.attempt_count,
        last_error: r.last_error,
    }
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
        let default_volume_driver = std::env::var("AGISTACK_WORKSPACE_VOLUME_DRIVER")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "juicefs".to_string());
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
    ) -> SandboxProviderResult<bool> {
        self.store
            .tx_admin_recover_reconciling(tenant_id, project_id, workspace_id)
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
}

mod reconciler;
#[cfg(test)]
pub use reconciler::run_workspace_reconcile_pass;
pub use reconciler::{spawn_workspace_reconciler, DEFAULT_WORKSPACE_RECONCILE_INTERVAL};

#[cfg(test)]
mod pg16_tests;
#[cfg(test)]
mod review_regression_tests;
#[cfg(test)]
mod tests;
