//! Multi-replica PostgreSQL [`ScopedStoragePort`] backed by `plugin_scoped_kv`.

use std::sync::Arc;

use agistack_core::ports::{CoreError, CoreResult};
use agistack_runtime::{RuntimeError, RuntimeResult, ScopedStoragePort};
use async_trait::async_trait;
use serde_json::Value;
use sqlx::postgres::PgListener;
use sqlx::{PgPool, Row};

use crate::sql_util::{advisory_lock_key, escape_like_pattern, now_epoch_ms};

/// Result of a transactional revision compare-and-swap on `plugin_scoped_kv`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PgKvCasOutcome {
    Committed,
    Conflict { current_revision: u32 },
}

/// Request parameters for [`PgScopedStorage::compare_and_swap_revision`].
#[derive(Debug, Clone)]
pub struct PgKvCasRequest<'a> {
    pub tenant_id: &'a str,
    pub plugin_id: &'a str,
    pub key: &'a str,
    pub expected_revision: u32,
    pub value_json: Value,
    pub notify_channel: Option<&'a str>,
    pub notify_payload: Option<&'a str>,
}

/// PostgreSQL-backed tenant-and-plugin-isolated KV store shared across Cloud replicas.
#[derive(Clone)]
pub struct PgScopedStorage {
    pool: PgPool,
}

impl PgScopedStorage {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Read a raw JSON value from `plugin_scoped_kv`.
    pub async fn load_json(
        &self,
        tenant_id: &str,
        plugin_id: &str,
        key: &str,
    ) -> CoreResult<Option<Value>> {
        let row: Option<(Value,)> = sqlx::query_as(
            "SELECT value_json FROM plugin_scoped_kv
             WHERE tenant_id = $1 AND plugin_id = $2 AND key = $3",
        )
        .bind(tenant_id)
        .bind(plugin_id)
        .bind(key)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg scoped kv load_json: {e}")))?;
        Ok(row.map(|(v,)| v))
    }

    /// Atomically compare-and-swap a versioned JSON payload in `plugin_scoped_kv`
    /// (`{ "revision": <u32>, ... }`) inside a transaction using `pg_advisory_xact_lock`
    /// and `SELECT ... FOR UPDATE`, emitting an optional `pg_notify` before `COMMIT`.
    pub async fn compare_and_swap_revision(
        &self,
        req: PgKvCasRequest<'_>,
    ) -> CoreResult<PgKvCasOutcome> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| CoreError::Storage(format!("pg scoped kv cas begin: {e}")))?;

        // Serialize writers on (tenant_id, plugin_id, key) even when the row does not exist yet.
        let lock_key =
            advisory_lock_key(&format!("cas:{}:{}", req.tenant_id, req.plugin_id), req.key);
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(lock_key)
            .execute(&mut *tx)
            .await
            .map_err(|e| CoreError::Storage(format!("pg scoped kv cas lock: {e}")))?;

        let existing: Option<(Value,)> = sqlx::query_as(
            "SELECT value_json FROM plugin_scoped_kv
             WHERE tenant_id = $1 AND plugin_id = $2 AND key = $3
             FOR UPDATE",
        )
        .bind(req.tenant_id)
        .bind(req.plugin_id)
        .bind(req.key)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg scoped kv cas select: {e}")))?;

        let current_revision = existing
            .as_ref()
            .and_then(|(val,)| val.get("revision"))
            .and_then(Value::as_u64)
            .and_then(|rev| u32::try_from(rev).ok())
            .unwrap_or(0);

        if current_revision != req.expected_revision {
            return Ok(PgKvCasOutcome::Conflict { current_revision });
        }

        sqlx::query(
            "INSERT INTO plugin_scoped_kv (tenant_id, plugin_id, key, value_json, updated_at_ms)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (tenant_id, plugin_id, key) DO UPDATE SET
               value_json = EXCLUDED.value_json,
               updated_at_ms = EXCLUDED.updated_at_ms",
        )
        .bind(req.tenant_id)
        .bind(req.plugin_id)
        .bind(req.key)
        .bind(req.value_json)
        .bind(now_epoch_ms())
        .execute(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg scoped kv cas upsert: {e}")))?;

        if let Some(channel) = req.notify_channel {
            sqlx::query("SELECT pg_notify($1, $2)")
                .bind(channel)
                .bind(req.notify_payload.unwrap_or(""))
                .execute(&mut *tx)
                .await
                .map_err(|e| CoreError::Storage(format!("pg scoped kv cas notify: {e}")))?;
        }

        tx.commit()
            .await
            .map_err(|e| CoreError::Storage(format!("pg scoped kv cas commit: {e}")))?;
        Ok(PgKvCasOutcome::Committed)
    }

    /// Open a dedicated PostgreSQL `LISTEN` connection subscribed to `channel` with
    /// `eager_reconnect(false)` so disconnect events surface via `PgListener::try_recv()`.
    pub async fn subscribe_channel(&self, channel: &str) -> CoreResult<PgListener> {
        let mut listener = PgListener::connect_with(&self.pool)
            .await
            .map_err(|e| CoreError::Storage(format!("pg LISTEN connect: {e}")))?;
        listener.eager_reconnect(false);
        listener
            .listen(channel)
            .await
            .map_err(|e| CoreError::Storage(format!("pg LISTEN {channel}: {e}")))?;
        Ok(listener)
    }

    /// Used only after the caller has obtained authority for this entire namespace.
    pub async fn purge_plugin(&self, plugin_id: &str) -> RuntimeResult<u64> {
        let res = sqlx::query("DELETE FROM plugin_scoped_kv WHERE plugin_id = $1")
            .bind(plugin_id)
            .execute(&self.pool)
            .await
            .map_err(|e| RuntimeError::Other(format!("pg scoped kv purge_plugin: {e}")))?;
        Ok(res.rows_affected())
    }
}

#[async_trait]
impl ScopedStoragePort for PgScopedStorage {
    fn requires_cluster_retirement(&self) -> bool {
        true
    }

    async fn plugin_data_counts(&self, plugin_id: &str) -> RuntimeResult<(u64, u64)> {
        let (tenants, keys): (i64, i64) = sqlx::query_as(
            "SELECT count(DISTINCT tenant_id), count(*) FROM plugin_scoped_kv WHERE plugin_id = $1",
        )
        .bind(plugin_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| RuntimeError::Other(format!("pg scoped kv counts: {e}")))?;
        Ok((tenants as u64, keys as u64))
    }

    async fn purge_plugin(&self, plugin_id: &str) -> RuntimeResult<u64> {
        PgScopedStorage::purge_plugin(self, plugin_id).await
    }

    async fn append_once(
        &self,
        tenant: &str,
        plugin: &str,
        prefix: &str,
        item: &str,
        value: Value,
        check: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> RuntimeResult<Value> {
        if !check() {
            return Err(RuntimeError::Other("scoped storage grant revoked".into()));
        }
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| RuntimeError::Other(format!("pg scoped kv append_once tx: {e}")))?;

        let lock_key = advisory_lock_key(&format!("{tenant}:{plugin}"), prefix);
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(lock_key)
            .execute(&mut *tx)
            .await
            .map_err(|e| RuntimeError::Other(format!("pg scoped kv lock: {e}")))?;

        if !check() {
            return Err(RuntimeError::Other("scoped storage grant revoked".into()));
        }

        let like_pattern = format!("{}%", escape_like_pattern(prefix));
        let rows = sqlx::query(
            "SELECT key, value_json FROM plugin_scoped_kv
             WHERE tenant_id = $1 AND plugin_id = $2 AND key LIKE $3 ESCAPE '\\'
             ORDER BY key ASC",
        )
        .bind(tenant)
        .bind(plugin)
        .bind(&like_pattern)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| RuntimeError::Other(format!("pg scoped kv scan: {e}")))?;

        let item_suffix = format!(":{item}");
        let mut next_seq: u64 = 0;
        for row in rows {
            let k: String = row.get("key");
            if let Some(rest) = k.strip_prefix(prefix) {
                if rest.ends_with(&item_suffix) {
                    let existing: Value = row.get("value_json");
                    tx.commit().await.map_err(|e| {
                        RuntimeError::Other(format!("pg scoped kv commit existing: {e}"))
                    })?;
                    return Ok(existing);
                }
                if let Some((seq_str, _)) = rest.split_once(':') {
                    if let Ok(seq) = seq_str.parse::<u64>() {
                        next_seq = next_seq.max(seq.saturating_add(1));
                    }
                }
            }
        }

        let new_key = format!("{prefix}{next_seq:016}:{item}");
        sqlx::query(
            "INSERT INTO plugin_scoped_kv (tenant_id, plugin_id, key, value_json, updated_at_ms)
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(tenant)
        .bind(plugin)
        .bind(&new_key)
        .bind(&value)
        .bind(now_epoch_ms())
        .execute(&mut *tx)
        .await
        .map_err(|e| RuntimeError::Other(format!("pg scoped kv insert append_once: {e}")))?;

        if !check() {
            return Err(RuntimeError::Other("scoped storage grant revoked".into()));
        }

        tx.commit()
            .await
            .map_err(|e| RuntimeError::Other(format!("pg scoped kv commit: {e}")))?;
        Ok(value)
    }

    async fn get_value(
        &self,
        tenant_id: &str,
        plugin_id: &str,
        key: &str,
    ) -> RuntimeResult<Option<Value>> {
        let row: Option<(Value,)> = sqlx::query_as(
            "SELECT value_json FROM plugin_scoped_kv
             WHERE tenant_id = $1 AND plugin_id = $2 AND key = $3",
        )
        .bind(tenant_id)
        .bind(plugin_id)
        .bind(key)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RuntimeError::Other(format!("pg scoped kv get: {e}")))?;
        Ok(row.map(|(v,)| v))
    }

    async fn set_value(
        &self,
        tenant_id: &str,
        plugin_id: &str,
        key: &str,
        value: Value,
    ) -> RuntimeResult<()> {
        sqlx::query(
            "INSERT INTO plugin_scoped_kv (tenant_id, plugin_id, key, value_json, updated_at_ms)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (tenant_id, plugin_id, key) DO UPDATE SET
               value_json = EXCLUDED.value_json,
               updated_at_ms = EXCLUDED.updated_at_ms",
        )
        .bind(tenant_id)
        .bind(plugin_id)
        .bind(key)
        .bind(value)
        .bind(now_epoch_ms())
        .execute(&self.pool)
        .await
        .map_err(|e| RuntimeError::Other(format!("pg scoped kv set: {e}")))?;
        Ok(())
    }

    async fn create_if_absent(
        &self,
        tenant_id: &str,
        plugin_id: &str,
        key: &str,
        value: Value,
    ) -> RuntimeResult<bool> {
        let res = sqlx::query(
            "INSERT INTO plugin_scoped_kv (tenant_id, plugin_id, key, value_json, updated_at_ms)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (tenant_id, plugin_id, key) DO NOTHING",
        )
        .bind(tenant_id)
        .bind(plugin_id)
        .bind(key)
        .bind(value)
        .bind(now_epoch_ms())
        .execute(&self.pool)
        .await
        .map_err(|e| RuntimeError::Other(format!("pg scoped kv create_if_absent: {e}")))?;
        Ok(res.rows_affected() == 1)
    }

    async fn delete_value(
        &self,
        tenant_id: &str,
        plugin_id: &str,
        key: &str,
    ) -> RuntimeResult<bool> {
        let res = sqlx::query(
            "DELETE FROM plugin_scoped_kv
             WHERE tenant_id = $1 AND plugin_id = $2 AND key = $3",
        )
        .bind(tenant_id)
        .bind(plugin_id)
        .bind(key)
        .execute(&self.pool)
        .await
        .map_err(|e| RuntimeError::Other(format!("pg scoped kv delete: {e}")))?;
        Ok(res.rows_affected() > 0)
    }

    async fn list_keys(
        &self,
        tenant_id: &str,
        plugin_id: &str,
        prefix: &str,
    ) -> RuntimeResult<Vec<String>> {
        let like_pattern = format!("{}%", escape_like_pattern(prefix));
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT key FROM plugin_scoped_kv
             WHERE tenant_id = $1 AND plugin_id = $2 AND key LIKE $3 ESCAPE '\\'
             ORDER BY key ASC",
        )
        .bind(tenant_id)
        .bind(plugin_id)
        .bind(&like_pattern)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RuntimeError::Other(format!("pg scoped kv list: {e}")))?;
        Ok(rows.into_iter().map(|(k,)| k).collect())
    }
}
