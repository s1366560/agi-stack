//! 3-phase volume garbage collection queue (`workspace_volume_gc_queue`) and background
//! cluster reconciler queries (`reconciling` / stuck `provisioning` workspaces).

use agistack_core::ports::{CoreError, CoreResult};
use sqlx::Row;

use crate::sql_util::{normalize_project, normalize_tenant};
use crate::workspace_store::leases::{lock_workspace_and_lease, verify_live_lease_fence};
use crate::workspace_store::{
    map_workspace_row, pg_clock_ms, validate_ident, PgAgentWorkspaceRow, PgWorkspaceStore,
    WORKSPACE_SELECT_COLS, WORKSPACE_SELECT_COLS_W,
};

/// Initial retry backoff applied after a failed volume deletion attempt (5 seconds).
pub const VOLUME_GC_BACKOFF_BASE_MS: i64 = 5_000;

/// Maximum per-volume GC retry backoff cap (5 minutes).
pub const VOLUME_GC_BACKOFF_MAX_MS: i64 = 300_000;

/// Compute the capped exponential backoff delay (ms) for a failed volume GC `attempt_count`.
///
/// Mirrors the SQL due-time expression used by [`PgWorkspaceStore::list_pending_volume_gc`]:
/// `5s -> 10s -> 20s -> 40s -> 80s -> 160s -> 300s (capped)`.
pub fn volume_gc_backoff_ms(attempt_count: i32) -> i64 {
    let shift = u32::try_from((attempt_count.max(1) - 1).min(6)).unwrap_or(0);
    VOLUME_GC_BACKOFF_BASE_MS
        .saturating_mul(1_i64 << shift)
        .min(VOLUME_GC_BACKOFF_MAX_MS)
}

/// Compute the virtual next-due epoch timestamp (ms) used to prioritize volume GC rows.
///
/// Never-attempted rows (`last_attempt_ms == None`) return `0` so fresh deletions always sort
/// strictly ahead of previously failed rows regardless of `enqueued_at_ms`.
pub fn volume_gc_next_due_ms(last_attempt_ms: Option<i64>, attempt_count: i32) -> i64 {
    match last_attempt_ms {
        None => 0,
        Some(ts) => ts.saturating_add(volume_gc_backoff_ms(attempt_count)),
    }
}

/// Reconciling workspace paired with its live `workspace_leases.lease_epoch` (C1 / I5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgReconcilingWorkspaceRow {
    pub workspace: PgAgentWorkspaceRow,
    pub lease_epoch: i64,
}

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
    /// Runs on `lease_pool` locking `(agent_workspaces, workspace_leases)` to serialize strictly
    /// with `TX-Intent` and `TX-Commit`.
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
            .lease_pool
            .begin()
            .await
            .map_err(|e| CoreError::Storage(format!("pg mark deleting begin: {e}")))?;
        let Some(locked) =
            lock_workspace_and_lease(&mut tx, &tenant_id, &project_id, workspace_id).await?
        else {
            tx.commit()
                .await
                .map_err(|e| CoreError::Storage(format!("pg mark deleting noop commit: {e}")))?;
            return Ok(false);
        };
        if locked.lifecycle_state == "deleted" {
            tx.commit()
                .await
                .map_err(|e| CoreError::Storage(format!("pg mark deleting noop commit: {e}")))?;
            return Ok(false);
        }
        let now_ms = pg_clock_ms(&mut tx).await?;

        sqlx::query(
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

    /// List pending volume deletions ordered by virtual next-due time so fresh deletions
    /// (`last_attempt_ms IS NULL`) always sort ahead of retries and persistently failing
    /// rows rotate behind capped exponential backoff instead of starving newer entries.
    pub async fn list_pending_volume_gc(&self, limit: i64) -> CoreResult<Vec<PgVolumeGcRow>> {
        let capped = limit.clamp(1, 500);
        let rows = sqlx::query(
            "SELECT tenant_id, project_id, workspace_id, cube_volume_id, reason,
                    enqueued_at_ms, last_attempt_ms, attempt_count, last_error
             FROM workspace_volume_gc_queue
             ORDER BY
                 CASE
                     WHEN last_attempt_ms IS NULL THEN 0::bigint
                     ELSE last_attempt_ms + LEAST(
                         $2::bigint,
                         $3::bigint * (1::bigint << LEAST(GREATEST(attempt_count, 1) - 1, 6))
                     )
                 END ASC,
                 attempt_count ASC,
                 enqueued_at_ms ASC,
                 tenant_id ASC,
                 project_id ASC,
                 workspace_id ASC,
                 cube_volume_id ASC
             LIMIT $1",
        )
        .bind(capped)
        .bind(VOLUME_GC_BACKOFF_MAX_MS)
        .bind(VOLUME_GC_BACKOFF_BASE_MS)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg list pending volume gc: {e}")))?;
        Ok(rows.iter().map(map_gc_row).collect())
    }

    /// Return workspaces requiring reconciliation alongside their live `workspace_leases.lease_epoch`.
    ///
    /// Healthy in-flight creations (`pending_create_intent_id IS NOT NULL` under a live non-expired
    /// lease) are strictly excluded so the background reconciler never destroys an active creation.
    pub async fn list_reconciling_workspaces(
        &self,
        limit: i64,
    ) -> CoreResult<Vec<PgReconcilingWorkspaceRow>> {
        let capped = limit.clamp(1, 500);
        let sql = format!(
            "SELECT {WORKSPACE_SELECT_COLS_W}, COALESCE(l.lease_epoch, 0) AS current_lease_epoch
             FROM agent_workspaces w
             LEFT JOIN workspace_leases l
               ON l.tenant_id = w.tenant_id
              AND l.project_id = w.project_id
              AND l.workspace_id = w.workspace_id
             WHERE w.lifecycle_state = 'reconciling'
                OR (
                    w.pending_create_intent_id IS NOT NULL
                    AND w.lifecycle_state NOT IN ('deleting', 'deleted')
                    AND (
                        l.lease_owner IS NULL
                        OR l.lease_expires_at_ms IS NULL
                        OR l.lease_expires_at_ms < floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint
                    )
                )
             ORDER BY w.updated_at_ms ASC
             LIMIT $1"
        );
        let rows = sqlx::query(&sql)
            .bind(capped)
            .fetch_all(&self.lease_pool)
            .await
            .map_err(|e| CoreError::Storage(format!("pg list reconciling workspaces: {e}")))?;
        Ok(rows
            .iter()
            .map(|r| PgReconcilingWorkspaceRow {
                workspace: map_workspace_row(r),
                lease_epoch: r.get("current_lease_epoch"),
            })
            .collect())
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
    /// locks `(agent_workspaces, workspace_leases)` FIRST (matching `mark_deleting_and_enqueue_volume_gc`
    /// to prevent AB-BA deadlocks), verifies `lifecycle_state == 'deleting'`, removes the GC queue row,
    /// and marks `agent_workspaces.lifecycle_state = 'deleted'`.
    /// Returns `Ok(false)` without mutating `agent_workspaces` if the workspace is not `'deleting'`
    /// or the queue row does not exist.
    pub async fn confirm_volume_deleted(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        cube_volume_id: &str,
    ) -> CoreResult<bool> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let workspace_id = workspace_id.trim();

        let mut tx = self
            .lease_pool
            .begin()
            .await
            .map_err(|e| CoreError::Storage(format!("pg confirm volume deleted begin: {e}")))?;

        let Some(locked) =
            lock_workspace_and_lease(&mut tx, &tenant_id, &project_id, workspace_id).await?
        else {
            tx.commit().await.map_err(|e| {
                CoreError::Storage(format!("pg confirm volume deleted noop commit: {e}"))
            })?;
            return Ok(false);
        };
        if locked.lifecycle_state != "deleting" {
            tx.commit().await.map_err(|e| {
                CoreError::Storage(format!("pg confirm volume deleted noop commit: {e}"))
            })?;
            return Ok(false);
        }

        let deleted = sqlx::query(
            "DELETE FROM workspace_volume_gc_queue
             WHERE tenant_id = $1 AND project_id = $2
               AND workspace_id = $3 AND cube_volume_id = $4",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id)
        .bind(cube_volume_id.trim())
        .execute(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg delete volume gc row: {e}")))?;

        if deleted.rows_affected() == 0 {
            tx.commit().await.map_err(|e| {
                CoreError::Storage(format!("pg confirm volume deleted noop commit: {e}"))
            })?;
            return Ok(false);
        }

        let now_ms = pg_clock_ms(&mut tx).await?;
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
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3
               AND lifecycle_state = 'deleting'",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id)
        .bind(now_ms)
        .execute(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg mark workspace deleted: {e}")))?;

        tx.commit()
            .await
            .map_err(|e| CoreError::Storage(format!("pg confirm volume deleted commit: {e}")))?;
        Ok(true)
    }

    /// Look up any pending external volume GC queue row for a specific workspace.
    pub async fn get_volume_gc_entry(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
    ) -> CoreResult<Option<PgVolumeGcRow>> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let row = sqlx::query(
            "SELECT tenant_id, project_id, workspace_id, cube_volume_id, reason,
                    enqueued_at_ms, last_attempt_ms, attempt_count, last_error
             FROM workspace_volume_gc_queue
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3
             ORDER BY enqueued_at_ms ASC
             LIMIT 1",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id.trim())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg get volume gc entry: {e}")))?;
        Ok(row.as_ref().map(map_gc_row))
    }

    /// Mark an ephemeral workspace (`cube_volume_id IS NULL`) as `'deleted'` atomically under
    /// `(agent_workspaces, workspace_leases)` row locks and a live `(lease_owner, lease_epoch)`
    /// fence. Fails closed with `DURABILITY_VIOLATION` if the workspace owns a `cube_volume_id`
    /// and rejects any unresolved `pending_create_intent_id`.
    pub async fn mark_workspace_deleted_no_volume(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        lease_owner: &str,
        lease_epoch: i64,
    ) -> CoreResult<bool> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let workspace_id = workspace_id.trim();

        let mut tx =
            self.lease_pool.begin().await.map_err(|e| {
                CoreError::Storage(format!("pg delete no-volume workspace begin: {e}"))
            })?;
        let Some(locked) =
            lock_workspace_and_lease(&mut tx, &tenant_id, &project_id, workspace_id).await?
        else {
            tx.commit().await.map_err(|e| {
                CoreError::Storage(format!("pg delete no-volume workspace noop commit: {e}"))
            })?;
            return Ok(false);
        };
        if locked.cube_volume_id.is_some() {
            return Err(CoreError::Storage(format!(
                "DURABILITY_VIOLATION: workspace '{workspace_id}' owns a persistent cube_volume_id and must delete via 3-phase volume GC"
            )));
        }
        if locked.lifecycle_state == "deleted" {
            tx.commit().await.map_err(|e| {
                CoreError::Storage(format!("pg delete no-volume workspace noop commit: {e}"))
            })?;
            return Ok(false);
        }
        let now_ms = pg_clock_ms(&mut tx).await?;
        verify_live_lease_fence(&locked, lease_owner, lease_epoch, now_ms)?;
        if let Some(ref intent) = locked.pending_create_intent_id {
            return Err(CoreError::Storage(format!(
                "WORKSPACE_RECONCILING: workspace '{workspace_id}' has unresolved pending_create_intent_id '{intent}'"
            )));
        }
        sqlx::query(
            "UPDATE agent_workspaces
             SET lifecycle_state = 'deleted',
                 active_sandbox_id = NULL,
                 active_sandbox_state = NULL,
                 active_sandbox_backend = NULL,
                 active_pause_snapshot_id = NULL,
                 active_pause_remote_status = NULL,
                 pending_create_intent_id = NULL,
                 pending_create_lease_epoch = NULL,
                 pending_create_started_at_ms = NULL,
                 updated_at_ms = $4
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3
               AND cube_volume_id IS NULL
               AND pending_create_intent_id IS NULL",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id)
        .bind(now_ms)
        .execute(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg mark no-volume workspace deleted: {e}")))?;

        tx.commit().await.map_err(|e| {
            CoreError::Storage(format!("pg delete no-volume workspace commit: {e}"))
        })?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_gc_backoff_curve_is_exponential_and_capped() {
        assert_eq!(volume_gc_backoff_ms(0), 5_000);
        assert_eq!(volume_gc_backoff_ms(1), 5_000);
        assert_eq!(volume_gc_backoff_ms(2), 10_000);
        assert_eq!(volume_gc_backoff_ms(3), 20_000);
        assert_eq!(volume_gc_backoff_ms(4), 40_000);
        assert_eq!(volume_gc_backoff_ms(5), 80_000);
        assert_eq!(volume_gc_backoff_ms(6), 160_000);
        assert_eq!(volume_gc_backoff_ms(7), VOLUME_GC_BACKOFF_MAX_MS);
        assert_eq!(volume_gc_backoff_ms(50), VOLUME_GC_BACKOFF_MAX_MS);
        assert_eq!(volume_gc_backoff_ms(i32::MAX), VOLUME_GC_BACKOFF_MAX_MS);
    }

    #[test]
    fn volume_gc_next_due_prioritizes_unattempted_over_failed_rows() {
        assert_eq!(volume_gc_next_due_ms(None, 0), 0);
        assert_eq!(volume_gc_next_due_ms(Some(1_000), 1), 6_000);
        assert_eq!(volume_gc_next_due_ms(Some(1_000), 2), 11_000);
        assert!(volume_gc_next_due_ms(None, 0) < volume_gc_next_due_ms(Some(1_000), 1));
    }
}
