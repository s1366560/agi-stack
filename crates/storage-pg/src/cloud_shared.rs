//! Multi-replica Cloud PostgreSQL shared stores for WS/SSE tickets, attachment metadata,
//! and runtime audit events (`0012_cloud_shared_state.sql`).

use agistack_core::ports::{CoreError, CoreResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, Row};

use crate::sql_util::{normalize_project, now_epoch_ms};

/// PostgreSQL-backed atomic single-use WebSocket/SSE ticket store shared across Cloud replicas.
#[derive(Clone)]
pub struct PgWsTicketStore {
    pool: PgPool,
}

impl PgWsTicketStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub async fn insert(
        &self,
        ticket_hash: &str,
        principal_json: &Value,
        expires_at_ms: i64,
    ) -> CoreResult<()> {
        let now = now_epoch_ms();
        // Opportunistically prune expired tickets to keep table compact.
        let _ = sqlx::query("DELETE FROM ws_tickets WHERE expires_at_ms < $1")
            .bind(now)
            .execute(&self.pool)
            .await;

        sqlx::query(
            "INSERT INTO ws_tickets (ticket_hash, principal_json, expires_at_ms)
             VALUES ($1, $2, $3)
             ON CONFLICT (ticket_hash) DO UPDATE SET
               principal_json = EXCLUDED.principal_json,
               expires_at_ms = EXCLUDED.expires_at_ms",
        )
        .bind(ticket_hash)
        .bind(principal_json)
        .bind(expires_at_ms)
        .execute(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg insert ws ticket: {e}")))?;
        Ok(())
    }

    /// Atomically consume a ticket across all replicas; returns `Some(principal_json)`
    /// strictly once iff the ticket existed, has not been consumed, and has not expired.
    pub async fn consume(&self, ticket_hash: &str, now_ms: i64) -> CoreResult<Option<Value>> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| CoreError::Storage(format!("pg consume ws ticket tx: {e}")))?;
        let row: Option<(Value, i64)> = sqlx::query_as(
            "DELETE FROM ws_tickets
             WHERE ticket_hash = $1
             RETURNING principal_json, expires_at_ms",
        )
        .bind(ticket_hash)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg consume ws ticket: {e}")))?;
        let Some((principal_json, expires_at_ms)) = row else {
            tx.commit()
                .await
                .map_err(|e| CoreError::Storage(format!("pg consume ws ticket commit: {e}")))?;
            return Ok(None);
        };
        let inserted = sqlx::query(
            "INSERT INTO consumed_ws_tickets (ticket_hash, consumed_at_ms, expires_at_ms)
             VALUES ($1, $2, $3)
             ON CONFLICT (ticket_hash) DO NOTHING",
        )
        .bind(ticket_hash)
        .bind(now_ms)
        .bind(expires_at_ms)
        .execute(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg record consumed ws ticket: {e}")))?;
        let _ = sqlx::query("DELETE FROM consumed_ws_tickets WHERE expires_at_ms < $1")
            .bind(now_ms)
            .execute(&mut *tx)
            .await;
        tx.commit()
            .await
            .map_err(|e| CoreError::Storage(format!("pg consume ws ticket commit: {e}")))?;
        if inserted.rows_affected() == 1 && now_ms <= expires_at_ms {
            Ok(Some(principal_json))
        } else {
            Ok(None)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredPgAttachment {
    pub id: String,
    pub session_id: String,
    pub filename: String,
    pub mime_type: String,
    pub byte_size: u64,
    pub sha256: String,
    pub object_key: String,
    pub created_at_ms: i64,
    #[serde(default)]
    pub tenant_id: Option<String>,
}

fn decode_attachment_row(r: sqlx::postgres::PgRow) -> StoredPgAttachment {
    StoredPgAttachment {
        id: r.get("id"),
        session_id: r.get("session_id"),
        filename: r.get("filename"),
        mime_type: r.get("mime_type"),
        byte_size: r.get::<i64, _>("byte_size").max(0) as u64,
        sha256: r.get("sha256"),
        object_key: r.get("object_key"),
        created_at_ms: r.get("created_at_ms"),
        tenant_id: r.get("tenant_id"),
    }
}

/// PostgreSQL metadata index for S3-backed content-addressed session attachments.
#[derive(Clone)]
pub struct PgAttachmentMetadataStore {
    pool: PgPool,
    project_id: String,
    tenant_id: Option<String>,
}

impl PgAttachmentMetadataStore {
    pub fn new(pool: PgPool, project_id: &str) -> Self {
        Self {
            pool,
            project_id: normalize_project(project_id),
            tenant_id: None,
        }
    }

    /// Scope reads and writes to an explicit tenant ID instead of unscoped project lookups.
    pub fn with_tenant(mut self, tenant_id: impl Into<String>) -> Self {
        let trimmed = tenant_id.into().trim().to_string();
        self.tenant_id = (!trimmed.is_empty()).then_some(trimmed);
        self
    }

    pub async fn insert(&self, record: &StoredPgAttachment) -> CoreResult<()> {
        self.insert_for_tenant(self.tenant_id.as_deref(), record)
            .await
    }

    /// Insert attachment metadata with an explicit per-call `tenant_id` override
    /// (falling back to `record.tenant_id`, `self.tenant_id`, or unambiguous `session_headers`).
    pub async fn insert_for_tenant(
        &self,
        tenant_id: Option<&str>,
        record: &StoredPgAttachment,
    ) -> CoreResult<()> {
        let clean_tenant = tenant_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                record
                    .tenant_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .or(self.tenant_id.as_deref());
        sqlx::query(
            "INSERT INTO attachments
                (id, project_id, session_id, filename, mime_type, byte_size, sha256, object_key, created_at_ms, tenant_id)
             VALUES (
                $1, $2, $3, $4, $5, $6, $7, $8, $9,
                COALESCE(
                    $10,
                    (
                        SELECT CASE WHEN COUNT(DISTINCT sh.tenant_id) = 1 THEN MIN(sh.tenant_id) END
                        FROM session_headers sh
                        WHERE sh.project_id = $2 AND sh.session_id = $3
                    )
                )
             )",
        )
        .bind(&record.id)
        .bind(&self.project_id)
        .bind(&record.session_id)
        .bind(&record.filename)
        .bind(&record.mime_type)
        .bind(record.byte_size as i64)
        .bind(&record.sha256)
        .bind(&record.object_key)
        .bind(record.created_at_ms)
        .bind(clean_tenant)
        .execute(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg insert attachment metadata: {e}")))?;
        Ok(())
    }

    /// Resolve the unique owning `tenant_id` of `session_id` within this project when
    /// callers do not pass an explicit tenant ID.
    pub async fn resolve_session_tenant(&self, session_id: &str) -> CoreResult<Option<String>> {
        let tenant: Option<String> = sqlx::query_scalar(
            "SELECT CASE WHEN COUNT(DISTINCT tenant_id) = 1 THEN MIN(tenant_id) END
             FROM session_headers
             WHERE project_id = $1 AND session_id = $2",
        )
        .bind(&self.project_id)
        .bind(session_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg resolve attachment session tenant: {e}")))?;
        Ok(tenant)
    }

    pub async fn get_meta(&self, id: &str) -> CoreResult<Option<StoredPgAttachment>> {
        if let Some(ref tid) = self.tenant_id {
            return self.get_meta_for_tenant(tid, id).await;
        }
        let row = sqlx::query(
            "SELECT id, session_id, filename, mime_type, byte_size, sha256, object_key, created_at_ms, tenant_id
             FROM attachments
             WHERE project_id = $1 AND id = $2",
        )
        .bind(&self.project_id)
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg get attachment metadata: {e}")))?;

        Ok(row.map(decode_attachment_row))
    }

    pub async fn get_meta_for_tenant(
        &self,
        tenant_id: &str,
        id: &str,
    ) -> CoreResult<Option<StoredPgAttachment>> {
        let tid = tenant_id.trim();
        let row = sqlx::query(
            "SELECT id, session_id, filename, mime_type, byte_size, sha256, object_key, created_at_ms, tenant_id
             FROM attachments
             WHERE project_id = $1 AND id = $2
               AND (
                   attachments.tenant_id = $3
                   OR (
                       attachments.tenant_id IS NULL
                       AND EXISTS (
                           SELECT 1 FROM session_headers sh
                           WHERE sh.project_id = attachments.project_id
                             AND sh.session_id = attachments.session_id
                             AND sh.tenant_id = $3
                       )
                       AND NOT EXISTS (
                           SELECT 1 FROM session_headers sh2
                           WHERE sh2.project_id = attachments.project_id
                             AND sh2.session_id = attachments.session_id
                             AND sh2.tenant_id <> $3
                       )
                   )
               )",
        )
        .bind(&self.project_id)
        .bind(id)
        .bind(tid)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg get attachment metadata for tenant: {e}")))?;

        Ok(row.map(decode_attachment_row))
    }

    pub async fn list_for_session(&self, session_id: &str) -> CoreResult<Vec<StoredPgAttachment>> {
        if let Some(ref tid) = self.tenant_id {
            return self.list_for_session_for_tenant(tid, session_id).await;
        }
        let rows = sqlx::query(
            "SELECT id, session_id, filename, mime_type, byte_size, sha256, object_key, created_at_ms, tenant_id
             FROM attachments
             WHERE project_id = $1 AND session_id = $2
             ORDER BY created_at_ms DESC, id ASC",
        )
        .bind(&self.project_id)
        .bind(session_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg list attachments: {e}")))?;

        Ok(rows.into_iter().map(decode_attachment_row).collect())
    }

    pub async fn list_for_session_for_tenant(
        &self,
        tenant_id: &str,
        session_id: &str,
    ) -> CoreResult<Vec<StoredPgAttachment>> {
        let tid = tenant_id.trim();
        let rows = sqlx::query(
            "SELECT id, session_id, filename, mime_type, byte_size, sha256, object_key, created_at_ms, tenant_id
             FROM attachments
             WHERE project_id = $1 AND session_id = $2
               AND (
                   attachments.tenant_id = $3
                   OR (
                       attachments.tenant_id IS NULL
                       AND EXISTS (
                           SELECT 1 FROM session_headers sh
                           WHERE sh.project_id = attachments.project_id
                             AND sh.session_id = attachments.session_id
                             AND sh.tenant_id = $3
                       )
                       AND NOT EXISTS (
                           SELECT 1 FROM session_headers sh2
                           WHERE sh2.project_id = attachments.project_id
                             AND sh2.session_id = attachments.session_id
                             AND sh2.tenant_id <> $3
                       )
                   )
               )
             ORDER BY created_at_ms DESC, id ASC",
        )
        .bind(&self.project_id)
        .bind(session_id)
        .bind(tid)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg list attachments for tenant: {e}")))?;

        Ok(rows.into_iter().map(decode_attachment_row).collect())
    }

    pub async fn exists_for_session(&self, session_id: &str, media_id: &str) -> CoreResult<bool> {
        if let Some(ref tid) = self.tenant_id {
            return self
                .exists_for_session_for_tenant(tid, session_id, media_id)
                .await;
        }
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                SELECT 1 FROM attachments
                WHERE project_id = $1 AND session_id = $2 AND id = $3
             )",
        )
        .bind(&self.project_id)
        .bind(session_id)
        .bind(media_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg check attachment exists: {e}")))?;
        Ok(exists)
    }

    pub async fn exists_for_session_for_tenant(
        &self,
        tenant_id: &str,
        session_id: &str,
        media_id: &str,
    ) -> CoreResult<bool> {
        let tid = tenant_id.trim();
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                SELECT 1 FROM attachments
                WHERE project_id = $1 AND session_id = $2 AND id = $3
                  AND (
                      attachments.tenant_id = $4
                      OR (
                          attachments.tenant_id IS NULL
                          AND EXISTS (
                              SELECT 1 FROM session_headers sh
                              WHERE sh.project_id = attachments.project_id
                                AND sh.session_id = attachments.session_id
                                AND sh.tenant_id = $4
                          )
                          AND NOT EXISTS (
                              SELECT 1 FROM session_headers sh2
                              WHERE sh2.project_id = attachments.project_id
                                AND sh2.session_id = attachments.session_id
                                AND sh2.tenant_id <> $4
                          )
                      )
                  )
             )",
        )
        .bind(&self.project_id)
        .bind(session_id)
        .bind(media_id)
        .bind(tid)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg check attachment exists for tenant: {e}")))?;
        Ok(exists)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredPgAuditRow {
    pub id: String,
    pub kind: String,
    pub session_id: Option<String>,
    pub agent_id: Option<String>,
    pub tool_name: Option<String>,
    pub verdict: String,
    pub rationale: String,
    pub latency_ms: u64,
    pub payload_json: Value,
    pub created_at_ms: i64,
    #[serde(default)]
    pub tenant_id: Option<String>,
}

fn decode_audit_row(r: sqlx::postgres::PgRow) -> StoredPgAuditRow {
    StoredPgAuditRow {
        id: r.get("id"),
        kind: r.get("kind"),
        session_id: r.get("session_id"),
        agent_id: r.get("agent_id"),
        tool_name: r.get("tool_name"),
        verdict: r.get("verdict"),
        rationale: r.get("rationale"),
        latency_ms: r.get::<i64, _>("latency_ms").max(0) as u64,
        payload_json: r.get("payload_json"),
        created_at_ms: r.get("created_at_ms"),
        tenant_id: r.get("tenant_id"),
    }
}

/// PostgreSQL runtime audit log shared across Cloud replicas.
#[derive(Clone)]
pub struct PgAuditStore {
    pool: PgPool,
    project_id: String,
}

impl PgAuditStore {
    pub fn new(pool: PgPool, project_id: &str) -> Self {
        Self {
            pool,
            project_id: normalize_project(project_id),
        }
    }

    pub async fn insert(&self, row: &StoredPgAuditRow) -> CoreResult<()> {
        let explicit_tenant = row
            .tenant_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        sqlx::query(
            "INSERT INTO runtime_audit_events
                (id, project_id, kind, session_id, agent_id, tool_name, verdict, rationale, latency_ms, payload_json, created_at_ms, tenant_id)
             VALUES (
                $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11,
                COALESCE(
                    $12,
                    (
                        SELECT CASE WHEN COUNT(DISTINCT sh.tenant_id) = 1 THEN MIN(sh.tenant_id) END
                        FROM session_headers sh
                        WHERE sh.project_id = $2 AND $4::TEXT IS NOT NULL AND sh.session_id = $4
                    )
                )
             )
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(&row.id)
        .bind(&self.project_id)
        .bind(&row.kind)
        .bind(&row.session_id)
        .bind(&row.agent_id)
        .bind(&row.tool_name)
        .bind(&row.verdict)
        .bind(&row.rationale)
        .bind(row.latency_ms as i64)
        .bind(&row.payload_json)
        .bind(row.created_at_ms)
        .bind(explicit_tenant)
        .execute(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg insert audit event: {e}")))?;
        Ok(())
    }

    pub async fn list_recent(&self, limit: usize) -> CoreResult<Vec<StoredPgAuditRow>> {
        let lim = i64::try_from(limit.max(1)).unwrap_or(100);
        let rows = sqlx::query(
            "SELECT id, kind, session_id, agent_id, tool_name, verdict, rationale, latency_ms, payload_json, created_at_ms, tenant_id
             FROM runtime_audit_events
             WHERE project_id = $1
             ORDER BY created_at_ms DESC, id ASC
             LIMIT $2",
        )
        .bind(&self.project_id)
        .bind(lim)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg list audit events: {e}")))?;

        Ok(rows.into_iter().map(decode_audit_row).collect())
    }

    pub async fn list_recent_for_tenant(
        &self,
        tenant_id: &str,
        limit: usize,
    ) -> CoreResult<Vec<StoredPgAuditRow>> {
        let tid = tenant_id.trim();
        let lim = i64::try_from(limit.max(1)).unwrap_or(100);
        let rows = sqlx::query(
            "SELECT id, kind, session_id, agent_id, tool_name, verdict, rationale, latency_ms, payload_json, created_at_ms, tenant_id
             FROM runtime_audit_events
             WHERE project_id = $1
               AND (
                   runtime_audit_events.tenant_id = $2
                   OR (
                       runtime_audit_events.tenant_id IS NULL
                       AND runtime_audit_events.session_id IS NOT NULL
                       AND EXISTS (
                           SELECT 1 FROM session_headers sh
                           WHERE sh.project_id = runtime_audit_events.project_id
                             AND sh.session_id = runtime_audit_events.session_id
                             AND sh.tenant_id = $2
                       )
                       AND NOT EXISTS (
                           SELECT 1 FROM session_headers sh2
                           WHERE sh2.project_id = runtime_audit_events.project_id
                             AND sh2.session_id = runtime_audit_events.session_id
                             AND sh2.tenant_id <> $2
                       )
                   )
               )
             ORDER BY created_at_ms DESC, id ASC
             LIMIT $3",
        )
        .bind(&self.project_id)
        .bind(tid)
        .bind(lim)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg list audit events for tenant: {e}")))?;

        Ok(rows.into_iter().map(decode_audit_row).collect())
    }
}
