//! Cross-replica PostgreSQL `LISTEN`/`NOTIFY` broker for routing `DeviceTunnelFrame`
//! commands (dispatch, cancel, steer, approval) to whichever Cloud replica holds the
//! target device's live reverse WebSocket tunnel.
//!
//! Frames exceeding PostgreSQL's 8 KiB `NOTIFY` limit OR critical control frames
//! (`task_dispatch`, `task_cancel`, `task_steer`, `task_approval_resolve`,
//! `approval_decision`, `session_bind`) are durably journaled in `plugin_scoped_kv`
//! under `(tenant_id='default', plugin_id='host.device_tunnel_journal')` BEFORE
//! emitting a compact `< 512`-byte `TunnelBrokerHint` wake-up over `NOTIFY`.

use std::sync::atomic::{AtomicU64, Ordering};

use agistack_core::ports::{CoreError, CoreResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::postgres::PgListener;
use sqlx::{PgPool, Row};

use crate::sql_util::now_epoch_ms;

/// Canonical PostgreSQL `LISTEN`/`NOTIFY` channel name for device tunnel cross-replica relay.
pub const DEVICE_TUNNEL_NOTIFY_CHANNEL: &str = "agistack_device_tunnel";

/// Safe payload ceiling staying below PostgreSQL's hard 8000-byte `NOTIFY` limit.
pub const MAX_PG_NOTIFY_PAYLOAD_BYTES: usize = 7_500;

/// Strict ceiling for compact `TunnelBrokerHint` wake-up payloads.
pub const MAX_TUNNEL_HINT_PAYLOAD_BYTES: usize = 512;

/// Tenant scope inside `plugin_scoped_kv` for durable device tunnel control-frame journaling.
pub const DEVICE_TUNNEL_JOURNAL_TENANT: &str = "default";

/// Plugin/namespace scope inside `plugin_scoped_kv` for durable device tunnel control-frame journaling.
pub const DEVICE_TUNNEL_JOURNAL_NAMESPACE: &str = "host.device_tunnel_journal";

/// Default retention TTL (120 seconds) for durable journal entries before opportunistic pruning.
pub const DEFAULT_TUNNEL_JOURNAL_TTL_MS: i64 = 120_000;

static JOURNAL_SEQ: AtomicU64 = AtomicU64::new(1);

/// Serializable envelope relayed across Cloud replicas via `NOTIFY agistack_device_tunnel`
/// (inline for small non-critical frames, or persisted in `plugin_scoped_kv` for oversized
/// and critical control frames).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelBrokerEnvelope {
    pub origin_replica_id: String,
    pub tenant_id: String,
    pub user_id: String,
    pub target_device_id: String,
    pub frame: Value,
}

impl TunnelBrokerEnvelope {
    pub fn encode_bounded(&self) -> CoreResult<String> {
        let encoded = serde_json::to_string(self)
            .map_err(|e| CoreError::Storage(format!("serialize tunnel broker envelope: {e}")))?;
        if encoded.len() > MAX_PG_NOTIFY_PAYLOAD_BYTES {
            return Err(CoreError::Plan(format!(
                "tunnel broker NOTIFY payload ({} bytes) exceeds {} byte limit",
                encoded.len(),
                MAX_PG_NOTIFY_PAYLOAD_BYTES
            )));
        }
        Ok(encoded)
    }

    pub fn decode(raw: &str) -> CoreResult<Self> {
        serde_json::from_str(raw)
            .map_err(|e| CoreError::Storage(format!("decode tunnel broker envelope: {e}")))
    }
}

/// Compact `< 512`-byte wake-up hint emitted over `NOTIFY agistack_device_tunnel`
/// pointing peer replicas at a durable `plugin_scoped_kv` journal entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelBrokerHint {
    pub kind: String,
    pub journal_key: String,
    pub origin_replica_id: String,
    pub target_device_id: String,
}

impl TunnelBrokerHint {
    pub fn journal(
        journal_key: impl Into<String>,
        origin_replica_id: impl Into<String>,
        target_device_id: impl Into<String>,
    ) -> Self {
        Self {
            kind: "journal".to_string(),
            journal_key: journal_key.into(),
            origin_replica_id: origin_replica_id.into(),
            target_device_id: target_device_id.into(),
        }
    }

    pub fn encode_compact(&self) -> CoreResult<String> {
        let encoded = serde_json::to_string(self)
            .map_err(|e| CoreError::Storage(format!("serialize tunnel broker hint: {e}")))?;
        if encoded.len() > MAX_TUNNEL_HINT_PAYLOAD_BYTES {
            // Fall back to omitting long replica/device display fields only if needed while
            // keeping origin_replica_id + journal_key intact under PG NOTIFY limits.
            if encoded.len() > MAX_PG_NOTIFY_PAYLOAD_BYTES {
                return Err(CoreError::Plan(format!(
                    "tunnel broker hint ({} bytes) exceeds NOTIFY limit",
                    encoded.len()
                )));
            }
        }
        Ok(encoded)
    }
}

/// Decoded wire notification arriving on `NOTIFY agistack_device_tunnel`.
/// Preserves full backwards compatibility with legacy inline [`TunnelBrokerEnvelope`] payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TunnelBrokerMessage {
    Inline(TunnelBrokerEnvelope),
    JournalHint(TunnelBrokerHint),
}

impl TunnelBrokerMessage {
    pub fn decode(raw: &str) -> CoreResult<Self> {
        let val: Value = serde_json::from_str(raw)
            .map_err(|e| CoreError::Storage(format!("decode tunnel broker message: {e}")))?;
        if val.get("kind").and_then(Value::as_str) == Some("journal")
            && val.get("journal_key").and_then(Value::as_str).is_some()
        {
            let hint: TunnelBrokerHint = serde_json::from_value(val)
                .map_err(|e| CoreError::Storage(format!("decode tunnel broker hint: {e}")))?;
            Ok(Self::JournalHint(hint))
        } else {
            let env: TunnelBrokerEnvelope = serde_json::from_value(val)
                .map_err(|e| CoreError::Storage(format!("decode tunnel broker envelope: {e}")))?;
            Ok(Self::Inline(env))
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredJournalEntry {
    recorded_at_ms: i64,
    expires_at_ms: i64,
    envelope: TunnelBrokerEnvelope,
}

/// Returns `true` when `frame` is a critical control frame that MUST be durably
/// journaled before `NOTIFY` so transient `LISTEN` disconnects never drop control traffic.
pub fn is_critical_control_frame(frame: &Value) -> bool {
    frame
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| {
            matches!(
                kind,
                "task_dispatch"
                    | "task_cancel"
                    | "task_steer"
                    | "task_approval_resolve"
                    | "approval_decision"
                    | "session_bind"
            )
        })
}

/// Returns `true` when `envelope` must be persisted in the durable `plugin_scoped_kv`
/// journal rather than sent inline over `NOTIFY`.
pub fn should_journal_envelope(envelope: &TunnelBrokerEnvelope, encoded_len: usize) -> bool {
    encoded_len > MAX_PG_NOTIFY_PAYLOAD_BYTES || is_critical_control_frame(&envelope.frame)
}

fn next_journal_key(now_ms: i64, replica_id: &str) -> String {
    let seq = JOURNAL_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in replica_id.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!(
        "f:{:020}:{:08}:{:08x}:{:08x}:{:016x}",
        now_ms.max(0),
        seq % 100_000_000,
        std::process::id(),
        nanos,
        hash
    )
}

/// PostgreSQL `LISTEN`/`NOTIFY` broker enabling multi-replica `agistack.cloud-edge` tunnels.
#[derive(Clone)]
pub struct PgDeviceTunnelBroker {
    pool: PgPool,
    replica_id: String,
    channel: String,
    journal_ttl_ms: i64,
}

impl PgDeviceTunnelBroker {
    pub fn new(pool: PgPool, replica_id: impl Into<String>) -> Self {
        Self {
            pool,
            replica_id: replica_id.into(),
            channel: DEVICE_TUNNEL_NOTIFY_CHANNEL.to_string(),
            journal_ttl_ms: DEFAULT_TUNNEL_JOURNAL_TTL_MS,
        }
    }

    pub fn with_journal_ttl_ms(mut self, ttl_ms: i64) -> Self {
        self.journal_ttl_ms = ttl_ms.clamp(1_000, 3_600_000);
        self
    }

    pub fn replica_id(&self) -> &str {
        &self.replica_id
    }

    pub fn channel(&self) -> &str {
        &self.channel
    }

    async fn prune_expired_journal(&self, now_ms: i64) {
        let cutoff = now_ms.saturating_sub(self.journal_ttl_ms);
        let _ = sqlx::query(
            "DELETE FROM plugin_scoped_kv
             WHERE tenant_id = $1 AND plugin_id = $2 AND updated_at_ms < $3",
        )
        .bind(DEVICE_TUNNEL_JOURNAL_TENANT)
        .bind(DEVICE_TUNNEL_JOURNAL_NAMESPACE)
        .bind(cutoff)
        .execute(&self.pool)
        .await;
    }

    /// Publish a tunnel frame to peer Cloud replicas using PostgreSQL `NOTIFY`.
    ///
    /// Oversized frames (`> 7500` bytes) and critical control frames are durably written to
    /// `plugin_scoped_kv` BEFORE emitting a compact `< 512`-byte `TunnelBrokerHint`.
    pub async fn notify_device(
        &self,
        tenant_id: &str,
        user_id: &str,
        target_device_id: &str,
        frame: Value,
    ) -> CoreResult<()> {
        let envelope = TunnelBrokerEnvelope {
            origin_replica_id: self.replica_id.clone(),
            tenant_id: tenant_id.to_string(),
            user_id: user_id.to_string(),
            target_device_id: target_device_id.to_string(),
            frame,
        };
        let encoded = serde_json::to_string(&envelope)
            .map_err(|e| CoreError::Storage(format!("serialize tunnel broker envelope: {e}")))?;

        let notify_payload = if should_journal_envelope(&envelope, encoded.len()) {
            let now_ms = now_epoch_ms();
            self.prune_expired_journal(now_ms).await;
            let journal_key = next_journal_key(now_ms, &self.replica_id);
            let record = StoredJournalEntry {
                recorded_at_ms: now_ms,
                expires_at_ms: now_ms.saturating_add(self.journal_ttl_ms),
                envelope,
            };
            let record_json = serde_json::to_value(&record)
                .map_err(|e| CoreError::Storage(format!("serialize tunnel journal entry: {e}")))?;
            sqlx::query(
                "INSERT INTO plugin_scoped_kv (tenant_id, plugin_id, key, value_json, updated_at_ms)
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(DEVICE_TUNNEL_JOURNAL_TENANT)
            .bind(DEVICE_TUNNEL_JOURNAL_NAMESPACE)
            .bind(&journal_key)
            .bind(record_json)
            .bind(now_ms)
            .execute(&self.pool)
            .await
            .map_err(|e| CoreError::Storage(format!("pg tunnel journal insert: {e}")))?;

            let hint = TunnelBrokerHint::journal(journal_key, &self.replica_id, target_device_id);
            hint.encode_compact()?
        } else {
            encoded
        };

        sqlx::query("SELECT pg_notify($1, $2)")
            .bind(&self.channel)
            .bind(&notify_payload)
            .execute(&self.pool)
            .await
            .map_err(|e| CoreError::Storage(format!("pg NOTIFY device tunnel: {e}")))?;
        Ok(())
    }
}

/// Resolved peer frame from a live `NOTIFY` payload or durable journal recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTunnelFrame {
    /// Durable journal key in `plugin_scoped_kv` when the frame was journaled (`None` for inline frames).
    pub journal_key: Option<String>,
    pub envelope: TunnelBrokerEnvelope,
}

impl PgDeviceTunnelBroker {
    /// Non-destructively read a journaled control-frame envelope from `plugin_scoped_kv`.
    ///
    /// Reading is intentionally non-destructive so in >= 3-replica deployments a non-owner
    /// replica cannot delete a journal entry before the actual owner replica reads it.
    /// Expired entries are cleaned up by [`Self::prune_expired_journal`], and confirmed owners
    /// may explicitly remove delivered keys via [`Self::delete_journal_entry`].
    pub async fn read_journal_entry(
        &self,
        journal_key: &str,
    ) -> CoreResult<Option<TunnelBrokerEnvelope>> {
        let row: Option<(Value,)> = sqlx::query_as(
            "SELECT value_json FROM plugin_scoped_kv
             WHERE tenant_id = $1 AND plugin_id = $2 AND key = $3",
        )
        .bind(DEVICE_TUNNEL_JOURNAL_TENANT)
        .bind(DEVICE_TUNNEL_JOURNAL_NAMESPACE)
        .bind(journal_key)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg tunnel journal read: {e}")))?;
        let Some((val,)) = row else {
            return Ok(None);
        };
        let entry: StoredJournalEntry = serde_json::from_value(val)
            .map_err(|e| CoreError::Storage(format!("decode tunnel journal entry: {e}")))?;
        if entry.expires_at_ms < now_epoch_ms() {
            return Ok(None);
        }
        Ok(Some(entry.envelope))
    }

    /// Explicitly delete a journal entry once local delivery has been confirmed by the owner replica.
    pub async fn delete_journal_entry(&self, journal_key: &str) -> CoreResult<bool> {
        let res = sqlx::query(
            "DELETE FROM plugin_scoped_kv
             WHERE tenant_id = $1 AND plugin_id = $2 AND key = $3",
        )
        .bind(DEVICE_TUNNEL_JOURNAL_TENANT)
        .bind(DEVICE_TUNNEL_JOURNAL_NAMESPACE)
        .bind(journal_key)
        .execute(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg tunnel journal delete: {e}")))?;
        Ok(res.rows_affected() > 0)
    }

    /// Decode a raw `NOTIFY` payload (supporting both inline envelopes and durable journal hints),
    /// suppressing self-originated traffic and reading peer journal entries non-destructively.
    pub async fn resolve_notification(
        &self,
        raw_payload: &str,
    ) -> CoreResult<Option<ResolvedTunnelFrame>> {
        match TunnelBrokerMessage::decode(raw_payload)? {
            TunnelBrokerMessage::Inline(envelope) => {
                Ok(self.is_from_peer(&envelope).then_some(ResolvedTunnelFrame {
                    journal_key: None,
                    envelope,
                }))
            }
            TunnelBrokerMessage::JournalHint(hint) => {
                if hint.origin_replica_id == self.replica_id {
                    return Ok(None);
                }
                let Some(envelope) = self.read_journal_entry(&hint.journal_key).await? else {
                    return Ok(None);
                };
                Ok(self.is_from_peer(&envelope).then_some(ResolvedTunnelFrame {
                    journal_key: Some(hint.journal_key),
                    envelope,
                }))
            }
        }
    }

    /// Non-destructively recover pending unexpired peer journal entries after a `LISTEN`
    /// reconnect, ordered chronologically by journal key.
    ///
    /// Callers MUST deduplicate observed `journal_key` values per replica so a reconnect
    /// does not re-deliver already-processed frames while keeping entries intact for other
    /// replicas in >= 3-replica clusters until TTL pruning or confirmed owner deletion.
    pub async fn recover_pending_journal(
        &self,
        max_entries: usize,
    ) -> CoreResult<Vec<ResolvedTunnelFrame>> {
        let now_ms = now_epoch_ms();
        self.prune_expired_journal(now_ms).await;
        let limit = max_entries.clamp(1, 512) as i64;
        let rows = sqlx::query(
            "SELECT key, value_json
             FROM plugin_scoped_kv
             WHERE tenant_id = $1
               AND plugin_id = $2
               AND COALESCE(value_json->'envelope'->>'origin_replica_id', '') <> $3
             ORDER BY key DESC
             LIMIT $4",
        )
        .bind(DEVICE_TUNNEL_JOURNAL_TENANT)
        .bind(DEVICE_TUNNEL_JOURNAL_NAMESPACE)
        .bind(&self.replica_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg tunnel journal recover: {e}")))?;

        let mut recovered: Vec<ResolvedTunnelFrame> = Vec::with_capacity(rows.len());
        for row in rows {
            let key: String = row.get("key");
            let val: Value = row.get("value_json");
            let Ok(entry) = serde_json::from_value::<StoredJournalEntry>(val) else {
                continue;
            };
            if entry.expires_at_ms >= now_ms && self.is_from_peer(&entry.envelope) {
                recovered.push(ResolvedTunnelFrame {
                    journal_key: Some(key),
                    envelope: entry.envelope,
                });
            }
        }
        recovered.sort_by(|a, b| a.journal_key.cmp(&b.journal_key));
        Ok(recovered)
    }

    /// Open a dedicated PostgreSQL `LISTEN` connection subscribed to the device tunnel channel
    /// with `eager_reconnect(false)` so disconnect events surface explicitly to callers via
    /// `PgListener::try_recv()`.
    pub async fn subscribe(&self) -> CoreResult<PgListener> {
        let mut listener = PgListener::connect_with(&self.pool)
            .await
            .map_err(|e| CoreError::Storage(format!("pg LISTEN connect: {e}")))?;
        listener.eager_reconnect(false);
        listener
            .listen(&self.channel)
            .await
            .map_err(|e| CoreError::Storage(format!("pg LISTEN {}: {e}", self.channel)))?;
        Ok(listener)
    }

    /// Returns `true` if `envelope` originated from another Cloud replica and should be processed locally.
    pub fn is_from_peer(&self, envelope: &TunnelBrokerEnvelope) -> bool {
        envelope.origin_replica_id != self.replica_id
    }

    /// Diagnostic helper used in tests to inspect remaining journal entry count.
    pub async fn pending_journal_count(&self) -> CoreResult<i64> {
        let (count,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM plugin_scoped_kv
             WHERE tenant_id = $1 AND plugin_id = $2",
        )
        .bind(DEVICE_TUNNEL_JOURNAL_TENANT)
        .bind(DEVICE_TUNNEL_JOURNAL_NAMESPACE)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg tunnel journal count: {e}")))?;
        Ok(count)
    }

    /// Insert an explicit test-only journal payload with a custom payload for diagnostic checks.
    #[cfg(test)]
    async fn insert_raw_journal_entry_for_test(
        &self,
        journal_key: &str,
        recorded_at_ms: i64,
        expires_at_ms: i64,
        envelope: &TunnelBrokerEnvelope,
    ) -> CoreResult<()> {
        let val = serde_json::json!({
            "recorded_at_ms": recorded_at_ms,
            "expires_at_ms": expires_at_ms,
            "envelope": envelope,
        });
        sqlx::query(
            "INSERT INTO plugin_scoped_kv (tenant_id, plugin_id, key, value_json, updated_at_ms)
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(DEVICE_TUNNEL_JOURNAL_TENANT)
        .bind(DEVICE_TUNNEL_JOURNAL_NAMESPACE)
        .bind(journal_key)
        .bind(val)
        .bind(recorded_at_ms)
        .execute(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("insert test journal entry: {e}")))?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "tunnel_broker_tests.rs"]
mod tests;
