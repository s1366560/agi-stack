//! Actor-scoped coordinated workspace lifecycle operations on [`SessionSandboxManager`]:
//! - 3-phase safe workspace & volume deletion (RFC 0002 §5.1) with fail-closed `HoldReconciling`
//! - Audited platform-superadmin `reconciling` recovery with live remote safety probe & intent fencing

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::provider::{SandboxInstance, SandboxProviderError, SandboxProviderResult};
use crate::session_manager::SessionSandboxManager;
use crate::workspace_reconcile::{
    reconcile_workspace_attachments, PendingCreateIntent, WorkspaceReconcileOutcome,
    WorkspaceReconcileRequest, META_CREATE_INTENT_ID, META_PROJECT_ID, META_TENANT_ID,
    META_VOLUME_ID, META_WORKSPACE_ID,
};
use crate::workspace_store_port::{
    WorkspaceActorContext, WorkspaceCoordinationPort, WorkspaceLeaseAcquireResult, WorkspaceRecord,
};

const MAX_RECOVER_REASON_LEN: usize = 512;
const OP_LEASE_TTL_MS: i64 = 15_000;
const MAX_LEASE_OWNER_LEN: usize = 256;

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

pub(crate) struct OpLeaseGuard {
    lease_owner: String,
    lease_epoch: i64,
    owns_lease: bool,
    _session_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

fn format_op_lease_owner(replica_id: &str, op_suffix: &str) -> String {
    let suffix_nonce = format!("{op_suffix}:{}", uuid::Uuid::new_v4().simple());
    if suffix_nonce.len() >= MAX_LEASE_OWNER_LEN {
        return truncate_utf8_bytes(&suffix_nonce, MAX_LEASE_OWNER_LEN).to_string();
    }
    let max_replica_bytes = MAX_LEASE_OWNER_LEN.saturating_sub(suffix_nonce.len() + 1);
    let prefix = truncate_utf8_bytes(replica_id, max_replica_bytes);
    if prefix.is_empty() {
        suffix_nonce
    } else {
        format!("{prefix}:{suffix_nonce}")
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

    pub(crate) async fn acquire_op_lease(
        &self,
        coord: &Arc<dyn WorkspaceCoordinationPort>,
        ws: &WorkspaceRecord,
        op_suffix: &str,
    ) -> SandboxProviderResult<OpLeaseGuard> {
        let local_session_key = self.coordinated_leases.read().ok().and_then(|g| {
            g.iter()
                .find(|(key, active)| {
                    key.0 == ws.tenant_id
                        && active.project_id == ws.project_id
                        && active.workspace_id == ws.workspace_id
                })
                .map(|(k, _)| k.clone())
        });
        if let Some(session_key) = local_session_key {
            let lock = self.session_lock(&session_key).await;
            let session_guard = lock.lock_owned().await;
            let fresh_active = self.coordinated_leases.read().ok().and_then(|g| {
                g.get(&session_key)
                    .filter(|active| {
                        active.project_id == ws.project_id && active.workspace_id == ws.workspace_id
                    })
                    .cloned()
            });
            if let Some(active) = fresh_active {
                let renew_ttl_ms = coord.lease_ttl_ms().max(OP_LEASE_TTL_MS);
                if coord
                    .renew_lease(
                        &ws.tenant_id,
                        &ws.project_id,
                        &ws.workspace_id,
                        &active.lease_owner,
                        active.lease_epoch,
                        renew_ttl_ms,
                    )
                    .await?
                    .is_some()
                {
                    return Ok(OpLeaseGuard {
                        lease_owner: active.lease_owner,
                        lease_epoch: active.lease_epoch,
                        owns_lease: false,
                        _session_guard: Some(session_guard),
                    });
                }
            }
            drop(session_guard);
        }

        let op_owner = format_op_lease_owner(coord.replica_id(), op_suffix);
        match coord
            .acquire_lease(
                &ws.tenant_id,
                &ws.project_id,
                &ws.workspace_id,
                &op_owner,
                OP_LEASE_TTL_MS,
            )
            .await?
        {
            WorkspaceLeaseAcquireResult::Acquired(grant) => Ok(OpLeaseGuard {
                lease_owner: grant.lease_owner,
                lease_epoch: grant.lease_epoch,
                owns_lease: true,
                _session_guard: None,
            }),
            WorkspaceLeaseAcquireResult::Held {
                owner,
                lease_expires_at_ms,
            } => Err(SandboxProviderError::Conflict(format!(
                "WORKSPACE_LEASE_HELD: workspace '{}' is currently leased by '{}' until {lease_expires_at_ms}",
                ws.workspace_id, owner
            ))),
        }
    }

    pub(crate) async fn release_op_lease(
        coord: &Arc<dyn WorkspaceCoordinationPort>,
        ws: &WorkspaceRecord,
        guard: OpLeaseGuard,
        force_release: bool,
    ) {
        if guard.owns_lease || force_release {
            let _ = coord
                .release_lease(
                    &ws.tenant_id,
                    &ws.project_id,
                    &ws.workspace_id,
                    &guard.lease_owner,
                    guard.lease_epoch,
                )
                .await;
        }
        drop(guard._session_guard);
    }

    /// Execute RFC 0002 §5.1 3-phase safe workspace deletion strictly honoring actor ACLs,
    /// fail-closed `HoldReconciling` semantics, and never dropping PG tracking rows prior
    /// to provider-confirmed volume deletion.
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
        if let Some(vol_id) = ws.cube_volume_id.as_deref() {
            // Phase 1: Atomically lock lifecycle='deleting' and enqueue volume GC FIRST
            // so all new leases and TX-Commit attachments are immediately blocked.
            let marked = coord
                .mark_deleting_and_enqueue_volume_gc(
                    &ws.tenant_id,
                    &ws.project_id,
                    &ws.workspace_id,
                    vol_id,
                    "user_delete",
                )
                .await?;
            if !marked {
                let latest = coord
                    .get_workspace(&ws.tenant_id, &ws.project_id, &ws.workspace_id)
                    .await?;
                return match latest {
                    None => Err(SandboxProviderError::NotFound(format!(
                        "workspace '{}' not found",
                        ws.workspace_id
                    ))),
                    Some(row) if row.lifecycle_state == "deleted" => {
                        Ok(DeleteCoordinatedWorkspaceOutcome {
                            workspace_id: row.workspace_id,
                            cube_volume_id: row.cube_volume_id,
                            lifecycle_state: "deleted".into(),
                            gc_pending: false,
                            destroyed_sandbox_ids: Vec::new(),
                            message: "workspace already deleted".into(),
                        })
                    }
                    Some(row) => Err(SandboxProviderError::Conflict(format!(
                        "workspace '{}' in state '{}' could not enter deleting state",
                        row.workspace_id, row.lifecycle_state
                    ))),
                };
            }

            // Re-read post-lock workspace state only AFTER Phase 1 committed!
            let fresh_ws = coord
                .get_workspace(&ws.tenant_id, &ws.project_id, &ws.workspace_id)
                .await?
                .ok_or_else(|| {
                    SandboxProviderError::NotFound(format!(
                        "workspace '{}' not found after locking for deletion",
                        ws.workspace_id
                    ))
                })?;
            self.clear_local_workspace_state(&fresh_ws);

            // Phase 2: Reconcile and terminate every active, paused, creating (`unknown`),
            // or read-only sandbox mounting this volume or tagged with this workspace.
            let pending_intent =
                fresh_ws
                    .pending_create_intent_id
                    .as_ref()
                    .map(|intent_id| PendingCreateIntent {
                        intent_id: intent_id.clone(),
                        lease_epoch: fresh_ws.pending_create_lease_epoch.unwrap_or(0),
                        started_at_ms: fresh_ws.pending_create_started_at_ms.unwrap_or(0).max(0)
                            as u64,
                    });
            let reconcile_req = WorkspaceReconcileRequest {
                tenant_id: fresh_ws.tenant_id.clone(),
                project_id: fresh_ws.project_id.clone(),
                workspace_id: fresh_ws.workspace_id.clone(),
                volume_id: vol_id.to_string(),
                known_active_sandbox_id: fresh_ws.active_sandbox_id.clone(),
                current_lease_epoch: fresh_ws.pending_create_lease_epoch.unwrap_or(0),
                pending_intent,
                provider_enforced_fencing: coord.provider_enforced_fencing(),
                include_readonly_mounts: true,
            };

            let mut destroyed_ids = Vec::new();
            // Fail-Closed (RFC 0002 v1.2): NEVER bypass HoldReconciling even when
            // `remaining_sandbox_ids` is empty (delayed-create-after-empty-list!).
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
                        reason,
                        ..
                    }) => {
                        destroyed_ids = destroyed_sandbox_ids;
                        Some(reason)
                    }
                    Err(err) => Some(err.to_string()),
                };

            for dead_id in &destroyed_ids {
                let _ = coord
                    .token_vault()
                    .delete_token(&fresh_ws.tenant_id, dead_id)
                    .await;
            }
            if reconcile_blocked_reason.is_none() {
                if let Some(ref active_sbx) = fresh_ws.active_sandbox_id {
                    let _ = coord
                        .token_vault()
                        .delete_token(&fresh_ws.tenant_id, active_sbx)
                        .await;
                }
            }

            if let Some(reason) = reconcile_blocked_reason {
                tracing::warn!(
                    tenant_id = %fresh_ws.tenant_id,
                    project_id = %fresh_ws.project_id,
                    workspace_id = %fresh_ws.workspace_id,
                    volume_id = %vol_id,
                    detail = %reason,
                    "workspace delete held in deleting/gc_pending pending sandbox reconciliation"
                );
                let _ = coord
                    .record_volume_gc_attempt(
                        &fresh_ws.tenant_id,
                        &fresh_ws.project_id,
                        &fresh_ws.workspace_id,
                        vol_id,
                        Some(&reason),
                    )
                    .await;
                let client_msg = if actor.is_platform_superadmin {
                    format!(
                        "workspace marked deleting and queued for background volume GC: {reason}"
                    )
                } else {
                    "workspace marked deleting and queued for background volume GC".to_string()
                };
                return Ok(DeleteCoordinatedWorkspaceOutcome {
                    workspace_id: fresh_ws.workspace_id,
                    cube_volume_id: Some(vol_id.to_string()),
                    lifecycle_state: "deleting".into(),
                    gc_pending: true,
                    destroyed_sandbox_ids: destroyed_ids,
                    message: client_msg,
                });
            }

            // Phase 3: Best-effort immediate DELETE /volumes/{id}; retain PG tracking row
            // in 'deleting' with gc_pending=true whenever provider returns 409 VolumeInUse or error.
            match provider.delete_volume(vol_id).await {
                Ok(()) | Err(SandboxProviderError::VolumeNotFound(_)) => {
                    coord
                        .confirm_volume_deleted(
                            &fresh_ws.tenant_id,
                            &fresh_ws.project_id,
                            &fresh_ws.workspace_id,
                            vol_id,
                        )
                        .await?;
                    Ok(DeleteCoordinatedWorkspaceOutcome {
                        workspace_id: fresh_ws.workspace_id,
                        cube_volume_id: Some(vol_id.to_string()),
                        lifecycle_state: "deleted".into(),
                        gc_pending: false,
                        destroyed_sandbox_ids: destroyed_ids,
                        message: "workspace and external volume deleted".into(),
                    })
                }
                Err(err) => {
                    let msg = err.to_string();
                    tracing::warn!(
                        tenant_id = %fresh_ws.tenant_id,
                        project_id = %fresh_ws.project_id,
                        workspace_id = %fresh_ws.workspace_id,
                        volume_id = %vol_id,
                        error = %msg,
                        "immediate volume deletion deferred to background GC"
                    );
                    let _ = coord
                        .record_volume_gc_attempt(
                            &fresh_ws.tenant_id,
                            &fresh_ws.project_id,
                            &fresh_ws.workspace_id,
                            vol_id,
                            Some(&msg),
                        )
                        .await;
                    let client_msg = if actor.is_platform_superadmin {
                        format!(
                            "workspace deletion accepted; background GC will retry volume deletion: {msg}"
                        )
                    } else {
                        "workspace deletion accepted; background GC will retry volume deletion"
                            .to_string()
                    };
                    Ok(DeleteCoordinatedWorkspaceOutcome {
                        workspace_id: fresh_ws.workspace_id,
                        cube_volume_id: Some(vol_id.to_string()),
                        lifecycle_state: "deleting".into(),
                        gc_pending: true,
                        destroyed_sandbox_ids: destroyed_ids,
                        message: client_msg,
                    })
                }
            }
        } else {
            // Ephemeral workspace (no external volume): fence with single-writer lease to
            // prevent concurrent sandbox attach during teardown.
            let lease = self.acquire_op_lease(&coord, &ws, "op-del").await?;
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
                if fresh_ws.lifecycle_state == "deleted" {
                    return Ok(DeleteCoordinatedWorkspaceOutcome {
                        workspace_id: fresh_ws.workspace_id,
                        cube_volume_id: None,
                        lifecycle_state: "deleted".into(),
                        gc_pending: false,
                        destroyed_sandbox_ids: Vec::new(),
                        message: "workspace already deleted".into(),
                    });
                }
                if fresh_ws.cube_volume_id.is_some() {
                    return Err(SandboxProviderError::Conflict(
                        "workspace gained a durable external volume concurrently; retry deletion"
                            .into(),
                    ));
                }
                if fresh_ws.pending_create_intent_id.is_some()
                    || fresh_ws.lifecycle_state == "reconciling"
                {
                    return Err(SandboxProviderError::Conflict(format!(
                        "WORKSPACE_RECONCILING: workspace '{}' has an unresolved sandbox creation intent",
                        fresh_ws.workspace_id
                    )));
                }
                let mut destroyed_ids = Vec::new();
                if let Some(sbx_id) = fresh_ws.active_sandbox_id.as_deref() {
                    match provider.destroy_sandbox(sbx_id).await {
                        Ok(()) | Err(SandboxProviderError::NotFound(_)) => {
                            destroyed_ids.push(sbx_id.to_string());
                        }
                        Err(err) => return Err(err),
                    }
                    let _ = coord
                        .token_vault()
                        .delete_token(&fresh_ws.tenant_id, sbx_id)
                        .await;
                }
                coord
                    .mark_workspace_deleted_no_volume(
                        &fresh_ws.tenant_id,
                        &fresh_ws.project_id,
                        &fresh_ws.workspace_id,
                        &lease.lease_owner,
                        lease.lease_epoch,
                    )
                    .await?;
                self.clear_local_workspace_state(&fresh_ws);
                Ok(DeleteCoordinatedWorkspaceOutcome {
                    workspace_id: fresh_ws.workspace_id,
                    cube_volume_id: None,
                    lifecycle_state: "deleted".into(),
                    gc_pending: false,
                    destroyed_sandbox_ids: destroyed_ids,
                    message: "ephemeral workspace deleted".into(),
                })
            }
            .await;
            Self::release_op_lease(&coord, &ws, lease, result.is_ok()).await;
            result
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
        if clean_reason.is_empty()
            || clean_reason.len() > MAX_RECOVER_REASON_LEN
            || clean_reason.chars().any(char::is_control)
        {
            return Err(SandboxProviderError::InvalidConfig(format!(
                "recovery reason must be non-empty, <= {MAX_RECOVER_REASON_LEN} characters, and contain no control characters"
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
            .tx_admin_recover_reconciling(
                &ws.tenant_id,
                &ws.project_id,
                &ws.workspace_id,
                previous_intent_id.as_deref(),
            )
            .await?;
        if !recovered {
            return Err(SandboxProviderError::Conflict(format!(
                "workspace '{}' changed state, intent, or acquired a live lease during recovery",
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
}

#[cfg(test)]
#[path = "session_workspace_ops_tests.rs"]
mod tests;
