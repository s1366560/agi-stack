//! Authoritative PostgreSQL store for Cloud multi-replica Agent Workspaces (RFC 0002 Stage 3).
//!
//! Coordinates workspace identity/ACL (`agent_workspaces`), single-writer fencing leases
//! (`workspace_leases` on dedicated `lease_pool` using PG `clock_timestamp()`), session
//! bindings (`workspace_session_bindings`), separated VM snapshots (`workspace_vm_snapshots`)
//! vs. volume versions (`workspace_volume_versions`), and the 3-phase volume GC queue
//! (`workspace_volume_gc_queue`).

mod fencing;
mod gc;
#[cfg(test)]
mod gc_tests;
mod leases;
#[cfg(test)]
mod review_r2_pg16_tests;
mod snapshots;
#[cfg(test)]
mod tests;

use std::sync::atomic::{AtomicU64, Ordering};

use agistack_core::fs_port::sha256_hex;
use agistack_core::ports::{CoreError, CoreResult};
use sqlx::{PgPool, Postgres, Row, Transaction};

use crate::sql_util::{normalize_project, normalize_tenant};

pub use fencing::{PgCompleteReconcileInput, PgMarkReconcilingInput, PgUpdateActiveSandboxState};
pub use gc::{
    volume_gc_backoff_ms, volume_gc_next_due_ms, PgReconcilingWorkspaceRow, PgVolumeGcRow,
    VOLUME_GC_BACKOFF_BASE_MS, VOLUME_GC_BACKOFF_MAX_MS,
};
pub use leases::{
    PgCommitSandboxAttach, PgPersistenceStatusUpdate, PgWorkspaceLeaseAcquireOutcome,
    PgWorkspaceLeaseRow,
};
pub use snapshots::{
    PgRecordVmSnapshot, PgRecordVolumeVersion, PgVmSnapshotRow, PgVolumeVersionRow,
};

static FALLBACK_ENTROPY_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Generate a canonical non-guessable CubeSandbox volume ID matching `^[a-zA-Z0-9_-]{1,128}$`:
/// `ws-<sha256(tenant_id)[..12]>-<uuid32>`.
pub fn generate_cube_volume_id(tenant_id: &str) -> String {
    let clean_tenant = normalize_tenant(tenant_id);
    let tenant_hash = sha256_hex(clean_tenant.as_bytes());
    let uuid32 = random_uuid_v4_simple_hex();
    format!("ws-{}-{uuid32}", &tenant_hash[..12])
}

/// Validate a CubeSandbox volume ID against canonical format `^[a-zA-Z0-9_-]{1,128}$` and
/// tenant-scoped prefix `ws-<sha256(tenant_id)[..12]>-` (I3).
pub fn validate_cube_volume_id(tenant_id: &str, raw_volume_id: &str) -> CoreResult<String> {
    let trimmed = raw_volume_id.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(CoreError::Storage(format!(
            "DURABILITY_VIOLATION: invalid cube_volume_id '{raw_volume_id}' (expected ^[a-zA-Z0-9_-]{{1,128}}$)"
        )));
    }
    let clean_tenant = normalize_tenant(tenant_id);
    let tenant_hash = sha256_hex(clean_tenant.as_bytes());
    let expected_prefix = format!("ws-{}-", &tenant_hash[..12]);
    if !trimmed.starts_with(&expected_prefix) || trimmed.len() <= expected_prefix.len() {
        return Err(CoreError::Storage(format!(
            "DURABILITY_VIOLATION: cube_volume_id '{trimmed}' does not match canonical tenant prefix '{expected_prefix}'"
        )));
    }
    Ok(trimmed.to_string())
}

/// Generate a 32-character lowercase hex RFC 4122 v4 UUID using OS CSPRNG (`/dev/urandom` on Unix)
/// with a salted SHA-256 fallback so `agistack-storage-pg` requires zero extra Cargo dependencies.
pub(crate) fn random_uuid_v4_simple_hex() -> String {
    let mut bytes = [0u8; 16];
    let filled_from_os = {
        #[cfg(unix)]
        {
            use std::io::Read;
            std::fs::File::open("/dev/urandom")
                .and_then(|mut f| f.read_exact(&mut bytes))
                .is_ok()
        }
        #[cfg(not(unix))]
        {
            false
        }
    };
    if !filled_from_os {
        let seq = FALLBACK_ENTROPY_COUNTER.fetch_add(1, Ordering::Relaxed);
        let now = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
        let pid = std::process::id();
        let addr = (&bytes as *const [u8; 16]) as usize;
        let digest_hex =
            sha256_hex(format!("agistack:ws-uuid:{pid}:{addr}:{now}:{seq}").as_bytes());
        for (idx, slot) in bytes.iter_mut().enumerate() {
            let pair = &digest_hex[idx * 2..idx * 2 + 2];
            *slot = u8::from_str_radix(pair, 16).unwrap_or(0);
        }
    }
    // Set RFC 4122 version 4 and variant 10xx bits.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Validate a non-empty identifier without control characters.
pub(crate) fn validate_ident<'a>(raw: &'a str, label: &str) -> CoreResult<&'a str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 256 || trimmed.chars().any(char::is_control) {
        return Err(CoreError::Plan(format!("invalid {label}")));
    }
    Ok(trimmed)
}

/// Sample PostgreSQL `clock_timestamp()` in epoch milliseconds after lock acquisition.
pub(crate) async fn pg_clock_ms(tx: &mut Transaction<'_, Postgres>) -> CoreResult<i64> {
    sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint")
        .fetch_one(&mut **tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg workspace clock: {e}")))
}

/// Caller context for workspace ACL checks (`private` owner-only vs `project_shared`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgWorkspaceActor {
    pub tenant_id: String,
    pub project_id: String,
    pub user_id: String,
    pub is_project_member: bool,
    pub is_superadmin: bool,
}

impl PgWorkspaceActor {
    pub fn can_access(&self, ws: &PgAgentWorkspaceRow) -> bool {
        let actor_tenant = normalize_tenant(&self.tenant_id);
        let actor_project = normalize_project(&self.project_id);
        if ws.tenant_id != actor_tenant || ws.project_id != actor_project {
            return false;
        }
        if self.is_superadmin {
            return true;
        }
        match ws.visibility.as_str() {
            "private" => ws.owner_user_id == self.user_id,
            "project_shared" => self.is_project_member || ws.owner_user_id == self.user_id,
            _ => false,
        }
    }
}

/// Authoritative row from `agent_workspaces`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgAgentWorkspaceRow {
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

/// Input parameters for creating a workspace row + initial `workspace_leases` row.
#[derive(Debug, Clone)]
pub struct PgCreateWorkspaceInput {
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

/// Row from `workspace_session_bindings`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgWorkspaceSessionBindingRow {
    pub tenant_id: String,
    pub project_id: String,
    pub session_id: String,
    pub workspace_id: String,
    pub access_mode: String,
    pub task_state: String,
    pub updated_at_ms: i64,
}

pub(crate) const WORKSPACE_SELECT_COLS: &str = "\
    tenant_id, project_id, workspace_id, owner_user_id, name, visibility, \
    provider_id, persistence_mode, cube_volume_id, volume_driver, mount_path, writeback_mode, \
    active_sandbox_id, active_sandbox_state, active_sandbox_backend, \
    active_pause_snapshot_id, active_pause_remote_status, \
    pending_create_intent_id, pending_create_lease_epoch, pending_create_started_at_ms, \
    lifecycle_state, persistence_status, quota_max_bytes, created_at_ms, updated_at_ms";

pub(crate) const WORKSPACE_SELECT_COLS_W: &str = "\
    w.tenant_id, w.project_id, w.workspace_id, w.owner_user_id, w.name, w.visibility, \
    w.provider_id, w.persistence_mode, w.cube_volume_id, w.volume_driver, w.mount_path, w.writeback_mode, \
    w.active_sandbox_id, w.active_sandbox_state, w.active_sandbox_backend, \
    w.active_pause_snapshot_id, w.active_pause_remote_status, \
    w.pending_create_intent_id, w.pending_create_lease_epoch, w.pending_create_started_at_ms, \
    w.lifecycle_state, w.persistence_status, w.quota_max_bytes, w.created_at_ms, w.updated_at_ms";

pub(crate) fn map_workspace_row(r: &sqlx::postgres::PgRow) -> PgAgentWorkspaceRow {
    PgAgentWorkspaceRow {
        tenant_id: r.get("tenant_id"),
        project_id: r.get("project_id"),
        workspace_id: r.get("workspace_id"),
        owner_user_id: r.get("owner_user_id"),
        name: r.get("name"),
        visibility: r.get("visibility"),
        provider_id: r.get("provider_id"),
        persistence_mode: r.get("persistence_mode"),
        cube_volume_id: r.get("cube_volume_id"),
        volume_driver: r.get("volume_driver"),
        mount_path: r.get("mount_path"),
        writeback_mode: r.get("writeback_mode"),
        active_sandbox_id: r.get("active_sandbox_id"),
        active_sandbox_state: r.get("active_sandbox_state"),
        active_sandbox_backend: r.get("active_sandbox_backend"),
        active_pause_snapshot_id: r.get("active_pause_snapshot_id"),
        active_pause_remote_status: r.get("active_pause_remote_status"),
        pending_create_intent_id: r.get("pending_create_intent_id"),
        pending_create_lease_epoch: r.get("pending_create_lease_epoch"),
        pending_create_started_at_ms: r.get("pending_create_started_at_ms"),
        lifecycle_state: r.get("lifecycle_state"),
        persistence_status: r.get("persistence_status"),
        quota_max_bytes: r.get("quota_max_bytes"),
        created_at_ms: r.get("created_at_ms"),
        updated_at_ms: r.get("updated_at_ms"),
    }
}

fn map_session_binding_row(r: &sqlx::postgres::PgRow) -> PgWorkspaceSessionBindingRow {
    PgWorkspaceSessionBindingRow {
        tenant_id: r.get("tenant_id"),
        project_id: r.get("project_id"),
        session_id: r.get("session_id"),
        workspace_id: r.get("workspace_id"),
        access_mode: r.get("access_mode"),
        task_state: r.get("task_state"),
        updated_at_ms: r.get("updated_at_ms"),
    }
}

/// PostgreSQL authoritative workspace metadata, lease fencing, snapshot/version, and GC store.
#[derive(Clone)]
pub struct PgWorkspaceStore {
    pub(crate) pool: PgPool,
    pub(crate) lease_pool: PgPool,
}

impl PgWorkspaceStore {
    pub fn new(pool: PgPool, lease_pool: PgPool) -> Self {
        Self { pool, lease_pool }
    }

    /// Create an `agent_workspaces` row and its paired `workspace_leases` row atomically.
    pub async fn create_workspace(
        &self,
        input: PgCreateWorkspaceInput,
    ) -> CoreResult<PgAgentWorkspaceRow> {
        let tenant_id = normalize_tenant(&input.tenant_id);
        let project_id = normalize_project(&input.project_id);
        let workspace_id = validate_ident(&input.workspace_id, "workspace_id")?.to_string();
        let owner_user_id = validate_ident(&input.owner_user_id, "owner_user_id")?.to_string();
        let name = validate_ident(&input.name, "workspace name")?.to_string();
        let provider_id = validate_ident(&input.provider_id, "provider_id")?.to_string();
        let mount_path = if input.mount_path.trim().is_empty() {
            "/workspace".to_string()
        } else {
            input.mount_path.trim().to_string()
        };
        let writeback_mode = if input.writeback_mode.trim().is_empty() {
            "sync_on_close".to_string()
        } else {
            input.writeback_mode.trim().to_string()
        };
        let cube_volume_id = if input.persistence_mode == "durable_volume" {
            match input.cube_volume_id {
                Some(raw) => Some(validate_cube_volume_id(&tenant_id, &raw)?),
                None => Some(generate_cube_volume_id(&tenant_id)),
            }
        } else {
            if input.cube_volume_id.is_some() {
                return Err(CoreError::Storage(format!(
                    "DURABILITY_VIOLATION: cube_volume_id is forbidden for persistence_mode '{}'",
                    input.persistence_mode
                )));
            }
            None
        };
        let volume_driver = input
            .volume_driver
            .or_else(|| (input.persistence_mode == "durable_volume").then(|| "juicefs".into()));

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| CoreError::Storage(format!("pg create workspace begin: {e}")))?;
        let now_ms = pg_clock_ms(&mut tx).await?;

        let sql = format!(
            "INSERT INTO agent_workspaces (
                tenant_id, project_id, workspace_id, owner_user_id, name, visibility,
                provider_id, persistence_mode, cube_volume_id, volume_driver, mount_path,
                writeback_mode, lifecycle_state, persistence_status, quota_max_bytes,
                created_at_ms, updated_at_ms
            ) VALUES (
                $1, $2, $3, $4, $5, $6,
                $7, $8, $9, $10, $11,
                $12, $13, $14, $15,
                $16, $16
            ) RETURNING {WORKSPACE_SELECT_COLS}"
        );
        let row = sqlx::query(&sql)
            .bind(&tenant_id)
            .bind(&project_id)
            .bind(&workspace_id)
            .bind(&owner_user_id)
            .bind(&name)
            .bind(&input.visibility)
            .bind(&provider_id)
            .bind(&input.persistence_mode)
            .bind(&cube_volume_id)
            .bind(&volume_driver)
            .bind(&mount_path)
            .bind(&writeback_mode)
            .bind(&input.lifecycle_state)
            .bind(&input.persistence_status)
            .bind(input.quota_max_bytes)
            .bind(now_ms)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| CoreError::Storage(format!("pg insert agent_workspace: {e}")))?;

        sqlx::query(
            "INSERT INTO workspace_leases (tenant_id, project_id, workspace_id, lease_epoch)
             VALUES ($1, $2, $3, 0)
             ON CONFLICT (tenant_id, project_id, workspace_id) DO NOTHING",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(&workspace_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg insert workspace_lease: {e}")))?;

        tx.commit()
            .await
            .map_err(|e| CoreError::Storage(format!("pg create workspace commit: {e}")))?;
        Ok(map_workspace_row(&row))
    }

    pub async fn get_workspace(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
    ) -> CoreResult<Option<PgAgentWorkspaceRow>> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let sql = format!(
            "SELECT {WORKSPACE_SELECT_COLS} FROM agent_workspaces
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3"
        );
        let row = sqlx::query(&sql)
            .bind(&tenant_id)
            .bind(&project_id)
            .bind(workspace_id.trim())
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| CoreError::Storage(format!("pg get workspace: {e}")))?;
        Ok(row.as_ref().map(map_workspace_row))
    }

    /// Fetch a workspace strictly enforcing tenant/project/owner ACL.
    /// Cross-tenant or unauthorized callers receive `Ok(None)` without leaking existence.
    pub async fn get_workspace_authorized(
        &self,
        actor: &PgWorkspaceActor,
        workspace_id: &str,
    ) -> CoreResult<Option<PgAgentWorkspaceRow>> {
        let Some(ws) = self
            .get_workspace(&actor.tenant_id, &actor.project_id, workspace_id)
            .await?
        else {
            return Ok(None);
        };
        Ok(actor.can_access(&ws).then_some(ws))
    }

    pub async fn list_workspaces_for_actor(
        &self,
        actor: &PgWorkspaceActor,
        limit: i64,
    ) -> CoreResult<Vec<PgAgentWorkspaceRow>> {
        let tenant_id = normalize_tenant(&actor.tenant_id);
        let project_id = normalize_project(&actor.project_id);
        let capped = limit.clamp(1, 500);
        let sql = format!(
            "SELECT {WORKSPACE_SELECT_COLS} FROM agent_workspaces
             WHERE tenant_id = $1 AND project_id = $2 AND lifecycle_state <> 'deleted'
               AND ($4::bool OR owner_user_id = $5 OR (visibility = 'project_shared' AND $6::bool))
             ORDER BY updated_at_ms DESC
             LIMIT $3"
        );
        let rows = sqlx::query(&sql)
            .bind(&tenant_id)
            .bind(&project_id)
            .bind(capped)
            .bind(actor.is_superadmin)
            .bind(actor.user_id.trim())
            .bind(actor.is_project_member)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| CoreError::Storage(format!("pg list workspaces: {e}")))?;
        Ok(rows.iter().map(map_workspace_row).collect())
    }

    pub async fn mark_workspace_ready(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
    ) -> CoreResult<bool> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let res = sqlx::query(
            "UPDATE agent_workspaces
             SET lifecycle_state = 'ready',
                 updated_at_ms = floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3
               AND lifecycle_state IN ('provisioning', 'failed')",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id.trim())
        .execute(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg mark workspace ready: {e}")))?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn mark_workspace_failed(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
    ) -> CoreResult<bool> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let res = sqlx::query(
            "UPDATE agent_workspaces
             SET lifecycle_state = 'failed',
                 persistence_status = 'unavailable',
                 updated_at_ms = floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3
               AND lifecycle_state NOT IN ('deleting', 'deleted')",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id.trim())
        .execute(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg mark workspace failed: {e}")))?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn upsert_session_binding(
        &self,
        tenant_id: &str,
        project_id: &str,
        session_id: &str,
        workspace_id: &str,
        access_mode: &str,
        task_state: &str,
    ) -> CoreResult<PgWorkspaceSessionBindingRow> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let session_id = validate_ident(session_id, "session_id")?;
        let workspace_id = validate_ident(workspace_id, "workspace_id")?;
        let row = sqlx::query(
            "INSERT INTO workspace_session_bindings (
                tenant_id, project_id, session_id, workspace_id, access_mode, task_state, updated_at_ms
             ) VALUES (
                $1, $2, $3, $4, $5, $6,
                floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint
             )
             ON CONFLICT (tenant_id, project_id, session_id) DO UPDATE SET
                workspace_id = EXCLUDED.workspace_id,
                access_mode = EXCLUDED.access_mode,
                task_state = EXCLUDED.task_state,
                updated_at_ms = EXCLUDED.updated_at_ms
             RETURNING tenant_id, project_id, session_id, workspace_id, access_mode, task_state, updated_at_ms",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(session_id)
        .bind(workspace_id)
        .bind(access_mode)
        .bind(task_state)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg upsert workspace session binding: {e}")))?;
        Ok(map_session_binding_row(&row))
    }

    /// Atomically claim the first session-to-workspace binding via `ON CONFLICT DO NOTHING` (M1).
    /// Returns `(binding, true)` when this caller inserted the initial binding, or `(winner, false)`
    /// when a concurrent request already bound the session.
    pub async fn claim_initial_session_binding(
        &self,
        tenant_id: &str,
        project_id: &str,
        session_id: &str,
        workspace_id: &str,
        access_mode: &str,
        task_state: &str,
    ) -> CoreResult<(PgWorkspaceSessionBindingRow, bool)> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let session_id = validate_ident(session_id, "session_id")?;
        let workspace_id = validate_ident(workspace_id, "workspace_id")?;
        let inserted = sqlx::query(
            "INSERT INTO workspace_session_bindings (
                tenant_id, project_id, session_id, workspace_id, access_mode, task_state, updated_at_ms
             ) VALUES (
                $1, $2, $3, $4, $5, $6,
                floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint
             )
             ON CONFLICT (tenant_id, project_id, session_id) DO NOTHING
             RETURNING tenant_id, project_id, session_id, workspace_id, access_mode, task_state, updated_at_ms",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(session_id)
        .bind(workspace_id)
        .bind(access_mode)
        .bind(task_state)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg claim initial session binding: {e}")))?;

        if let Some(row) = inserted {
            return Ok((map_session_binding_row(&row), true));
        }
        let winner = self
            .get_session_binding(&tenant_id, &project_id, session_id)
            .await?
            .ok_or_else(|| {
                CoreError::Storage(format!(
                    "pg claim initial session binding raced with deletion for session '{session_id}'"
                ))
            })?;
        Ok((winner, false))
    }

    pub async fn get_session_binding(
        &self,
        tenant_id: &str,
        project_id: &str,
        session_id: &str,
    ) -> CoreResult<Option<PgWorkspaceSessionBindingRow>> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let row = sqlx::query(
            "SELECT tenant_id, project_id, session_id, workspace_id, access_mode, task_state, updated_at_ms
             FROM workspace_session_bindings
             WHERE tenant_id = $1 AND project_id = $2 AND session_id = $3",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(session_id.trim())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg get workspace session binding: {e}")))?;
        Ok(row.as_ref().map(map_session_binding_row))
    }

    pub async fn list_session_bindings_for_workspace(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
    ) -> CoreResult<Vec<PgWorkspaceSessionBindingRow>> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let rows = sqlx::query(
            "SELECT tenant_id, project_id, session_id, workspace_id, access_mode, task_state, updated_at_ms
             FROM workspace_session_bindings
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3
             ORDER BY updated_at_ms DESC",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id.trim())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg list session bindings: {e}")))?;
        Ok(rows.iter().map(map_session_binding_row).collect())
    }

    pub async fn find_workspace_for_session(
        &self,
        tenant_id: &str,
        project_id: &str,
        session_id: &str,
    ) -> CoreResult<Option<(PgAgentWorkspaceRow, PgWorkspaceSessionBindingRow)>> {
        let Some(binding) = self
            .get_session_binding(tenant_id, project_id, session_id)
            .await?
        else {
            return Ok(None);
        };
        let Some(ws) = self
            .get_workspace(tenant_id, project_id, &binding.workspace_id)
            .await?
        else {
            return Ok(None);
        };
        Ok(Some((ws, binding)))
    }
}
