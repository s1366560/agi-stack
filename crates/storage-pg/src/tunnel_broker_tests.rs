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

async fn pg16_tunnel_test_guard() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL pointing to PostgreSQL 16"]
async fn pg16_tunnel_broker_journals_oversized_frames_delivers_hint_and_recovers_on_reconnect() {
    use std::time::Duration;

    let _guard = pg16_tunnel_test_guard().await;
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

    let notif = tokio::time::timeout(Duration::from_secs(5), listener_b.try_recv())
        .await
        .expect("notify timeout")
        .expect("notify ok")
        .expect("listener connected");
    assert!(
        notif.payload().len() < MAX_TUNNEL_HINT_PAYLOAD_BYTES,
        "NOTIFY hint must stay < 512 bytes, got {}",
        notif.payload().len()
    );
    // Self-echo suppression on Replica A ignores its own hint without touching the journal.
    assert!(broker_a
        .resolve_notification(notif.payload())
        .await
        .expect("resolve a")
        .is_none());
    // Replica B resolves the full > 16 KiB envelope non-destructively, then deletes on confirmed delivery.
    let resolved = broker_b
        .resolve_notification(notif.payload())
        .await
        .expect("resolve b")
        .expect("expected peer envelope");
    assert_eq!(resolved.envelope.origin_replica_id, "replica-a");
    assert_eq!(resolved.envelope.target_device_id, "dev-1");
    assert_eq!(resolved.envelope.frame, dispatch_frame);
    let jkey = resolved
        .journal_key
        .expect("oversized frame has journal_key");
    assert_eq!(broker_b.pending_journal_count().await.unwrap(), 1);
    assert!(broker_b.delete_journal_entry(&jkey).await.unwrap());
    assert_eq!(broker_b.pending_journal_count().await.unwrap(), 0);

    // 2. Reconnect recovery: drop Replica B listener, publish a critical control frame +
    //    an expired entry while disconnected, then verify recover_pending_journal prunes the
    //    expired row, returns ONLY the unexpired peer frame non-destructively, and allows
    //    explicit owner deletion.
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
    assert_eq!(recovered[0].envelope.frame, cancel_frame);
    // Expired entry was pruned while unexpired entry remains until TTL or owner ack.
    assert_eq!(broker_b.pending_journal_count().await.unwrap(), 1);
    let rec_key = recovered[0].journal_key.as_deref().expect("recovered key");
    assert!(broker_b.delete_journal_entry(rec_key).await.unwrap());
    assert_eq!(broker_b.pending_journal_count().await.unwrap(), 0);

    // 3. Small non-critical frame stays inline for backwards compatibility.
    let mut listener_b2 = broker_b.subscribe().await.expect("resubscribe b");
    let hb_frame = json!({ "type": "heartbeat_ack", "ts_ms": 12345 });
    broker_a
        .notify_device("t1", "u1", "dev-1", hb_frame.clone())
        .await
        .expect("notify small inline");
    let notif2 = tokio::time::timeout(Duration::from_secs(5), listener_b2.try_recv())
        .await
        .expect("notify2 timeout")
        .expect("notify2 ok")
        .expect("listener2 connected");
    assert!(matches!(
        TunnelBrokerMessage::decode(notif2.payload()).unwrap(),
        TunnelBrokerMessage::Inline(_)
    ));
    let resolved2 = broker_b
        .resolve_notification(notif2.payload())
        .await
        .expect("resolve inline")
        .expect("peer inline");
    assert!(resolved2.journal_key.is_none());
    assert_eq!(resolved2.envelope.frame, hb_frame);
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL pointing to PostgreSQL 16"]
async fn pg16_tunnel_broker_three_replicas_non_owner_never_steals_journal_frame() {
    use std::time::Duration;

    let _guard = pg16_tunnel_test_guard().await;
    let Ok(url) = std::env::var("TEST_DATABASE_URL").or_else(|_| std::env::var("DATABASE_URL"))
    else {
        return;
    };
    let store = crate::PgStore::connect(&url, 6).await.expect("connect pg");
    store.migrate().await.expect("migrate pg");
    let _ = sqlx::query("DELETE FROM plugin_scoped_kv WHERE tenant_id = $1 AND plugin_id = $2")
        .bind(DEVICE_TUNNEL_JOURNAL_TENANT)
        .bind(DEVICE_TUNNEL_JOURNAL_NAMESPACE)
        .execute(store.pool())
        .await;

    let broker_a = PgDeviceTunnelBroker::new(store.pool().clone(), "replica-a");
    let broker_b = PgDeviceTunnelBroker::new(store.pool().clone(), "replica-b");
    let broker_c = PgDeviceTunnelBroker::new(store.pool().clone(), "replica-c");

    let mut listener_b = broker_b.subscribe().await.expect("subscribe b");
    let mut listener_c = broker_c.subscribe().await.expect("subscribe c");

    let payload = "X".repeat(20 * 1024);
    let dispatch_frame = json!({
        "type": "task_dispatch",
        "task_id": "ctask-3replica-1",
        "prompt": payload,
    });
    broker_a
        .notify_device("t1", "u1", "dev-1", dispatch_frame.clone())
        .await
        .expect("publish >16KiB frame from replica-a");

    // Non-owner Replica C receives NOTIFY, resolves it, AND runs reconnect recovery FIRST.
    let notif_c = tokio::time::timeout(Duration::from_secs(5), listener_c.try_recv())
        .await
        .expect("notify c timeout")
        .expect("notify c ok")
        .expect("listener c connected");
    let resolved_c = broker_c
        .resolve_notification(notif_c.payload())
        .await
        .expect("resolve c")
        .expect("c reads frame non-destructively");
    assert_eq!(resolved_c.envelope.frame, dispatch_frame);
    let recovered_c = broker_c
        .recover_pending_journal(32)
        .await
        .expect("recover c");
    assert_eq!(recovered_c.len(), 1);

    // Owner Replica B MUST STILL receive the complete >16KiB frame without stealing/loss!
    let notif_b = tokio::time::timeout(Duration::from_secs(5), listener_b.try_recv())
        .await
        .expect("notify b timeout")
        .expect("notify b ok")
        .expect("listener b connected");
    let resolved_b = broker_b
        .resolve_notification(notif_b.payload())
        .await
        .expect("resolve b")
        .expect(
            "owner replica-b MUST still read full journal frame after replica-c read+recovered",
        );
    assert_eq!(resolved_b.envelope.origin_replica_id, "replica-a");
    assert_eq!(resolved_b.envelope.target_device_id, "dev-1");
    assert_eq!(resolved_b.envelope.frame, dispatch_frame);

    let key = resolved_b.journal_key.expect("journal key present");
    assert!(broker_b.delete_journal_entry(&key).await.unwrap());
    assert_eq!(broker_b.pending_journal_count().await.unwrap(), 0);
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL pointing to PostgreSQL 16"]
async fn pg16_tunnel_broker_recover_pending_journal_returns_newest_entries_in_ascending_order() {
    let _guard = pg16_tunnel_test_guard().await;
    let Ok(url) = std::env::var("TEST_DATABASE_URL").or_else(|_| std::env::var("DATABASE_URL"))
    else {
        return;
    };
    let store = crate::PgStore::connect(&url, 4).await.expect("connect pg");
    store.migrate().await.expect("migrate pg");
    let _ = sqlx::query("DELETE FROM plugin_scoped_kv WHERE tenant_id = $1 AND plugin_id = $2")
        .bind(DEVICE_TUNNEL_JOURNAL_TENANT)
        .bind(DEVICE_TUNNEL_JOURNAL_NAMESPACE)
        .execute(store.pool())
        .await;

    let broker_a = PgDeviceTunnelBroker::new(store.pool().clone(), "replica-a");
    let broker_b = PgDeviceTunnelBroker::new(store.pool().clone(), "replica-b");

    // Publish 5 unexpired peer critical control frames so non-destructive retention keeps all 5.
    for idx in 1..=5 {
        broker_a
            .notify_device(
                "t1",
                "u1",
                "dev-1",
                json!({ "type": "task_cancel", "task_id": format!("ctask-seq-{idx}") }),
            )
            .await
            .expect("publish peer frame");
    }
    assert_eq!(broker_b.pending_journal_count().await.unwrap(), 5);

    // Bounded recovery (limit = 2) MUST return the 2 NEWEST frames (4 then 5),
    // never starving newly missed frames behind older retained journal rows,
    // while preserving ascending chronological delivery order.
    let recovered = broker_b
        .recover_pending_journal(2)
        .await
        .expect("recover newest 2 frames");
    let task_ids: Vec<&str> = recovered
        .iter()
        .map(|f| f.envelope.frame["task_id"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(
        task_ids,
        vec!["ctask-seq-4", "ctask-seq-5"],
        "recover_pending_journal(2) must return the 2 newest frames in ascending chronological order"
    );
    assert!(
        recovered[0].journal_key < recovered[1].journal_key,
        "recovered frames must be sorted ascending by journal_key"
    );
}
