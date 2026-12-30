//! 3-phase volume garbage collection queue (`workspace_volume_gc_queue`) and background
//! cluster reconciler queries (`reconciling` / stuck `provisioning` workspaces).

use agistack_core::ports::{CoreError, CoreResult};
use sqlx::Row;

use crate::sql_util::{normalize_project, normalize_tenant};
use crate::workspace_store::{
    map_workspace_row, pg_clock_ms, validate_ident, PgAgentWorkspaceRow, PgWorkspaceStore,
    WORKSPACE_SELECT_COLS,
};

/// Pending external Volume deletion row from `workspace_volume_gc_queue`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgVolumeGcRow {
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

fn map_gc_row(r: &sqlx::postgres::PgRow) -> PgVolumeGcRow {
    PgVolumeGcRow {
        tenant_id: r.get("tenant_id"),
        project_id: r.get("project_id"),
        workspace_id: r.get("workspace_id"),
        cube_volume_id: r.get("cube_volume_id"),
        reason: r.get("reason"),
        enqueued_at_ms: r.get("enqueued_at_ms"),
        last_attempt_ms: r.get("last_attempt_ms"),
        attempt_count: r.get("attempt_count"),
        last_error: r.get("last_error"),
    }
}

impl PgWorkspaceStore {
    /// Atomically transition `agent_workspaces.lifecycle_state` to `'deleting'` (blocking new
    /// leases and sandboxes) and enqueue `cube_volume_id` in `workspace_volume_gc_queue`.
    pub async fn mark_deleting_and_enqueue_volume_gc(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        cube_volume_id: &str,
        reason: &str,
    ) -> CoreResult<bool> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let workspace_id = validate_ident(workspace_id, "workspace_id")?;
        let cube_volume_id = validate_ident(cube_volume_id, "cube_volume_id")?;

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| CoreError::Storage(format!("pg mark deleting begin: {e}")))?;
        let now_ms = pg_clock_ms(&mut tx).await?;

        let updated = sqlx::query(
            "UPDATE agent_workspaces
             SET lifecycle_state = 'deleting',
                 updated_at_ms = $4
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3
               AND lifecycle_state <> 'deleted'",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id)
        .bind(now_ms)
        .execute(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg mark workspace deleting: {e}")))?;

        if updated.rows_affected() == 0 {
            tx.commit()
                .await
                .map_err(|e| CoreError::Storage(format!("pg mark deleting noop commit: {e}")))?;
            return Ok(false);
        }

        sqlx::query(
            "INSERT INTO workspace_volume_gc_queue (
                tenant_id, project_id, workspace_id, cube_volume_id, reason, enqueued_at_ms
             ) VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (tenant_id, project_id, workspace_id, cube_volume_id) DO NOTHING",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id)
        .bind(cube_volume_id)
        .bind(reason)
        .bind(now_ms)
        .execute(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg enqueue volume gc: {e}")))?;

        tx.commit()
            .await
            .map_err(|e| CoreError::Storage(format!("pg mark deleting commit: {e}")))?;
        Ok(true)
    }

    pub async fn list_pending_volume_gc(&self, limit: i64) -> CoreResult<Vec<PgVolumeGcRow>> {
        let capped = limit.clamp(1, 500);
        let rows = sqlx::query(
            "SELECT tenant_id, project_id, workspace_id, cube_volume_id, reason,
                    enqueued_at_ms, last_attempt_ms, attempt_count, last_error
             FROM workspace_volume_gc_queue
             ORDER BY enqueued_at_ms ASC
             LIMIT $1",
        )
        .bind(capped)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg list pending volume gc: {e}")))?;
        Ok(rows.iter().map(map_gc_row).collect())
    }

    pub async fn list_reconciling_workspaces(
        &self,
        limit: i64,
    ) -> CoreResult<Vec<PgAgentWorkspaceRow>> {
        let capped = limit.clamp(1, 500);
        let sql = format!(
            "SELECT {WORKSPACE_SELECT_COLS} FROM agent_workspaces
             WHERE lifecycle_state = 'reconciling'
                OR (pending_create_intent_id IS NOT NULL AND lifecycle_state NOT IN ('deleting', 'deleted'))
             ORDER BY updated_at_ms ASC
             LIMIT $1"
        );
        let rows = sqlx::query(&sql)
            .bind(capped)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| CoreError::Storage(format!("pg list reconciling workspaces: {e}")))?;
        Ok(rows.iter().map(map_workspace_row).collect())
    }

    pub async fn list_stale_provisioning_workspaces(
        &self,
        older_than_ms: i64,
        limit: i64,
    ) -> CoreResult<Vec<PgAgentWorkspaceRow>> {
        let capped = limit.clamp(1, 500);
        let min_age_ms = older_than_ms.max(0);
        let sql = format!(
            "SELECT {WORKSPACE_SELECT_COLS} FROM agent_workspaces
             WHERE lifecycle_state = 'provisioning'
               AND updated_at_ms <= (floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint - $1)
             ORDER BY updated_at_ms ASC
             LIMIT $2"
        );
        let rows = sqlx::query(&sql)
            .bind(min_age_ms)
            .bind(capped)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| CoreError::Storage(format!("pg list stale provisioning: {e}")))?;
        Ok(rows.iter().map(map_workspace_row).collect())
    }

    pub async fn record_volume_gc_attempt(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        cube_volume_id: &str,
        last_error: Option<&str>,
    ) -> CoreResult<bool> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let res = sqlx::query(
            "UPDATE workspace_volume_gc_queue
             SET attempt_count = attempt_count + 1,
                 last_attempt_ms = floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint,
                 last_error = $5
             WHERE tenant_id = $1 AND project_id = $2
               AND workspace_id = $3 AND cube_volume_id = $4",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id.trim())
        .bind(cube_volume_id.trim())
        .bind(last_error)
        .execute(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg record volume gc attempt: {e}")))?;
        Ok(res.rows_affected() > 0)
    }

    /// Strictly called ONLY after CubeSandbox confirms `DELETE /volumes/{id}` (`200`/`204`/`404`):
    /// removes the GC queue row and marks `agent_workspaces.lifecycle_state = 'deleted'`.
    pub async fn confirm_volume_deleted(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        cube_volume_id: &str,
    ) -> CoreResult<bool> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| CoreError::Storage(format!("pg confirm volume deleted begin: {e}")))?;
        let now_ms = pg_clock_ms(&mut tx).await?;

        let deleted = sqlx::query(
            "DELETE FROM workspace_volume_gc_queue
             WHERE tenant_id = $1 AND project_id = $2
               AND workspace_id = $3 AND cube_volume_id = $4",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id.trim())
        .bind(cube_volume_id.trim())
        .execute(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg delete volume gc row: {e}")))?;

        sqlx::query(
            "UPDATE agent_workspaces
             SET lifecycle_state = 'deleted',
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
        .map_err(|e| CoreError::Storage(format!("pg mark workspace deleted: {e}")))?;

        tx.commit()
            .await
            .map_err(|e| CoreError::Storage(format!("pg confirm volume deleted commit: {e}")))?;
        Ok(deleted.rows_affected() > 0)
    }
}
