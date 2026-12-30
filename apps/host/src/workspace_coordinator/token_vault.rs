//! Encrypted per-sandbox `envdAccessToken` vault adapter and PostgreSQL-to-port row mappers
//! for [`crate::workspace_coordinator::PgWorkspaceCoordinator`].

use std::sync::Arc;

use agistack_core::ports::CoreError;
use agistack_runtime::ScopedSecretPort;
use agistack_sandbox_provider::workspace_store_port::{
    ReconcilingWorkspaceRecord, SandboxTokenSecretPort, WorkspaceActorContext, WorkspaceRecord,
    WorkspaceSessionBinding, WorkspaceVmSnapshotRecord, WorkspaceVolumeGcRecord,
    WorkspaceVolumeVersionRecord,
};
use agistack_sandbox_provider::{SandboxProviderError, SandboxProviderResult};
use agistack_storage_pg::{
    PgAgentWorkspaceRow, PgReconcilingWorkspaceRow, PgStore, PgVmSnapshotRow, PgVolumeGcRow,
    PgVolumeVersionRow, PgWorkspaceActor, PgWorkspaceSessionBindingRow,
};
use agistack_vault_auth::{ApplicationCredentialVault, SecretCipher};
use async_trait::async_trait;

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

/// Validate a CubeSandbox volume driver identifier (`^[a-z0-9_-]{1,64}$`).
pub fn validate_cubesandbox_volume_driver(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err(
            "AGISTACK_CUBESANDBOX_VOLUME_DRIVER must be non-empty and <= 64 characters".into(),
        );
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        return Err(format!(
            "AGISTACK_CUBESANDBOX_VOLUME_DRIVER '{trimmed}' must contain only ASCII lowercase alphanumeric, '-', or '_'"
        ));
    }
    Ok(trimmed.to_string())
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

pub(super) fn map_core_err(err: CoreError) -> SandboxProviderError {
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

pub(super) fn map_actor_to_pg(actor: &WorkspaceActorContext) -> PgWorkspaceActor {
    PgWorkspaceActor {
        tenant_id: actor.tenant_id.clone(),
        project_id: actor.project_id.clone(),
        user_id: actor.user_id.clone(),
        is_project_member: true,
        // Within `(actor.tenant_id, actor.project_id)`, both tenant admins and platform
        // superadmins may inspect/manage workspaces; cross-tenant access is always blocked
        // by `PgWorkspaceActor::can_access` / SQL `tenant_id = $1 AND project_id = $2`.
        is_superadmin: actor.is_tenant_admin || actor.is_platform_superadmin,
    }
}

pub(super) fn map_ws_row(r: PgAgentWorkspaceRow) -> WorkspaceRecord {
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

pub(super) fn map_reconciling_row(r: PgReconcilingWorkspaceRow) -> ReconcilingWorkspaceRecord {
    ReconcilingWorkspaceRecord {
        workspace: map_ws_row(r.workspace),
        lease_epoch: r.lease_epoch,
    }
}

pub(super) fn map_binding_row(r: PgWorkspaceSessionBindingRow) -> WorkspaceSessionBinding {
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

pub(super) fn map_gc_row(r: PgVolumeGcRow) -> WorkspaceVolumeGcRecord {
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

pub(super) fn map_vm_snapshot_row(r: PgVmSnapshotRow) -> WorkspaceVmSnapshotRecord {
    WorkspaceVmSnapshotRecord {
        tenant_id: r.tenant_id,
        project_id: r.project_id,
        workspace_id: r.workspace_id,
        vm_snapshot_id: r.vm_snapshot_id,
        mode: r.mode,
        backend: r.backend,
        remote_status: r.remote_status,
        attached_volume_ids_json: r.attached_volume_ids_json,
        covers_external_volume: r.covers_external_volume,
        expires_at_ms: r.expires_at_ms,
        created_by_user_id: r.created_by_user_id,
        created_at_ms: r.created_at_ms,
    }
}

pub(super) fn map_volume_version_row(r: PgVolumeVersionRow) -> WorkspaceVolumeVersionRecord {
    WorkspaceVolumeVersionRecord {
        tenant_id: r.tenant_id,
        project_id: r.project_id,
        workspace_id: r.workspace_id,
        version_id: r.version_id,
        version_kind: r.version_kind,
        ref_value: r.ref_value,
        verified_durable: r.verified_durable,
        summary_json: r.summary_json,
        created_by_user_id: r.created_by_user_id,
        created_at_ms: r.created_at_ms,
    }
}
