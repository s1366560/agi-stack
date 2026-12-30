//! Decoupled workspace coordination & encrypted sandbox token ports for [`crate::SessionSandboxManager`].
//!
//! Keeps `agistack-sandbox-provider` strictly free of `sqlx` / `agistack-storage-pg`
//! dependencies while enabling multi-replica Cloud PostgreSQL single-writer fencing,
//! cross-Pod warm reconnect via encrypted `envdAccessToken`, `TX-Intent`/`TX-Commit`,
//! fail-closed reconciliation, and 3-phase volume garbage collection (RFC 0002 Stages 3-4).

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::provider::SandboxProviderResult;

/// Default single-writer workspace lease TTL (30 seconds, matching RFC 0002 §4.4).
pub const DEFAULT_WORKSPACE_LEASE_TTL_MS: i64 = 30_000;

/// Authoritative workspace record mirrored from PostgreSQL `agent_workspaces`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRecord {
    pub tenant_id: String,
    pub project_id: String,
    pub workspace_id: String,
    pub owner_user_id: String,
    pub name: String,
    pub visibility: String,
    pub provider_id: String,
    pub persistence_mode: String,
    pub cube_volume_id: Option<String>,
    pub volume_driver: Option<String>,
    pub mount_path: String,
    pub writeback_mode: String,
    pub active_sandbox_id: Option<String>,
    pub active_sandbox_state: Option<String>,
    pub active_sandbox_backend: Option<String>,
    pub active_pause_snapshot_id: Option<String>,
    pub active_pause_remote_status: Option<String>,
    pub pending_create_intent_id: Option<String>,
    pub pending_create_lease_epoch: Option<i64>,
    pub pending_create_started_at_ms: Option<i64>,
    pub lifecycle_state: String,
    pub persistence_status: String,
    pub quota_max_bytes: Option<i64>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Session-to-workspace binding mirrored from PostgreSQL `workspace_session_bindings`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSessionBinding {
    pub tenant_id: String,
    pub project_id: String,
    pub session_id: String,
    pub workspace_id: String,
    pub access_mode: String,
    pub task_state: String,
    pub updated_at_ms: i64,
}

/// Granted single-writer workspace lease token from `workspace_leases`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceLeaseGrant {
    pub lease_owner: String,
    pub lease_epoch: i64,
    pub lease_expires_at_ms: i64,
    pub took_over_expired: bool,
    pub dirty_exec_in_flight: bool,
}

/// Result of attempting to acquire a single-writer workspace lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceLeaseAcquireResult {
    Acquired(WorkspaceLeaseGrant),
    Held {
        owner: String,
        lease_expires_at_ms: i64,
    },
}

/// Input parameters for creating a durable workspace record.
#[derive(Debug, Clone)]
pub struct CreateWorkspaceSpec {
    pub tenant_id: String,
    pub project_id: String,
    pub workspace_id: String,
    pub owner_user_id: String,
    pub name: String,
    pub visibility: String,
    pub provider_id: String,
    pub persistence_mode: String,
    pub cube_volume_id: Option<String>,
    pub volume_driver: Option<String>,
    pub mount_path: String,
    pub writeback_mode: String,
    pub lifecycle_state: String,
    pub persistence_status: String,
    pub quota_max_bytes: Option<i64>,
}

/// Input parameters for fenced `TX-Commit` sandbox attachment.
#[derive(Debug, Clone)]
pub struct CommitSandboxAttachSpec {
    pub tenant_id: String,
    pub project_id: String,
    pub workspace_id: String,
    pub lease_owner: String,
    pub lease_epoch: i64,
    pub intent_id: String,
    pub sandbox_id: String,
    pub sandbox_state: String,
    pub sandbox_backend: Option<String>,
}

/// Input parameters for fenced workspace persistence status updates (RFC 0002 §3.4).
#[derive(Debug, Clone)]
pub struct PersistenceStatusUpdate {
    pub tenant_id: String,
    pub project_id: String,
    pub workspace_id: String,
    pub lease_owner: String,
    pub lease_epoch: i64,
    pub persistence_status: String,
    pub active_pause_snapshot_id: Option<String>,
    pub active_pause_remote_status: Option<String>,
    pub flushed_on_unmount: bool,
}

/// Separated VM snapshot metadata mirrored from `workspace_vm_snapshots`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceVmSnapshotRecord {
    pub tenant_id: String,
    pub project_id: String,
    pub workspace_id: String,
    pub vm_snapshot_id: String,
    pub mode: String,
    pub backend: Option<String>,
    pub remote_status: Option<String>,
    pub attached_volume_ids_json: Value,
    pub covers_external_volume: bool,
    pub expires_at_ms: Option<i64>,
    pub created_by_user_id: Option<String>,
    pub created_at_ms: i64,
}

/// Separated volume-native logical version metadata mirrored from `workspace_volume_versions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceVolumeVersionRecord {
    pub tenant_id: String,
    pub project_id: String,
    pub workspace_id: String,
    pub version_id: String,
    pub version_kind: String,
    pub ref_value: String,
    pub verified_durable: bool,
    pub summary_json: Option<Value>,
    pub created_by_user_id: Option<String>,
    pub created_at_ms: i64,
}

/// Pending external Volume deletion entry mirrored from `workspace_volume_gc_queue`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceVolumeGcRecord {
    pub tenant_id: String,
    pub project_id: String,
    pub workspace_id: String,
    pub cube_volume_id: String,
    pub reason: String,
    pub enqueued_at_ms: i64,
    pub last_attempt_ms: Option<i64>,
    pub attempt_count: i32,
    pub last_error: Option<String>,
}

/// Reconciling workspace paired with its live `workspace_leases.lease_epoch` (C1 / I5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcilingWorkspaceRecord {
    pub workspace: WorkspaceRecord,
    pub lease_epoch: i64,
}

/// Parameters for intent-fenced reconciliation completion (Condition A / Condition B).
#[derive(Debug, Clone)]
pub struct CompleteReconcileSpec {
    pub tenant_id: String,
    pub project_id: String,
    pub workspace_id: String,
    pub expected_intent_id: Option<String>,
    pub caller_lease_owner: Option<String>,
    pub caller_lease_epoch: Option<i64>,
    pub preserve_interrupted: bool,
}

/// Parameters for intent- and lease-fenced transition to `'reconciling'` (NEW-M2).
#[derive(Debug, Clone)]
pub struct MarkReconcilingSpec {
    pub tenant_id: String,
    pub project_id: String,
    pub workspace_id: String,
    pub expected_intent_id: Option<String>,
    pub caller_lease_owner: Option<String>,
    pub caller_lease_epoch: Option<i64>,
}

/// Parameters for fenced `active_sandbox_state` transitions (e.g. `'paused'` / `'running'`).
#[derive(Debug, Clone)]
pub struct UpdateActiveSandboxStateSpec {
    pub tenant_id: String,
    pub project_id: String,
    pub workspace_id: String,
    pub lease_owner: String,
    pub lease_epoch: i64,
    pub expected_sandbox_id: String,
    pub sandbox_state: String,
}

/// Encrypted secret port strictly isolating per-sandbox `envdAccessToken` values
/// (backed in Cloud by PG `plugin_encrypted_secrets` AES-256-GCM AAD, never stored in
/// `agent_workspaces` or structured logs).
#[async_trait]
pub trait SandboxTokenSecretPort: Send + Sync {
    async fn save_token(
        &self,
        tenant_id: &str,
        sandbox_id: &str,
        token: &str,
    ) -> SandboxProviderResult<()>;

    async fn load_token(
        &self,
        tenant_id: &str,
        sandbox_id: &str,
    ) -> SandboxProviderResult<Option<String>>;

    async fn delete_token(&self, tenant_id: &str, sandbox_id: &str) -> SandboxProviderResult<()>;
}

/// Actor identity context used to enforce tenant, project, owner, tenant-admin,
/// and platform-superadmin ACL boundaries on coordinated workspaces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceActorContext {
    pub tenant_id: String,
    pub project_id: String,
    pub user_id: String,
    pub is_tenant_admin: bool,
    pub is_platform_superadmin: bool,
}

impl WorkspaceActorContext {
    fn norm_tenant(raw: &str) -> &str {
        let t = raw.trim();
        if t.is_empty() {
            "default"
        } else {
            t
        }
    }

    fn norm_project(raw: &str) -> &str {
        let p = raw.trim();
        if p.is_empty() {
            "default"
        } else {
            p
        }
    }

    /// Returns `true` when the actor is authorized to inspect `ws` without leaking cross-tenant
    /// or private-workspace existence.
    pub fn can_read(&self, ws: &WorkspaceRecord) -> bool {
        if Self::norm_tenant(&ws.tenant_id) != Self::norm_tenant(&self.tenant_id)
            || Self::norm_project(&ws.project_id) != Self::norm_project(&self.project_id)
        {
            return false;
        }
        if self.is_platform_superadmin || self.is_tenant_admin {
            return true;
        }
        match ws.visibility.as_str() {
            "private" => ws.owner_user_id == self.user_id,
            "project_shared" => true,
            _ => false,
        }
    }

    /// Returns `true` when the actor is authorized to mutate or delete `ws`
    /// (`owner_user_id == actor.user_id || is_tenant_admin || is_platform_superadmin` within the
    /// matching tenant and project scope).
    pub fn can_manage(&self, ws: &WorkspaceRecord) -> bool {
        if Self::norm_tenant(&ws.tenant_id) != Self::norm_tenant(&self.tenant_id)
            || Self::norm_project(&ws.project_id) != Self::norm_project(&self.project_id)
        {
            return false;
        }
        self.is_platform_superadmin || self.is_tenant_admin || ws.owner_user_id == self.user_id
    }
}

/// Authoritative multi-replica workspace coordination port injected by `apps/host`
/// in Cloud PG+S3 mode.
#[async_trait]
pub trait WorkspaceCoordinationPort: Send + Sync {
    fn replica_id(&self) -> &str;
    fn default_project_id(&self) -> &str;
    fn default_volume_driver(&self) -> &str {
        "juicefs"
    }
    fn lease_ttl_ms(&self) -> i64 {
        DEFAULT_WORKSPACE_LEASE_TTL_MS
    }
    fn provider_enforced_fencing(&self) -> bool {
        false
    }
    fn token_vault(&self) -> &dyn SandboxTokenSecretPort;

    async fn find_workspace_for_session(
        &self,
        tenant_id: &str,
        project_id: &str,
        session_id: &str,
    ) -> SandboxProviderResult<Option<(WorkspaceRecord, WorkspaceSessionBinding)>>;

    async fn get_workspace(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
    ) -> SandboxProviderResult<Option<WorkspaceRecord>>;

    async fn create_workspace(
        &self,
        spec: CreateWorkspaceSpec,
    ) -> SandboxProviderResult<WorkspaceRecord>;

    async fn mark_workspace_ready(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
    ) -> SandboxProviderResult<bool>;

    async fn mark_workspace_failed(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
    ) -> SandboxProviderResult<bool>;

    async fn upsert_session_binding(
        &self,
        binding: WorkspaceSessionBinding,
    ) -> SandboxProviderResult<()>;

    /// Atomically claim the initial session binding (`ON CONFLICT DO NOTHING`, returning
    /// `(binding, true)` if newly claimed or `(winner, false)` if already bound).
    async fn claim_initial_session_binding(
        &self,
        binding: WorkspaceSessionBinding,
    ) -> SandboxProviderResult<(WorkspaceSessionBinding, bool)>;

    async fn acquire_lease(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        lease_owner: &str,
        ttl_ms: i64,
    ) -> SandboxProviderResult<WorkspaceLeaseAcquireResult>;

    async fn renew_lease(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        lease_owner: &str,
        lease_epoch: i64,
        ttl_ms: i64,
    ) -> SandboxProviderResult<Option<i64>>;

    async fn release_lease(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        lease_owner: &str,
        lease_epoch: i64,
    ) -> SandboxProviderResult<bool>;

    async fn set_dirty_exec(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        lease_owner: &str,
        lease_epoch: i64,
        dirty: bool,
    ) -> SandboxProviderResult<bool>;

    async fn tx_record_create_intent(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        lease_owner: &str,
        lease_epoch: i64,
        intent_id: &str,
    ) -> SandboxProviderResult<i64>;

    async fn tx_commit_sandbox_attach(
        &self,
        spec: CommitSandboxAttachSpec,
    ) -> SandboxProviderResult<()>;

    async fn tx_clear_create_intent_on_definite_rejection(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        lease_owner: &str,
        lease_epoch: i64,
        intent_id: &str,
    ) -> SandboxProviderResult<bool>;

    async fn tx_mark_reconciling(&self, spec: MarkReconcilingSpec) -> SandboxProviderResult<bool>;

    async fn tx_complete_reconcile_condition_a(
        &self,
        spec: CompleteReconcileSpec,
    ) -> SandboxProviderResult<bool>;

    async fn tx_admin_recover_reconciling(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        expected_intent_id: Option<&str>,
    ) -> SandboxProviderResult<bool>;

    async fn tx_clear_stale_active_sandbox(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        lease_owner: &str,
        lease_epoch: i64,
        expected_sandbox_id: &str,
    ) -> SandboxProviderResult<bool>;

    async fn tx_update_active_sandbox_state(
        &self,
        spec: UpdateActiveSandboxStateSpec,
    ) -> SandboxProviderResult<bool>;

    async fn update_persistence_status(
        &self,
        update: PersistenceStatusUpdate,
    ) -> SandboxProviderResult<()>;

    async fn list_reconciling_workspaces(
        &self,
        limit: i64,
    ) -> SandboxProviderResult<Vec<ReconcilingWorkspaceRecord>>;

    async fn list_stale_provisioning_workspaces(
        &self,
        older_than_ms: i64,
        limit: i64,
    ) -> SandboxProviderResult<Vec<WorkspaceRecord>>;

    async fn mark_deleting_and_enqueue_volume_gc(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        cube_volume_id: &str,
        reason: &str,
    ) -> SandboxProviderResult<bool>;

    async fn list_pending_volume_gc(
        &self,
        limit: i64,
    ) -> SandboxProviderResult<Vec<WorkspaceVolumeGcRecord>>;

    async fn record_volume_gc_attempt(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        cube_volume_id: &str,
        last_error: Option<&str>,
    ) -> SandboxProviderResult<bool>;

    async fn confirm_volume_deleted(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        cube_volume_id: &str,
    ) -> SandboxProviderResult<bool>;

    /// List workspaces visible to `actor` within `(actor.tenant_id, actor.project_id)`.
    async fn list_workspaces_for_actor(
        &self,
        _actor: &WorkspaceActorContext,
        _limit: i64,
    ) -> SandboxProviderResult<Vec<WorkspaceRecord>> {
        Err(crate::provider::SandboxProviderError::Unsupported(
            "workspace_coordinator".into(),
            "list_workspaces_for_actor is not implemented by this coordinator".into(),
        ))
    }

    /// Fetch one workspace strictly enforcing `actor` tenant/project/owner ACL.
    async fn get_workspace_for_actor(
        &self,
        _actor: &WorkspaceActorContext,
        _workspace_id: &str,
    ) -> SandboxProviderResult<Option<WorkspaceRecord>> {
        Err(crate::provider::SandboxProviderError::Unsupported(
            "workspace_coordinator".into(),
            "get_workspace_for_actor is not implemented by this coordinator".into(),
        ))
    }

    /// List separated VM snapshots (memory/rootfs only; `covers_external_volume == false`).
    async fn list_vm_snapshots(
        &self,
        _tenant_id: &str,
        _project_id: &str,
        _workspace_id: &str,
        _limit: i64,
    ) -> SandboxProviderResult<Vec<WorkspaceVmSnapshotRecord>> {
        Err(crate::provider::SandboxProviderError::Unsupported(
            "workspace_coordinator".into(),
            "list_vm_snapshots is not implemented by this coordinator".into(),
        ))
    }

    /// Record a VM snapshot reference; implementations MUST reject `covers_external_volume == true`.
    async fn record_vm_snapshot(
        &self,
        _record: &WorkspaceVmSnapshotRecord,
    ) -> SandboxProviderResult<()> {
        Err(crate::provider::SandboxProviderError::Unsupported(
            "workspace_coordinator".into(),
            "record_vm_snapshot is not implemented by this coordinator".into(),
        ))
    }

    /// List separated logical external volume versions (`git_commit`, `storage_native_clone`,
    /// `backup_checkpoint`).
    async fn list_volume_versions(
        &self,
        _tenant_id: &str,
        _project_id: &str,
        _workspace_id: &str,
        _limit: i64,
    ) -> SandboxProviderResult<Vec<WorkspaceVolumeVersionRecord>> {
        Err(crate::provider::SandboxProviderError::Unsupported(
            "workspace_coordinator".into(),
            "list_volume_versions is not implemented by this coordinator".into(),
        ))
    }

    /// Record an external volume logical version reference decoupled from VM snapshots.
    async fn record_volume_version(
        &self,
        _record: &WorkspaceVolumeVersionRecord,
    ) -> SandboxProviderResult<()> {
        Err(crate::provider::SandboxProviderError::Unsupported(
            "workspace_coordinator".into(),
            "record_volume_version is not implemented by this coordinator".into(),
        ))
    }

    /// Look up any pending 3-phase volume GC entry for a workspace.
    async fn get_volume_gc_entry(
        &self,
        _tenant_id: &str,
        _project_id: &str,
        _workspace_id: &str,
    ) -> SandboxProviderResult<Option<WorkspaceVolumeGcRecord>> {
        Err(crate::provider::SandboxProviderError::Unsupported(
            "workspace_coordinator".into(),
            "get_volume_gc_entry is not implemented by this coordinator".into(),
        ))
    }

    /// Mark an ephemeral workspace (`cube_volume_id IS NULL`) deleted under a live lease fence
    /// without volume GC, rejecting any unresolved `pending_create_intent_id`.
    async fn mark_workspace_deleted_no_volume(
        &self,
        _tenant_id: &str,
        _project_id: &str,
        _workspace_id: &str,
        _lease_owner: &str,
        _lease_epoch: i64,
    ) -> SandboxProviderResult<bool> {
        Err(crate::provider::SandboxProviderError::Unsupported(
            "workspace_coordinator".into(),
            "mark_workspace_deleted_no_volume is not implemented by this coordinator".into(),
        ))
    }
}
