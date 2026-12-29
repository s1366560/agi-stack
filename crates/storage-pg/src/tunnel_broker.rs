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

    /// Atomically read and delete a journaled control-frame envelope from `plugin_scoped_kv`.
    /// Returns `Ok(None)` if the entry was already consumed or has expired.
    pub async fn consume_journal_entry(
        &self,
        journal_key: &str,
    ) -> CoreResult<Option<TunnelBrokerEnvelope>> {
        let row: Option<(Value,)> = sqlx::query_as(
            "DELETE FROM plugin_scoped_kv
             WHERE tenant_id = $1 AND plugin_id = $2 AND key = $3
             RETURNING value_json",
        )
        .bind(DEVICE_TUNNEL_JOURNAL_TENANT)
        .bind(DEVICE_TUNNEL_JOURNAL_NAMESPACE)
        .bind(journal_key)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg tunnel journal consume: {e}")))?;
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

    /// Decode a raw `NOTIFY` payload (supporting both inline envelopes and durable journal hints),
    /// suppressing self-originated traffic and consuming peer journal entries atomically.
    pub async fn resolve_notification(
        &self,
        raw_payload: &str,
    ) -> CoreResult<Option<TunnelBrokerEnvelope>> {
        match TunnelBrokerMessage::decode(raw_payload)? {
            TunnelBrokerMessage::Inline(env) => Ok(self.is_from_peer(&env).then_some(env)),
            TunnelBrokerMessage::JournalHint(hint) => {
                if hint.origin_replica_id == self.replica_id {
                    return Ok(None);
                }
                self.consume_journal_entry(&hint.journal_key).await
            }
        }
    }

    /// Recover and atomically consume pending unexpired peer journal entries after a `LISTEN`
    /// reconnect, ordered chronologically by journal key.
    pub async fn recover_pending_journal(
        &self,
        max_entries: usize,
    ) -> CoreResult<Vec<TunnelBrokerEnvelope>> {
        let now_ms = now_epoch_ms();
        self.prune_expired_journal(now_ms).await;
        let limit = max_entries.clamp(1, 512) as i64;
        let rows = sqlx::query(
            "WITH claimed AS (
                 SELECT key
                 FROM plugin_scoped_kv
                 WHERE tenant_id = $1
                   AND plugin_id = $2
                   AND COALESCE(value_json->'envelope'->>'origin_replica_id', '') <> $3
                 ORDER BY key ASC
                 LIMIT $4
                 FOR UPDATE SKIP LOCKED
             )
             DELETE FROM plugin_scoped_kv p
             USING claimed c
             WHERE p.tenant_id = $1 AND p.plugin_id = $2 AND p.key = c.key
             RETURNING p.key, p.value_json",
        )
        .bind(DEVICE_TUNNEL_JOURNAL_TENANT)
        .bind(DEVICE_TUNNEL_JOURNAL_NAMESPACE)
        .bind(&self.replica_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg tunnel journal recover: {e}")))?;

        let mut keyed: Vec<(String, TunnelBrokerEnvelope)> = Vec::with_capacity(rows.len());
        for row in rows {
            let key: String = row.get("key");
            let val: Value = row.get("value_json");
            let Ok(entry) = serde_json::from_value::<StoredJournalEntry>(val) else {
                continue;
            };
            if entry.expires_at_ms >= now_ms && self.is_from_peer(&entry.envelope) {
                keyed.push((key, entry.envelope));
            }
        }
        keyed.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(keyed.into_iter().map(|(_, env)| env).collect())
    }

    /// Open a dedicated PostgreSQL `LISTEN` connection subscribed to the device tunnel channel.
    pub async fn subscribe(&self) -> CoreResult<PgListener> {
        let mut listener = PgListener::connect_with(&self.pool)
            .await
            .map_err(|e| CoreError::Storage(format!("pg LISTEN connect: {e}")))?;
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
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tunnel_broker_envelope_roundtrips_and_enforces_notify_limit() {
        let env = TunnelBrokerEnvelope {
            origin_replica_id: "replica-a".into(),
            tenant_id: "t1".into(),
            user_id: "u1".into(),
            target_device_id: "dev-1".into(),
            frame: json!({ "type": "task_cancel", "task_id": "ctask-1" }),
        };
        let encoded = env.encode_bounded().expect("encode bounded");
        let decoded = TunnelBrokerEnvelope::decode(&encoded).expect("decode");
        assert_eq!(decoded, env);
        assert_eq!(
            TunnelBrokerMessage::decode(&encoded).expect("decode msg"),
            TunnelBrokerMessage::Inline(env.clone())
        );

        let oversized = TunnelBrokerEnvelope {
            frame: json!({ "blob": "x".repeat(MAX_PG_NOTIFY_PAYLOAD_BYTES + 128) }),
            ..env
        };
        assert!(oversized.encode_bounded().is_err());
        assert!(should_journal_envelope(
            &oversized,
            serde_json::to_string(&oversized).unwrap().len()
        ));
    }

    #[test]
    fn tunnel_broker_hint_roundtrips_under_512_bytes_and_classifies_critical_frames() {
        let key = next_journal_key(1_700_000_000_000, "replica-a");
        let hint = TunnelBrokerHint::journal(&key, "replica-a", "dev-01");
        let raw = hint.encode_compact().expect("encode hint");
        assert!(
            raw.len() < MAX_TUNNEL_HINT_PAYLOAD_BYTES,
            "hint payload must stay under 512 bytes, got {}",
            raw.len()
        );
        assert_eq!(
            TunnelBrokerMessage::decode(&raw).expect("decode hint"),
            TunnelBrokerMessage::JournalHint(hint)
        );

        for critical in [
            "task_dispatch",
            "task_cancel",
            "task_steer",
            "task_approval_resolve",
            "approval_decision",
            "session_bind",
        ] {
            assert!(
                is_critical_control_frame(&json!({ "type": critical })),
                "expected {critical} to require durable journaling"
            );
        }
        assert!(!is_critical_control_frame(
            &json!({ "type": "heartbeat", "device_id": "dev-1" })
        ));
    }

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL pointing to PostgreSQL 16"]
    async fn pg16_tunnel_broker_journals_oversized_frames_delivers_hint_and_recovers_on_reconnect()
    {
        use std::time::Duration;

        let Ok(url) = std::env::var("TEST_DATABASE_URL").or_else(|_| std::env::var("DATABASE_URL"))
        else {
            return;
        };
        let store = crate::PgStore::connect(&url, 4).await.expect("connect pg");
        store.migrate().await.expect("migrate pg");
        // Clean any leftover journal entries from prior test runs.
        let _ = sqlx::query("DELETE FROM plugin_scoped_kv WHERE tenant_id = $1 AND plugin_id = $2")
            .bind(DEVICE_TUNNEL_JOURNAL_TENANT)
            .bind(DEVICE_TUNNEL_JOURNAL_NAMESPACE)
            .execute(store.pool())
            .await;

        let broker_a = PgDeviceTunnelBroker::new(store.pool().clone(), "replica-a");
        let broker_b = PgDeviceTunnelBroker::new(store.pool().clone(), "replica-b");

        // 1. Live LISTEN: oversized > 16 KiB task_dispatch frame journals into plugin_scoped_kv
        //    and emits a tiny < 512 byte NOTIFY hint that Replica B consumes cleanly.
        let mut listener_b = broker_b.subscribe().await.expect("subscribe b");
        let big_prompt = "P".repeat(20 * 1024);
        let dispatch_frame = json!({
            "type": "task_dispatch",
            "task_id": "ctask-big-1",
            "idempotency_key": "idem-big-1",
            "prompt": big_prompt,
        });
        broker_a
            .notify_device("t1", "u1", "dev-1", dispatch_frame.clone())
            .await
            .expect("notify oversized frame");

        let notif = tokio::time::timeout(Duration::from_secs(5), listener_b.recv())
            .await
            .expect("notify timeout")
            .expect("notify ok");
        assert!(
            notif.payload().len() < MAX_TUNNEL_HINT_PAYLOAD_BYTES,
            "NOTIFY hint must stay < 512 bytes, got {}",
            notif.payload().len()
        );
        // Self-echo suppression on Replica A ignores its own hint without consuming it.
        assert!(broker_a
            .resolve_notification(notif.payload())
            .await
            .expect("resolve a")
            .is_none());
        // Replica B resolves & consumes the full > 16 KiB envelope.
        let resolved = broker_b
            .resolve_notification(notif.payload())
            .await
            .expect("resolve b")
            .expect("expected peer envelope");
        assert_eq!(resolved.origin_replica_id, "replica-a");
        assert_eq!(resolved.target_device_id, "dev-1");
        assert_eq!(resolved.frame, dispatch_frame);
        assert_eq!(broker_b.pending_journal_count().await.unwrap(), 0);

        // 2. Reconnect recovery: drop Replica B listener, publish a critical control frame +
        //    an expired entry while disconnected, then verify recover_pending_journal returns
        //    ONLY the unexpired peer frame and cleans up the table.
        drop(listener_b);
        let expired_env = TunnelBrokerEnvelope {
            origin_replica_id: "replica-a".into(),
            tenant_id: "t1".into(),
            user_id: "u1".into(),
            target_device_id: "dev-1".into(),
            frame: json!({ "type": "task_cancel", "task_id": "expired" }),
        };
        broker_a
            .insert_raw_journal_entry_for_test(
                "f:00000000000000000001:000001:expired",
                1,
                2,
                &expired_env,
            )
            .await
            .expect("insert expired");

        let cancel_frame = json!({ "type": "task_cancel", "task_id": "ctask-reconnect-2" });
        broker_a
            .notify_device("t1", "u1", "dev-1", cancel_frame.clone())
            .await
            .expect("notify while peer offline");

        let recovered = broker_b
            .recover_pending_journal(32)
            .await
            .expect("recover pending journal");
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].frame, cancel_frame);
        assert_eq!(broker_b.pending_journal_count().await.unwrap(), 0);

        // 3. Small non-critical frame stays inline for backwards compatibility.
        let mut listener_b2 = broker_b.subscribe().await.expect("resubscribe b");
        let hb_frame = json!({ "type": "heartbeat_ack", "ts_ms": 12345 });
        broker_a
            .notify_device("t1", "u1", "dev-1", hb_frame.clone())
            .await
            .expect("notify small inline");
        let notif2 = tokio::time::timeout(Duration::from_secs(5), listener_b2.recv())
            .await
            .expect("notify2 timeout")
            .expect("notify2 ok");
        assert!(matches!(
            TunnelBrokerMessage::decode(notif2.payload()).unwrap(),
            TunnelBrokerMessage::Inline(_)
        ));
        let resolved2 = broker_b
            .resolve_notification(notif2.payload())
            .await
            .expect("resolve inline")
            .expect("peer inline");
        assert_eq!(resolved2.frame, hb_frame);
    }
}
