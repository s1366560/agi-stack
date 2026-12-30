//! Fenced `TX-Intent` / `TX-Commit`, fail-closed reconciliation transitions (RFC 0002 v1.2),
//! stale active sandbox cleanup, and RFC 0002 §3.4 persistence status updates on `PgWorkspaceStore`.

use agistack_core::ports::{CoreError, CoreResult};

use crate::sql_util::{normalize_project, normalize_tenant};
use crate::workspace_store::leases::{
    lock_workspace_and_lease, verify_live_lease_fence, PgCommitSandboxAttach,
    PgPersistenceStatusUpdate,
};
use crate::workspace_store::{pg_clock_ms, validate_ident, PgWorkspaceStore};

impl PgWorkspaceStore {
    /// `TX-Intent`: atomically persist `pending_create_intent_id` under `FOR UPDATE` before
    /// calling `POST /sandboxes`. Rejects `reconciling`, `deleting`/`deleted`, or any pre-existing intent.
    pub async fn tx_record_create_intent(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        lease_owner: &str,
        lease_epoch: i64,
        intent_id: &str,
    ) -> CoreResult<i64> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let workspace_id = validate_ident(workspace_id, "workspace_id")?;
        let intent_id = validate_ident(intent_id, "intent_id")?;

        let mut tx =
            self.lease_pool.begin().await.map_err(|e| {
                CoreError::Storage(format!("pg tx_record_create_intent begin: {e}"))
            })?;
        let Some(locked) =
            lock_workspace_and_lease(&mut tx, &tenant_id, &project_id, workspace_id).await?
        else {
            return Err(CoreError::Storage(format!(
                "WORKSPACE_NOT_FOUND: workspace '{workspace_id}' does not exist"
            )));
        };
        let now_ms = pg_clock_ms(&mut tx).await?;
        verify_live_lease_fence(&locked, lease_owner, lease_epoch, now_ms)?;

        if locked.lifecycle_state == "reconciling" {
            return Err(CoreError::Storage(format!(
                "WORKSPACE_RECONCILING: workspace '{workspace_id}' is reconciling; new RW create rejected"
            )));
        }
        if matches!(locked.lifecycle_state.as_str(), "deleting" | "deleted") {
            return Err(CoreError::Storage(format!(
                "WORKSPACE_DELETING: workspace '{workspace_id}' is in state '{}'",
                locked.lifecycle_state
            )));
        }
        if let Some(existing_intent) = locked.pending_create_intent_id {
            return Err(CoreError::Storage(format!(
                "WORKSPACE_RECONCILING: workspace '{workspace_id}' already has pending_create_intent_id '{existing_intent}'"
            )));
        }

        sqlx::query(
            "UPDATE agent_workspaces
             SET pending_create_intent_id = $4,
                 pending_create_lease_epoch = $5,
                 pending_create_started_at_ms = $6,
                 updated_at_ms = $6
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id)
        .bind(intent_id)
        .bind(lease_epoch)
        .bind(now_ms)
        .execute(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg tx_record_create_intent update: {e}")))?;

        tx.commit()
            .await
            .map_err(|e| CoreError::Storage(format!("pg tx_record_create_intent commit: {e}")))?;
        Ok(now_ms)
    }

    /// `TX-Commit`: verify live `(lease_owner, lease_epoch)` AND matching `pending_create_intent_id`,
    /// then atomically attach `active_sandbox_id` and clear pending intent columns.
    pub async fn tx_commit_sandbox_attach(&self, req: PgCommitSandboxAttach) -> CoreResult<()> {
        let tenant_id = normalize_tenant(&req.tenant_id);
        let project_id = normalize_project(&req.project_id);
        let workspace_id = validate_ident(&req.workspace_id, "workspace_id")?;
        let sandbox_id = validate_ident(&req.sandbox_id, "sandbox_id")?;
        let intent_id = validate_ident(&req.intent_id, "intent_id")?;

        let mut tx =
            self.lease_pool.begin().await.map_err(|e| {
                CoreError::Storage(format!("pg tx_commit_sandbox_attach begin: {e}"))
            })?;
        let Some(locked) =
            lock_workspace_and_lease(&mut tx, &tenant_id, &project_id, workspace_id).await?
        else {
            return Err(CoreError::Storage(format!(
                "WORKSPACE_NOT_FOUND: workspace '{workspace_id}' does not exist"
            )));
        };
        let now_ms = pg_clock_ms(&mut tx).await?;
        verify_live_lease_fence(&locked, &req.lease_owner, req.lease_epoch, now_ms)?;

        if locked.pending_create_intent_id.as_deref() != Some(intent_id) {
            return Err(CoreError::Storage(format!(
                "WORKSPACE_INTENT_MISMATCH: expected pending_create_intent_id '{intent_id}', found {:?}",
                locked.pending_create_intent_id
            )));
        }

        sqlx::query(
            "UPDATE agent_workspaces
             SET active_sandbox_id = $4,
                 active_sandbox_state = $5,
                 active_sandbox_backend = $6,
                 lifecycle_state = 'attached',
                 pending_create_intent_id = NULL,
                 pending_create_lease_epoch = NULL,
                 pending_create_started_at_ms = NULL,
                 updated_at_ms = $7
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id)
        .bind(sandbox_id)
        .bind(&req.sandbox_state)
        .bind(&req.sandbox_backend)
        .bind(now_ms)
        .execute(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg tx_commit_sandbox_attach update: {e}")))?;

        tx.commit()
            .await
            .map_err(|e| CoreError::Storage(format!("pg tx_commit_sandbox_attach commit: {e}")))?;
        Ok(())
    }

    /// Clear `pending_create_intent_id` strictly after a definite non-creating rejection
    /// (`400`/`403`/`404`/`409`/`422`), fenced by `(lease_owner, lease_epoch, intent_id)`.
    pub async fn tx_clear_create_intent_on_definite_rejection(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        lease_owner: &str,
        lease_epoch: i64,
        intent_id: &str,
    ) -> CoreResult<bool> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let mut tx = self
            .lease_pool
            .begin()
            .await
            .map_err(|e| CoreError::Storage(format!("pg clear intent begin: {e}")))?;
        let Some(locked) =
            lock_workspace_and_lease(&mut tx, &tenant_id, &project_id, workspace_id.trim()).await?
        else {
            return Ok(false);
        };
        let now_ms = pg_clock_ms(&mut tx).await?;
        verify_live_lease_fence(&locked, lease_owner, lease_epoch, now_ms)?;
        if locked.pending_create_intent_id.as_deref() != Some(intent_id) {
            tx.commit()
                .await
                .map_err(|e| CoreError::Storage(format!("pg clear intent noop commit: {e}")))?;
            return Ok(false);
        }
        sqlx::query(
            "UPDATE agent_workspaces
             SET pending_create_intent_id = NULL,
                 pending_create_lease_epoch = NULL,
                 pending_create_started_at_ms = NULL,
                 updated_at_ms = $4
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id.trim())
        .bind(now_ms)
        .execute(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg clear intent update: {e}")))?;
        tx.commit()
            .await
            .map_err(|e| CoreError::Storage(format!("pg clear intent commit: {e}")))?;
        Ok(true)
    }

    /// Fail-closed transition to `reconciling` keeping `pending_create_intent_id` intact
    /// (used whenever `GET /sandboxes` returns empty on ambiguous create without Provider fencing,
    /// or `GET`/`DELETE` hits `5xx`/timeout).
    pub async fn tx_mark_reconciling(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        expected_intent_id: Option<&str>,
    ) -> CoreResult<bool> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let mut tx = self
            .lease_pool
            .begin()
            .await
            .map_err(|e| CoreError::Storage(format!("pg mark reconciling begin: {e}")))?;
        let Some(locked) =
            lock_workspace_and_lease(&mut tx, &tenant_id, &project_id, workspace_id.trim()).await?
        else {
            return Ok(false);
        };
        if matches!(locked.lifecycle_state.as_str(), "deleting" | "deleted") {
            return Ok(false);
        }
        if let Some(exp) = expected_intent_id {
            if locked.pending_create_intent_id.as_deref() != Some(exp) {
                return Ok(false);
            }
        }
        let now_ms = pg_clock_ms(&mut tx).await?;
        sqlx::query(
            "UPDATE agent_workspaces
             SET lifecycle_state = 'reconciling',
                 persistence_status = 'interrupted',
                 updated_at_ms = $4
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id.trim())
        .bind(now_ms)
        .execute(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg mark reconciling update: {e}")))?;
        tx.commit()
            .await
            .map_err(|e| CoreError::Storage(format!("pg mark reconciling commit: {e}")))?;
        Ok(true)
    }

    /// Complete reconciliation strictly after Condition A (Provider confirmed `DELETE` of matching
    /// sandbox) or Condition B (Provider-side epoch fencing). Preserves `persistence_status = 'interrupted'`
    /// whenever `dirty_exec_in_flight` or `preserve_interrupted` is true.
    pub async fn tx_complete_reconcile_condition_a(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        preserve_interrupted: bool,
    ) -> CoreResult<bool> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let mut tx = self
            .lease_pool
            .begin()
            .await
            .map_err(|e| CoreError::Storage(format!("pg complete reconcile begin: {e}")))?;
        let Some(locked) =
            lock_workspace_and_lease(&mut tx, &tenant_id, &project_id, workspace_id.trim()).await?
        else {
            return Ok(false);
        };
        if matches!(locked.lifecycle_state.as_str(), "deleting" | "deleted") {
            return Ok(false);
        }
        let now_ms = pg_clock_ms(&mut tx).await?;
        let keep_interrupted = preserve_interrupted || locked.dirty_exec_in_flight;

        if keep_interrupted {
            sqlx::query(
                "UPDATE agent_workspaces
                 SET lifecycle_state = 'ready',
                     persistence_status = 'interrupted',
                     active_sandbox_id = NULL,
                     active_sandbox_state = NULL,
                     active_sandbox_backend = NULL,
                     active_pause_snapshot_id = NULL,
                     active_pause_remote_status = NULL,
                     pending_create_intent_id = NULL,
                     pending_create_lease_epoch = NULL,
                     pending_create_started_at_ms = NULL,
                     updated_at_ms = $4
                 WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3",
            )
            .bind(&tenant_id)
            .bind(&project_id)
            .bind(workspace_id.trim())
            .bind(now_ms)
            .execute(&mut *tx)
            .await
            .map_err(|e| CoreError::Storage(format!("pg complete reconcile update: {e}")))?;
        } else {
            sqlx::query(
                "UPDATE agent_workspaces
                 SET lifecycle_state = 'ready',
                     active_sandbox_id = NULL,
                     active_sandbox_state = NULL,
                     active_sandbox_backend = NULL,
                     active_pause_snapshot_id = NULL,
                     active_pause_remote_status = NULL,
                     pending_create_intent_id = NULL,
                     pending_create_lease_epoch = NULL,
                     pending_create_started_at_ms = NULL,
                     updated_at_ms = $4
                 WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3",
            )
            .bind(&tenant_id)
            .bind(&project_id)
            .bind(workspace_id.trim())
            .bind(now_ms)
            .execute(&mut *tx)
            .await
            .map_err(|e| CoreError::Storage(format!("pg complete reconcile update: {e}")))?;
        }

        sqlx::query(
            "UPDATE workspace_leases
             SET dirty_exec_in_flight = FALSE
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id.trim())
        .execute(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg complete reconcile lease reset: {e}")))?;

        tx.commit()
            .await
            .map_err(|e| CoreError::Storage(format!("pg complete reconcile commit: {e}")))?;
        Ok(true)
    }

    /// Audited operator recovery clearing `reconciling` and `pending_create_intent_id` after
    /// verifying CubeAPI/CubeMaster has no in-flight create.
    pub async fn tx_admin_recover_reconciling(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
    ) -> CoreResult<bool> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let mut tx = self
            .lease_pool
            .begin()
            .await
            .map_err(|e| CoreError::Storage(format!("pg admin recover begin: {e}")))?;
        let Some(locked) =
            lock_workspace_and_lease(&mut tx, &tenant_id, &project_id, workspace_id.trim()).await?
        else {
            return Ok(false);
        };
        if locked.lifecycle_state != "reconciling" && locked.pending_create_intent_id.is_none() {
            tx.commit()
                .await
                .map_err(|e| CoreError::Storage(format!("pg admin recover noop commit: {e}")))?;
            return Ok(false);
        }
        let now_ms = pg_clock_ms(&mut tx).await?;
        sqlx::query(
            "UPDATE agent_workspaces
             SET lifecycle_state = 'ready',
                 active_sandbox_id = NULL,
                 active_sandbox_state = NULL,
                 active_sandbox_backend = NULL,
                 pending_create_intent_id = NULL,
                 pending_create_lease_epoch = NULL,
                 pending_create_started_at_ms = NULL,
                 updated_at_ms = $4
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id.trim())
        .bind(now_ms)
        .execute(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg admin recover update: {e}")))?;

        sqlx::query(
            "UPDATE workspace_leases
             SET dirty_exec_in_flight = FALSE
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id.trim())
        .execute(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg admin recover lease reset: {e}")))?;

        tx.commit()
            .await
            .map_err(|e| CoreError::Storage(format!("pg admin recover commit: {e}")))?;
        Ok(true)
    }

    /// Clear a stale `active_sandbox_id` (e.g. after remote `NotFound`/`Stopped`) under a live lease fence.
    pub async fn tx_clear_stale_active_sandbox(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        lease_owner: &str,
        lease_epoch: i64,
        expected_sandbox_id: &str,
    ) -> CoreResult<bool> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let mut tx = self
            .lease_pool
            .begin()
            .await
            .map_err(|e| CoreError::Storage(format!("pg clear stale sandbox begin: {e}")))?;
        let Some(locked) =
            lock_workspace_and_lease(&mut tx, &tenant_id, &project_id, workspace_id.trim()).await?
        else {
            return Ok(false);
        };
        let now_ms = pg_clock_ms(&mut tx).await?;
        verify_live_lease_fence(&locked, lease_owner, lease_epoch, now_ms)?;
        if locked.active_sandbox_id.as_deref() != Some(expected_sandbox_id) {
            tx.commit().await.map_err(|e| {
                CoreError::Storage(format!("pg clear stale sandbox noop commit: {e}"))
            })?;
            return Ok(false);
        }
        sqlx::query(
            "UPDATE agent_workspaces
             SET active_sandbox_id = NULL,
                 active_sandbox_state = NULL,
                 active_sandbox_backend = NULL,
                 active_pause_snapshot_id = NULL,
                 active_pause_remote_status = NULL,
                 lifecycle_state = CASE WHEN lifecycle_state = 'attached' THEN 'ready' ELSE lifecycle_state END,
                 updated_at_ms = $4
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id.trim())
        .bind(now_ms)
        .execute(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg clear stale sandbox update: {e}")))?;
        tx.commit()
            .await
            .map_err(|e| CoreError::Storage(format!("pg clear stale sandbox commit: {e}")))?;
        Ok(true)
    }

    /// Update workspace `persistence_status` strictly fenced by `(lease_owner, lease_epoch)` and
    /// enforcing RFC 0002 §3.4 fail-closed durability reporting invariants.
    pub async fn update_workspace_persistence_status(
        &self,
        req: PgPersistenceStatusUpdate,
    ) -> CoreResult<()> {
        let tenant_id = normalize_tenant(&req.tenant_id);
        let project_id = normalize_project(&req.project_id);
        let workspace_id = validate_ident(&req.workspace_id, "workspace_id")?;

        let mut tx =
            self.lease_pool.begin().await.map_err(|e| {
                CoreError::Storage(format!("pg update persistence status begin: {e}"))
            })?;
        let Some(locked) =
            lock_workspace_and_lease(&mut tx, &tenant_id, &project_id, workspace_id).await?
        else {
            return Err(CoreError::Storage(format!(
                "WORKSPACE_NOT_FOUND: workspace '{workspace_id}' does not exist"
            )));
        };
        let now_ms = pg_clock_ms(&mut tx).await?;
        verify_live_lease_fence(&locked, &req.lease_owner, req.lease_epoch, now_ms)?;

        let effective_pause_remote = req
            .active_pause_remote_status
            .as_deref()
            .or(locked.active_pause_remote_status.as_deref());
        if req.persistence_status == "durable_confirmed" {
            if locked.persistence_mode == "ephemeral_local_dev" {
                return Err(CoreError::Plan(
                    "DURABILITY_VIOLATION: ephemeral_local_dev workspace cannot report durable_confirmed"
                        .into(),
                ));
            }
            if locked.writeback_mode == "async_buffered" && !req.flushed_on_unmount {
                return Err(CoreError::Plan(
                    "DURABILITY_VIOLATION: async_buffered workspace cannot report durable_confirmed before confirmed flush"
                        .into(),
                ));
            }
            if let Some(remote_status) = effective_pause_remote {
                if remote_status != "ready" {
                    return Err(CoreError::Plan(format!(
                        "DURABILITY_VIOLATION: cannot report durable_confirmed while active_pause_remote_status is '{remote_status}'"
                    )));
                }
            }
        }

        sqlx::query(
            "UPDATE agent_workspaces
             SET persistence_status = $4,
                 active_pause_snapshot_id = COALESCE($5, active_pause_snapshot_id),
                 active_pause_remote_status = COALESCE($6, active_pause_remote_status),
                 updated_at_ms = $7
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id)
        .bind(&req.persistence_status)
        .bind(&req.active_pause_snapshot_id)
        .bind(&req.active_pause_remote_status)
        .bind(now_ms)
        .execute(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg update persistence status: {e}")))?;

        tx.commit()
            .await
            .map_err(|e| CoreError::Storage(format!("pg update persistence status commit: {e}")))?;
        Ok(())
    }
}
