//! Single-writer workspace lease fencing (`workspace_leases`), `TX-Intent` / `TX-Commit`,
//! fail-closed reconciling transitions (RFC 0002 v1.2), and fenced persistence status updates.
//!
//! All lease & fencing transactions run on the dedicated `lease_pool` using PostgreSQL's
//! authoritative `clock_timestamp()` after acquiring row locks (`FOR UPDATE`).

use agistack_core::ports::{CoreError, CoreResult};
use sqlx::{Postgres, Row, Transaction};

use crate::sql_util::{normalize_project, normalize_tenant};
use crate::workspace_store::{pg_clock_ms, validate_ident, PgWorkspaceStore};

/// Current row snapshot from `workspace_leases`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgWorkspaceLeaseRow {
    pub tenant_id: String,
    pub project_id: String,
    pub workspace_id: String,
    pub lease_owner: Option<String>,
    pub lease_epoch: i64,
    pub lease_expires_at_ms: Option<i64>,
    pub heartbeat_at_ms: Option<i64>,
    pub dirty_exec_in_flight: bool,
}

/// Atomic acquisition outcome for [`PgWorkspaceStore::acquire_lease`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PgWorkspaceLeaseAcquireOutcome {
    Acquired {
        lease_epoch: i64,
        lease_expires_at_ms: i64,
        took_over_expired: bool,
        dirty_exec_in_flight: bool,
    },
    Held {
        owner: String,
        lease_expires_at_ms: i64,
    },
}

/// Parameters for fenced `TX-Commit` attaching a newly provisioned sandbox.
#[derive(Debug, Clone)]
pub struct PgCommitSandboxAttach {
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

/// Parameters for fenced persistence status reporting (honoring RFC 0002 §3.4 fail-closed rules).
#[derive(Debug, Clone)]
pub struct PgPersistenceStatusUpdate {
    pub tenant_id: String,
    pub project_id: String,
    pub workspace_id: String,
    pub lease_owner: String,
    pub lease_epoch: i64,
    pub persistence_status: String,
    pub active_pause_snapshot_id: Option<String>,
    pub active_pause_remote_status: Option<String>,
    /// True ONLY after `juicefs umount --flush` confirmed flush for `async_buffered` workspaces.
    pub flushed_on_unmount: bool,
}

pub(super) struct LockedWorkspaceAndLease {
    pub(super) lifecycle_state: String,
    pub(super) persistence_mode: String,
    pub(super) cube_volume_id: Option<String>,
    pub(super) writeback_mode: String,
    pub(super) active_sandbox_id: Option<String>,
    pub(super) active_pause_remote_status: Option<String>,
    pub(super) pending_create_intent_id: Option<String>,
    pub(super) lease_owner: Option<String>,
    pub(super) lease_epoch: i64,
    pub(super) lease_expires_at_ms: Option<i64>,
    pub(super) dirty_exec_in_flight: bool,
}

pub(super) async fn lock_workspace_and_lease(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: &str,
    project_id: &str,
    workspace_id: &str,
) -> CoreResult<Option<LockedWorkspaceAndLease>> {
    let row = sqlx::query(
        "SELECT
            w.lifecycle_state,
            w.persistence_mode,
            w.cube_volume_id,
            w.writeback_mode,
            w.active_sandbox_id,
            w.active_pause_remote_status,
            w.pending_create_intent_id,
            l.lease_owner,
            l.lease_epoch,
            l.lease_expires_at_ms,
            l.dirty_exec_in_flight
         FROM agent_workspaces w
         JOIN workspace_leases l
           ON l.tenant_id = w.tenant_id
          AND l.project_id = w.project_id
          AND l.workspace_id = w.workspace_id
         WHERE w.tenant_id = $1 AND w.project_id = $2 AND w.workspace_id = $3
         FOR UPDATE OF w, l",
    )
    .bind(tenant_id)
    .bind(project_id)
    .bind(workspace_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| CoreError::Storage(format!("pg lock workspace+lease: {e}")))?;

    Ok(row.map(|r| LockedWorkspaceAndLease {
        lifecycle_state: r.get("lifecycle_state"),
        persistence_mode: r.get("persistence_mode"),
        cube_volume_id: r.get("cube_volume_id"),
        writeback_mode: r.get("writeback_mode"),
        active_sandbox_id: r.get("active_sandbox_id"),
        active_pause_remote_status: r.get("active_pause_remote_status"),
        pending_create_intent_id: r.get("pending_create_intent_id"),
        lease_owner: r.get("lease_owner"),
        lease_epoch: r.get("lease_epoch"),
        lease_expires_at_ms: r.get("lease_expires_at_ms"),
        dirty_exec_in_flight: r.get("dirty_exec_in_flight"),
    }))
}

pub(super) fn verify_live_lease_fence(
    locked: &LockedWorkspaceAndLease,
    lease_owner: &str,
    lease_epoch: i64,
    now_ms: i64,
) -> CoreResult<()> {
    if locked.lease_owner.as_deref() != Some(lease_owner) || locked.lease_epoch != lease_epoch {
        return Err(CoreError::Storage(format!(
            "WORKSPACE_LEASE_FENCE_REJECTED: expected owner '{lease_owner}' epoch {lease_epoch}, found owner {:?} epoch {}",
            locked.lease_owner, locked.lease_epoch
        )));
    }
    if locked.lease_expires_at_ms.is_none_or(|exp| exp < now_ms) {
        return Err(CoreError::Storage(format!(
            "WORKSPACE_LEASE_EXPIRED: owner '{lease_owner}' epoch {lease_epoch} expired"
        )));
    }
    Ok(())
}

impl PgWorkspaceStore {
    pub async fn get_lease(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
    ) -> CoreResult<Option<PgWorkspaceLeaseRow>> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let row = sqlx::query(
            "SELECT tenant_id, project_id, workspace_id, lease_owner, lease_epoch,
                    lease_expires_at_ms, heartbeat_at_ms, dirty_exec_in_flight
             FROM workspace_leases
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id.trim())
        .fetch_optional(&self.lease_pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg get workspace lease: {e}")))?;

        Ok(row.map(|r| PgWorkspaceLeaseRow {
            tenant_id: r.get("tenant_id"),
            project_id: r.get("project_id"),
            workspace_id: r.get("workspace_id"),
            lease_owner: r.get("lease_owner"),
            lease_epoch: r.get("lease_epoch"),
            lease_expires_at_ms: r.get("lease_expires_at_ms"),
            heartbeat_at_ms: r.get("heartbeat_at_ms"),
            dirty_exec_in_flight: r.get("dirty_exec_in_flight"),
        }))
    }

    /// Acquire or take over the single-writer workspace lease on `lease_pool` using PG `clock_timestamp()`.
    pub async fn acquire_lease(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        lease_owner: &str,
        ttl_ms: i64,
    ) -> CoreResult<PgWorkspaceLeaseAcquireOutcome> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let workspace_id = validate_ident(workspace_id, "workspace_id")?;
        let lease_owner = validate_ident(lease_owner, "lease_owner")?;

        let mut tx =
            self.lease_pool.begin().await.map_err(|e| {
                CoreError::Storage(format!("pg acquire workspace lease begin: {e}"))
            })?;

        let Some(locked) =
            lock_workspace_and_lease(&mut tx, &tenant_id, &project_id, workspace_id).await?
        else {
            return Err(CoreError::Storage(format!(
                "WORKSPACE_NOT_FOUND: workspace '{workspace_id}' does not exist"
            )));
        };
        if matches!(locked.lifecycle_state.as_str(), "deleting" | "deleted") {
            return Err(CoreError::Storage(format!(
                "WORKSPACE_DELETING: workspace '{workspace_id}' is in state '{}'",
                locked.lifecycle_state
            )));
        }

        let now_ms = pg_clock_ms(&mut tx).await?;
        let ttl = ttl_ms.max(100);
        if let Some(ref existing_owner) = locked.lease_owner {
            if existing_owner != lease_owner
                && locked.lease_expires_at_ms.is_some_and(|exp| exp >= now_ms)
            {
                let exp = locked.lease_expires_at_ms.unwrap_or(now_ms);
                tx.commit().await.map_err(|e| {
                    CoreError::Storage(format!("pg acquire workspace lease held commit: {e}"))
                })?;
                return Ok(PgWorkspaceLeaseAcquireOutcome::Held {
                    owner: existing_owner.clone(),
                    lease_expires_at_ms: exp,
                });
            }
        }

        let took_over_expired = locked.lease_owner.is_some()
            && locked.lease_expires_at_ms.is_some_and(|exp| exp < now_ms);
        let next_expires_at_ms = now_ms.saturating_add(ttl);
        let dirty_exec_in_flight = locked.dirty_exec_in_flight;

        let updated = sqlx::query(
            "UPDATE workspace_leases
             SET lease_owner = $4,
                 lease_epoch = lease_epoch + 1,
                 lease_expires_at_ms = $5,
                 heartbeat_at_ms = $6
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3
             RETURNING lease_epoch, lease_expires_at_ms",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id)
        .bind(lease_owner)
        .bind(next_expires_at_ms)
        .bind(now_ms)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg update workspace lease: {e}")))?;

        tx.commit()
            .await
            .map_err(|e| CoreError::Storage(format!("pg acquire workspace lease commit: {e}")))?;

        Ok(PgWorkspaceLeaseAcquireOutcome::Acquired {
            lease_epoch: updated.get("lease_epoch"),
            lease_expires_at_ms: updated.get("lease_expires_at_ms"),
            took_over_expired,
            dirty_exec_in_flight,
        })
    }

    /// Renew a live workspace lease strictly fenced by `(lease_owner, lease_epoch)` and `clock_timestamp()`.
    pub async fn renew_lease(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        lease_owner: &str,
        lease_epoch: i64,
        ttl_ms: i64,
    ) -> CoreResult<Option<i64>> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let ttl = ttl_ms.max(100);
        let mut tx = self
            .lease_pool
            .begin()
            .await
            .map_err(|e| CoreError::Storage(format!("pg renew workspace lease begin: {e}")))?;
        let now_ms = pg_clock_ms(&mut tx).await?;
        let next_expires = now_ms.saturating_add(ttl);
        let renewed: Option<i64> = sqlx::query_scalar(
            "UPDATE workspace_leases
             SET lease_expires_at_ms = $6,
                 heartbeat_at_ms = $7
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3
               AND lease_owner = $4 AND lease_epoch = $5
               AND lease_expires_at_ms >= floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint
             RETURNING lease_expires_at_ms",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id.trim())
        .bind(lease_owner)
        .bind(lease_epoch)
        .bind(next_expires)
        .bind(now_ms)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg renew workspace lease: {e}")))?;
        tx.commit()
            .await
            .map_err(|e| CoreError::Storage(format!("pg renew workspace lease commit: {e}")))?;
        Ok(renewed)
    }

    /// Release a workspace lease strictly fenced by `(lease_owner, lease_epoch)`.
    pub async fn release_lease(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        lease_owner: &str,
        lease_epoch: i64,
    ) -> CoreResult<bool> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let res = sqlx::query(
            "UPDATE workspace_leases
             SET lease_owner = NULL,
                 lease_expires_at_ms = NULL,
                 dirty_exec_in_flight = FALSE
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3
               AND lease_owner = $4 AND lease_epoch = $5",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id.trim())
        .bind(lease_owner)
        .bind(lease_epoch)
        .execute(&self.lease_pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg release workspace lease: {e}")))?;
        Ok(res.rows_affected() > 0)
    }

    /// Toggle `dirty_exec_in_flight` strictly fenced by a live `(lease_owner, lease_epoch)`.
    pub async fn set_dirty_exec(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        lease_owner: &str,
        lease_epoch: i64,
        dirty: bool,
    ) -> CoreResult<bool> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let res = sqlx::query(
            "UPDATE workspace_leases
             SET dirty_exec_in_flight = $6,
                 heartbeat_at_ms = floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3
               AND lease_owner = $4 AND lease_epoch = $5
               AND lease_expires_at_ms >= floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id.trim())
        .bind(lease_owner)
        .bind(lease_epoch)
        .bind(dirty)
        .execute(&self.lease_pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg set dirty_exec_in_flight: {e}")))?;
        Ok(res.rows_affected() > 0)
    }
}
