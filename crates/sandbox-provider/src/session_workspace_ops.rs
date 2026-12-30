//! Actor-scoped coordinated workspace lifecycle operations on [`SessionSandboxManager`]:
//! - 3-phase safe workspace & volume deletion (RFC 0002 §5.1)
//! - Audited platform-superadmin `reconciling` recovery with live remote safety probe
//! - Separated VM snapshot creation with `covers_external_volume = false` and `remote_status` gating

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::provider::{now_ms, SandboxInstance, SandboxProviderError, SandboxProviderResult};
use crate::provider_workspace::{RemotePersistenceStatus, VmSnapshotCreateSpec, VmSnapshotMode};
use crate::session_manager::SessionSandboxManager;
use crate::workspace_reconcile::{
    reconcile_workspace_attachments, PendingCreateIntent, WorkspaceReconcileOutcome,
    WorkspaceReconcileRequest, META_CREATE_INTENT_ID, META_PROJECT_ID, META_TENANT_ID,
    META_VOLUME_ID, META_WORKSPACE_ID,
};
use crate::workspace_store_port::{
    WorkspaceActorContext, WorkspaceRecord, WorkspaceVmSnapshotRecord,
};

const MAX_RECOVER_REASON_LEN: usize = 512;

/// Result of 3-phase safe coordinated workspace deletion (`DELETE /workspaces/{workspace_id}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteCoordinatedWorkspaceOutcome {
    pub workspace_id: String,
    pub cube_volume_id: Option<String>,
    pub lifecycle_state: String,
    pub gc_pending: bool,
    pub destroyed_sandbox_ids: Vec<String>,
    pub message: String,
}

/// Result of audited platform-superadmin recovery of a `reconciling` workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoverReconcilingWorkspaceOutcome {
    pub workspace_id: String,
    pub previous_intent_id: Option<String>,
    pub lifecycle_state: String,
    pub recovered: bool,
}

/// Result of creating a VM snapshot on a coordinated workspace's active sandbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateCoordinatedSnapshotOutcome {
    pub snapshot: WorkspaceVmSnapshotRecord,
    pub cross_node_ready: bool,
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

fn remote_sandbox_matches_workspace(sbx: &SandboxInstance, ws: &WorkspaceRecord) -> bool {
    if ws.active_sandbox_id.as_deref() == Some(sbx.sandbox_id.as_str()) {
        return true;
    }
    if let Some(ref intent_id) = ws.pending_create_intent_id {
        if sbx.metadata.get(META_CREATE_INTENT_ID).map(String::as_str) == Some(intent_id.as_str()) {
            return true;
        }
    }
    if let Some(ref vol_id) = ws.cube_volume_id {
        if sbx.volume_mounts.iter().any(|m| m.volume_id == *vol_id) {
            return true;
        }
        if sbx.metadata.get(META_VOLUME_ID).map(String::as_str) == Some(vol_id.as_str()) {
            return true;
        }
    }
    sbx.metadata.get(META_TENANT_ID).map(String::as_str) == Some(ws.tenant_id.as_str())
        && sbx.metadata.get(META_PROJECT_ID).map(String::as_str) == Some(ws.project_id.as_str())
        && sbx.metadata.get(META_WORKSPACE_ID).map(String::as_str) == Some(ws.workspace_id.as_str())
}

impl SessionSandboxManager {
    fn clear_local_workspace_state(&self, ws: &WorkspaceRecord) {
        let mut session_keys = Vec::new();
        if let Ok(mut coord_leases) = self.coordinated_leases.write() {
            coord_leases.retain(|key, active| {
                let matched = key.0 == ws.tenant_id
                    && active.project_id == ws.project_id
                    && active.workspace_id == ws.workspace_id;
                if matched {
                    session_keys.push(key.clone());
                }
                !matched
            });
        }
        if let Ok(mut leases) = self.leases.write() {
            leases.retain(|key, lease| {
                let matched_session = session_keys.contains(key);
                let matched_sbx = ws
                    .active_sandbox_id
                    .as_deref()
                    .is_some_and(|id| lease.sandbox_id == id && lease.tenant_id == ws.tenant_id);
                !(matched_session || matched_sbx)
            });
        }
        if let Ok(mut mounts) = self.session_volume_mounts.write() {
            for key in &session_keys {
                mounts.remove(key);
            }
        }
        if let Some(ref vol_id) = ws.cube_volume_id {
            if let Ok(mut owners) = self.writable_volume_owners.write() {
                owners.remove(vol_id);
            }
        }
    }

    /// Execute RFC 0002 §5.1 3-phase safe workspace deletion strictly honoring actor ACLs
    /// and never dropping PG tracking rows prior to provider-confirmed volume deletion.
    pub async fn delete_coordinated_workspace(
        &self,
        actor: &WorkspaceActorContext,
        workspace_id: &str,
    ) -> SandboxProviderResult<DeleteCoordinatedWorkspaceOutcome> {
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
                "actor '{}' is not authorized to delete workspace '{}'",
                actor.user_id, ws.workspace_id
            )));
        }
        if ws.lifecycle_state == "deleted" {
            return Ok(DeleteCoordinatedWorkspaceOutcome {
                workspace_id: ws.workspace_id,
                cube_volume_id: ws.cube_volume_id,
                lifecycle_state: "deleted".into(),
                gc_pending: false,
                destroyed_sandbox_ids: Vec::new(),
                message: "workspace already deleted".into(),
            });
        }

        let provider = self.active_provider();
        self.clear_local_workspace_state(&ws);

        if let Some(vol_id) = ws.cube_volume_id.as_deref() {
            // Phase 1: Atomically lock lifecycle='deleting' and enqueue volume GC FIRST
            // so all new leases and TX-Commit attachments are immediately blocked.
            coord
                .mark_deleting_and_enqueue_volume_gc(
                    &ws.tenant_id,
                    &ws.project_id,
                    &ws.workspace_id,
                    vol_id,
                    "user_delete",
                )
                .await?;

            // Phase 2: Reconcile and terminate every active, paused, creating (`unknown`),
            // or read-only sandbox mounting this volume or tagged with this workspace.
            let pending_intent =
                ws.pending_create_intent_id
                    .as_ref()
                    .map(|intent_id| PendingCreateIntent {
                        intent_id: intent_id.clone(),
                        lease_epoch: ws.pending_create_lease_epoch.unwrap_or(0),
                        started_at_ms: ws.pending_create_started_at_ms.unwrap_or(0).max(0) as u64,
                    });
            let reconcile_req = WorkspaceReconcileRequest {
                tenant_id: ws.tenant_id.clone(),
                project_id: ws.project_id.clone(),
                workspace_id: ws.workspace_id.clone(),
                volume_id: vol_id.to_string(),
                known_active_sandbox_id: ws.active_sandbox_id.clone(),
                current_lease_epoch: ws.pending_create_lease_epoch.unwrap_or(0),
                pending_intent,
                provider_enforced_fencing: coord.provider_enforced_fencing(),
                include_readonly_mounts: true,
            };

            let mut destroyed_ids = Vec::new();
            let reconcile_blocked_reason =
                match reconcile_workspace_attachments(provider.as_ref(), &reconcile_req).await {
                    Ok(WorkspaceReconcileOutcome::Cleared {
                        destroyed_sandbox_ids,
                        ..
                    }) => {
                        destroyed_ids = destroyed_sandbox_ids;
                        None
                    }
                    Ok(WorkspaceReconcileOutcome::HoldReconciling {
                        destroyed_sandbox_ids,
                        remaining_sandbox_ids,
                        reason,
                    }) => {
                        destroyed_ids = destroyed_sandbox_ids;
                        if remaining_sandbox_ids.is_empty() {
                            None
                        } else {
                            Some(reason)
                        }
                    }
                    Err(err) => Some(err.to_string()),
                };

            for dead_id in &destroyed_ids {
                let _ = coord
                    .token_vault()
                    .delete_token(&ws.tenant_id, dead_id)
                    .await;
            }
            if let Some(ref active_sbx) = ws.active_sandbox_id {
                let _ = coord
                    .token_vault()
                    .delete_token(&ws.tenant_id, active_sbx)
                    .await;
            }

            if let Some(reason) = reconcile_blocked_reason {
                let _ = coord
                    .record_volume_gc_attempt(
                        &ws.tenant_id,
                        &ws.project_id,
                        &ws.workspace_id,
                        vol_id,
                        Some(&reason),
                    )
                    .await;
                return Ok(DeleteCoordinatedWorkspaceOutcome {
                    workspace_id: ws.workspace_id,
                    cube_volume_id: Some(vol_id.to_string()),
                    lifecycle_state: "deleting".into(),
                    gc_pending: true,
                    destroyed_sandbox_ids: destroyed_ids,
                    message: format!(
                        "workspace marked deleting and queued for background volume GC: {reason}"
                    ),
                });
            }

            // Phase 3: Best-effort immediate DELETE /volumes/{id}; retain PG tracking row
            // in 'deleting' with gc_pending=true whenever provider returns 409 VolumeInUse or error.
            match provider.delete_volume(vol_id).await {
                Ok(()) | Err(SandboxProviderError::VolumeNotFound(_)) => {
                    coord
                        .confirm_volume_deleted(
                            &ws.tenant_id,
                            &ws.project_id,
                            &ws.workspace_id,
                            vol_id,
                        )
                        .await?;
                    Ok(DeleteCoordinatedWorkspaceOutcome {
                        workspace_id: ws.workspace_id,
                        cube_volume_id: Some(vol_id.to_string()),
                        lifecycle_state: "deleted".into(),
                        gc_pending: false,
                        destroyed_sandbox_ids: destroyed_ids,
                        message: "workspace and external volume deleted".into(),
                    })
                }
                Err(err) => {
                    let msg = err.to_string();
                    let _ = coord
                        .record_volume_gc_attempt(
                            &ws.tenant_id,
                            &ws.project_id,
                            &ws.workspace_id,
                            vol_id,
                            Some(&msg),
                        )
                        .await;
                    Ok(DeleteCoordinatedWorkspaceOutcome {
                        workspace_id: ws.workspace_id,
                        cube_volume_id: Some(vol_id.to_string()),
                        lifecycle_state: "deleting".into(),
                        gc_pending: true,
                        destroyed_sandbox_ids: destroyed_ids,
                        message: format!(
                            "workspace deletion accepted; background GC will retry volume deletion: {msg}"
                        ),
                    })
                }
            }
        } else {
            let mut destroyed_ids = Vec::new();
            if let Some(sbx_id) = ws.active_sandbox_id.as_deref() {
                match provider.destroy_sandbox(sbx_id).await {
                    Ok(()) | Err(SandboxProviderError::NotFound(_)) => {
                        destroyed_ids.push(sbx_id.to_string());
                    }
                    Err(err) => return Err(err),
                }
                let _ = coord
                    .token_vault()
                    .delete_token(&ws.tenant_id, sbx_id)
                    .await;
            }
            coord
                .mark_workspace_deleted_no_volume(&ws.tenant_id, &ws.project_id, &ws.workspace_id)
                .await?;
            Ok(DeleteCoordinatedWorkspaceOutcome {
                workspace_id: ws.workspace_id,
                cube_volume_id: None,
                lifecycle_state: "deleted".into(),
                gc_pending: false,
                destroyed_sandbox_ids: destroyed_ids,
                message: "ephemeral workspace deleted".into(),
            })
        }
    }

    /// Execute audited platform-superadmin recovery for a `reconciling` workspace after verifying
    /// via live `GET /sandboxes` that zero matching sandboxes remain visible on the provider.
    pub async fn admin_recover_reconciling_workspace(
        &self,
        actor: &WorkspaceActorContext,
        workspace_id: &str,
        reason: &str,
        confirm_cube_master_checked: bool,
    ) -> SandboxProviderResult<RecoverReconcilingWorkspaceOutcome> {
        if !actor.is_platform_superadmin {
            return Err(SandboxProviderError::PermissionDenied(
                "platform superadmin role is required to recover a reconciling workspace".into(),
            ));
        }
        let clean_reason = reason.trim();
        if clean_reason.is_empty() || clean_reason.len() > MAX_RECOVER_REASON_LEN {
            return Err(SandboxProviderError::InvalidConfig(format!(
                "recovery reason must be non-empty and <= {MAX_RECOVER_REASON_LEN} characters"
            )));
        }
        if !confirm_cube_master_checked {
            return Err(SandboxProviderError::InvalidConfig(
                "confirm_cube_master_checked must be true after verifying CubeAPI/CubeMaster has no in-flight create".into(),
            ));
        }

        let coord = self.workspace_coordinator().ok_or_else(|| {
            SandboxProviderError::Unsupported(
                "workspace_coordinator".into(),
                "workspace coordination is not enabled".into(),
            )
        })?;
        let Some(ws) = coord
            .get_workspace(&actor.tenant_id, &actor.project_id, workspace_id)
            .await?
        else {
            return Err(SandboxProviderError::NotFound(format!(
                "workspace '{workspace_id}' not found"
            )));
        };
        if ws.lifecycle_state != "reconciling" {
            return Err(SandboxProviderError::Conflict(format!(
                "workspace '{}' is in lifecycle_state '{}', not 'reconciling'",
                ws.workspace_id, ws.lifecycle_state
            )));
        }

        // Live safety probe: refuse manual bypass if ANY matching sandbox (including `unknown`)
        // is still visible on CubeSandbox!
        let provider = self.active_provider();
        let remote = provider.list_remote_sandboxes().await?;
        let visible_matches: Vec<String> = remote
            .iter()
            .filter(|sbx| remote_sandbox_matches_workspace(sbx, &ws))
            .map(|sbx| sbx.sandbox_id.clone())
            .collect();
        if !visible_matches.is_empty() {
            return Err(SandboxProviderError::Conflict(format!(
                "cannot manually recover workspace '{}': matching sandbox(es) [{}] are still visible on provider; wait for Condition A termination",
                ws.workspace_id,
                visible_matches.join(", ")
            )));
        }

        let previous_intent_id = ws.pending_create_intent_id.clone();
        let recovered = coord
            .tx_admin_recover_reconciling(&ws.tenant_id, &ws.project_id, &ws.workspace_id)
            .await?;
        if !recovered {
            return Err(SandboxProviderError::Conflict(format!(
                "workspace '{}' was no longer in reconciling state during recovery",
                ws.workspace_id
            )));
        }

        if let Some(ref prev_sbx) = ws.active_sandbox_id {
            let _ = coord
                .token_vault()
                .delete_token(&ws.tenant_id, prev_sbx)
                .await;
        }
        self.clear_local_workspace_state(&ws);

        tracing::warn!(
            audit_action = "workspace_reconciling_recover",
            actor_user_id = %actor.user_id,
            tenant_id = %ws.tenant_id,
            project_id = %ws.project_id,
            workspace_id = %ws.workspace_id,
            previous_intent_id = %previous_intent_id.as_deref().unwrap_or("none"),
            reason = %clean_reason,
            "platform superadmin recovered reconciling workspace after verifying empty remote sandbox probe"
        );

        Ok(RecoverReconcilingWorkspaceOutcome {
            workspace_id: ws.workspace_id,
            previous_intent_id,
            lifecycle_state: "ready".into(),
            recovered: true,
        })
    }

    /// Trigger a VM snapshot on the workspace's active sandbox, persist it strictly with
    /// `covers_external_volume = false`, classify `remote_status` (`xfs` empty -> `local_only`),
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
        let Some(sbx_id) = ws.active_sandbox_id.as_deref() else {
            return Err(SandboxProviderError::Conflict(format!(
                "workspace '{}' has no active sandbox to snapshot",
                ws.workspace_id
            )));
        };
        if spec.mode == VmSnapshotMode::FsOnly
            && (ws.persistence_mode == "durable_volume" || ws.cube_volume_id.is_some())
        {
            return Err(SandboxProviderError::Conflict(
                "snapshot_filesystem_only_shared_volume_unsupported: mode='fs-only' is rejected when a writable external volume is mounted".into(),
            ));
        }

        let provider = self.active_provider();
        let info = provider.create_vm_snapshot(sbx_id, spec).await?;
        let backend = info
            .backend
            .clone()
            .or_else(|| ws.active_sandbox_backend.clone());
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
            if let Some(ref vol_id) = ws.cube_volume_id {
                attached_volume_ids.push(vol_id.clone());
            }
        }
        let record = WorkspaceVmSnapshotRecord {
            tenant_id: ws.tenant_id,
            project_id: ws.project_id,
            workspace_id: ws.workspace_id,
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
}

#[cfg(test)]
#[path = "session_workspace_ops_tests.rs"]
mod tests;
