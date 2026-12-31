//! Lease-fenced coordinated workspace VM snapshot and external volume version operations.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::provider::{now_ms, SandboxProviderError, SandboxProviderResult};
use crate::provider_workspace::{RemotePersistenceStatus, VmSnapshotCreateSpec, VmSnapshotMode};
use crate::session_manager::SessionSandboxManager;
use crate::workspace_store_port::{
    WorkspaceActorContext, WorkspaceVmSnapshotRecord, WorkspaceVolumeVersionRecord,
};

/// Result of creating a VM snapshot on a coordinated workspace's active sandbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateCoordinatedSnapshotOutcome {
    pub snapshot: WorkspaceVmSnapshotRecord,
    pub cross_node_ready: bool,
}

/// Input parameters for recording a lease-fenced external volume version.
#[derive(Debug, Clone)]
pub struct RecordCoordinatedVolumeVersionSpec {
    pub version_id: String,
    pub version_kind: String,
    pub ref_value: String,
    pub verified_durable: bool,
    pub summary_json: Option<Value>,
}

fn remote_status_wire_str(status: RemotePersistenceStatus, backend: Option<&str>) -> &'static str {
    if backend.is_some_and(|b| b.eq_ignore_ascii_case("xfs")) {
        return "local_only";
    }
    match status {
        RemotePersistenceStatus::Pending => "pending",
        RemotePersistenceStatus::InProgress => "inprogress",
        RemotePersistenceStatus::Ready => "ready",
        RemotePersistenceStatus::Failed => "failed",
        RemotePersistenceStatus::LocalOnly | RemotePersistenceStatus::Unknown => "local_only",
    }
}

impl SessionSandboxManager {
    /// Trigger a lease-fenced VM snapshot on the workspace's active sandbox, persist it strictly
    /// with `covers_external_volume = false`, classify `remote_status` (`xfs` empty -> `local_only`),
    /// and reject `mode="fs-only"` when a writable external volume is mounted (`409`).
    pub async fn create_coordinated_workspace_vm_snapshot(
        &self,
        actor: &WorkspaceActorContext,
        workspace_id: &str,
        spec: VmSnapshotCreateSpec,
    ) -> SandboxProviderResult<CreateCoordinatedSnapshotOutcome> {
        let coord = self.workspace_coordinator().ok_or_else(|| {
            SandboxProviderError::Unsupported(
                "workspace_coordinator".into(),
                "workspace coordination is not enabled".into(),
            )
        })?;
        let Some(ws) = coord.get_workspace_for_actor(actor, workspace_id).await? else {
            return Err(SandboxProviderError::NotFound(format!(
                "workspace '{workspace_id}' not found"
            )));
        };
        if !actor.can_manage(&ws) {
            return Err(SandboxProviderError::PermissionDenied(format!(
                "actor '{}' is not authorized to snapshot workspace '{}'",
                actor.user_id, ws.workspace_id
            )));
        }
        let provider = self.active_provider();
        if !matches!(ws.lifecycle_state.as_str(), "attached" | "ready") {
            return Err(SandboxProviderError::Conflict(format!(
                "workspace '{}' in lifecycle_state '{}' cannot be snapshotted",
                ws.workspace_id, ws.lifecycle_state
            )));
        }
        if ws.pending_create_intent_id.is_some() {
            return Err(SandboxProviderError::Conflict(format!(
                "WORKSPACE_RECONCILING: workspace '{}' has an unresolved sandbox creation intent",
                ws.workspace_id
            )));
        }
        if ws.provider_id != provider.provider_id() {
            return Err(SandboxProviderError::Conflict(format!(
                "workspace '{}' belongs to provider '{}', not active provider '{}'",
                ws.workspace_id,
                ws.provider_id,
                provider.provider_id()
            )));
        }

        let lease = self.acquire_op_lease(&coord, &ws, "op-snap").await?;
        let result = async {
            let Some(fresh_ws) = coord
                .get_workspace(&ws.tenant_id, &ws.project_id, &ws.workspace_id)
                .await?
            else {
                return Err(SandboxProviderError::NotFound(format!(
                    "workspace '{}' not found",
                    ws.workspace_id
                )));
            };
            if !matches!(fresh_ws.lifecycle_state.as_str(), "attached" | "ready") {
                return Err(SandboxProviderError::Conflict(format!(
                    "workspace '{}' in lifecycle_state '{}' cannot be snapshotted",
                    fresh_ws.workspace_id, fresh_ws.lifecycle_state
                )));
            }
            if fresh_ws.pending_create_intent_id.is_some() {
                return Err(SandboxProviderError::Conflict(format!(
                    "WORKSPACE_RECONCILING: workspace '{}' has an unresolved sandbox creation intent",
                    fresh_ws.workspace_id
                )));
            }
            if fresh_ws.provider_id != provider.provider_id() {
                return Err(SandboxProviderError::Conflict(format!(
                    "workspace '{}' belongs to provider '{}', not active provider '{}'",
                    fresh_ws.workspace_id,
                    fresh_ws.provider_id,
                    provider.provider_id()
                )));
            }
            let Some(sbx_id) = fresh_ws.active_sandbox_id.as_deref() else {
                return Err(SandboxProviderError::Conflict(format!(
                    "workspace '{}' has no active sandbox to snapshot",
                    fresh_ws.workspace_id
                )));
            };
            if spec.mode == VmSnapshotMode::FsOnly
                && (fresh_ws.persistence_mode == "durable_volume"
                    || fresh_ws.cube_volume_id.is_some())
            {
                return Err(SandboxProviderError::Conflict(
                    "snapshot_filesystem_only_shared_volume_unsupported: mode='fs-only' is rejected when a writable external volume is mounted".into(),
                ));
            }

            let info = provider.create_vm_snapshot(sbx_id, spec).await?;
            let backend = info
                .backend
                .clone()
                .or_else(|| fresh_ws.active_sandbox_backend.clone());
            let remote_status = remote_status_wire_str(info.remote_status, backend.as_deref());
            let cross_node_ready = remote_status == "ready"
                && !backend
                    .as_deref()
                    .is_some_and(|b| b.eq_ignore_ascii_case("xfs"));
            let mut attached_volume_ids: Vec<String> = info
                .volume_mounts
                .iter()
                .map(|m| m.volume_id.clone())
                .collect();
            if attached_volume_ids.is_empty() {
                if let Some(ref vol_id) = fresh_ws.cube_volume_id {
                    attached_volume_ids.push(vol_id.clone());
                }
            }
            let record = WorkspaceVmSnapshotRecord {
                tenant_id: fresh_ws.tenant_id,
                project_id: fresh_ws.project_id,
                workspace_id: fresh_ws.workspace_id,
                vm_snapshot_id: info.snapshot_id,
                mode: info.mode.as_wire_str().to_string(),
                backend,
                remote_status: Some(remote_status.to_string()),
                attached_volume_ids_json: json!(attached_volume_ids),
                // Non-negotiable invariant (RFC 0002 §3.2): VM snapshots NEVER cover external volumes.
                covers_external_volume: false,
                expires_at_ms: info.expires_at_ms.map(|v| v as i64),
                created_by_user_id: Some(actor.user_id.clone()),
                created_at_ms: info.created_at_ms.unwrap_or_else(now_ms) as i64,
            };
            coord.record_vm_snapshot(&record).await?;
            Ok(CreateCoordinatedSnapshotOutcome {
                snapshot: record,
                cross_node_ready,
            })
        }
        .await;
        Self::release_op_lease(&coord, &ws, lease, false).await;
        result
    }

    /// Record a lease-fenced external volume logical version (`git_commit` / `storage_native_clone`
    /// / `backup_checkpoint`), enforcing lifecycle safety and `verified_durable` honesty.
    pub async fn record_coordinated_workspace_volume_version(
        &self,
        actor: &WorkspaceActorContext,
        workspace_id: &str,
        spec: RecordCoordinatedVolumeVersionSpec,
    ) -> SandboxProviderResult<WorkspaceVolumeVersionRecord> {
        let coord = self.workspace_coordinator().ok_or_else(|| {
            SandboxProviderError::Unsupported(
                "workspace_coordinator".into(),
                "workspace coordination is not enabled".into(),
            )
        })?;
        let Some(ws) = coord.get_workspace_for_actor(actor, workspace_id).await? else {
            return Err(SandboxProviderError::NotFound(format!(
                "workspace '{workspace_id}' not found"
            )));
        };
        if !actor.can_manage(&ws) {
            return Err(SandboxProviderError::PermissionDenied(format!(
                "actor '{}' is not authorized to record volume versions for workspace '{}'",
                actor.user_id, ws.workspace_id
            )));
        }
        if !matches!(ws.lifecycle_state.as_str(), "attached" | "ready") {
            return Err(SandboxProviderError::Conflict(format!(
                "workspace '{}' in lifecycle_state '{}' cannot record volume versions",
                ws.workspace_id, ws.lifecycle_state
            )));
        }
        if ws.pending_create_intent_id.is_some() {
            return Err(SandboxProviderError::Conflict(format!(
                "WORKSPACE_RECONCILING: workspace '{}' has an unresolved sandbox creation intent",
                ws.workspace_id
            )));
        }

        let lease = self.acquire_op_lease(&coord, &ws, "op-ver").await?;
        let result = async {
            let Some(fresh_ws) = coord
                .get_workspace(&ws.tenant_id, &ws.project_id, &ws.workspace_id)
                .await?
            else {
                return Err(SandboxProviderError::NotFound(format!(
                    "workspace '{}' not found",
                    ws.workspace_id
                )));
            };
            if !matches!(fresh_ws.lifecycle_state.as_str(), "attached" | "ready") {
                return Err(SandboxProviderError::Conflict(format!(
                    "workspace '{}' in lifecycle_state '{}' cannot record volume versions",
                    fresh_ws.workspace_id, fresh_ws.lifecycle_state
                )));
            }
            if fresh_ws.pending_create_intent_id.is_some() {
                return Err(SandboxProviderError::Conflict(format!(
                    "WORKSPACE_RECONCILING: workspace '{}' has an unresolved sandbox creation intent",
                    fresh_ws.workspace_id
                )));
            }
            if spec.verified_durable {
                let durable_ok = fresh_ws.persistence_mode == "durable_volume"
                    && fresh_ws.cube_volume_id.is_some()
                    && fresh_ws.persistence_status == "durable_confirmed";
                if !durable_ok {
                    return Err(SandboxProviderError::DurabilityViolation(
                        "DURABILITY_VIOLATION: verified_durable=true requires durable_volume with an attached cube_volume_id and persistence_status='durable_confirmed'".into(),
                    ));
                }
            }
            let record = WorkspaceVolumeVersionRecord {
                tenant_id: fresh_ws.tenant_id,
                project_id: fresh_ws.project_id,
                workspace_id: fresh_ws.workspace_id,
                version_id: spec.version_id,
                version_kind: spec.version_kind,
                ref_value: spec.ref_value,
                verified_durable: spec.verified_durable,
                summary_json: spec.summary_json,
                created_by_user_id: Some(actor.user_id.clone()),
                created_at_ms: now_ms() as i64,
            };
            coord.record_volume_version(&record).await?;
            Ok(record)
        }
        .await;
        Self::release_op_lease(&coord, &ws, lease, false).await;
        result
    }
}
