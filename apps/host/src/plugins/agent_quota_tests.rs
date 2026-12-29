//! A denied turn must not append a prompt or turn an idempotent retry into another dispatch.
use super::*;
use agistack_harness::runtime::{TurnQuotaLease, TurnQuotaPort, TurnQuotaRejection};
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
struct NoSlots(AtomicUsize);

#[async_trait::async_trait]
impl TurnQuotaPort for NoSlots {
    async fn reserve_turn(
        &self,
        tenant: &str,
        _: &str,
        _: &str,
        _: i64,
    ) -> Result<TurnQuotaLease, TurnQuotaRejection> {
        assert_eq!(tenant, "tenant-a");
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(TurnQuotaRejection::QuotaExceeded {
            message: "private ledger detail".into(),
            limit: 0,
        })
    }

    async fn renew_turn_reservation(
        &self,
        _: &str,
        _: &str,
        _: i64,
    ) -> Result<TurnQuotaLease, TurnQuotaRejection> {
        unreachable!("a rejected turn has no active lease")
    }

    async fn release_turn_reservation(&self, _: &str) {
        unreachable!("a rejected turn has no active lease")
    }
}

#[tokio::test]
async fn concurrent_turn_limit_returns_429_before_input_and_replays_the_denial() {
    let dir = tempfile::tempdir().unwrap();
    let quota = Arc::new(NoSlots::default());
    let (kernel, _pm, rt, sqlite, _) = boot_stack(
        dir.path(),
        &dir.path().join("quota.db"),
        Arc::new(LocalEchoModel),
        false,
        "cloud",
        Some(quota.clone()),
    )
    .await;
    kernel.attach_journal_port(Arc::new(sqlite.journal()));
    kernel.attach_identity_port(Arc::new(Members));
    let p = make_principal("tenant-a", "member");
    let legacy = call_route(
        &kernel,
        AGENT_RUNTIME_PLUGIN_ID,
        "POST",
        "/sessions/demo/messages",
        Default::default(),
        p.clone(),
        Some(json!({"message":"hello"})),
    )
    .await;
    let first = submit(&kernel, &p, "hello").await;
    let replay = submit(&kernel, &p, "hello").await;
    assert_eq!((legacy.0, first.0, replay.0), (429, 429, 429));
    for (_, body) in [&legacy, &first, &replay] {
        assert_eq!(body["error"], "QUOTA_EXCEEDED");
        assert_eq!(body["failure"]["code"], "QUOTA_EXCEEDED");
        assert_eq!(body["failure"]["domain"], "permission");
        assert_eq!(body["failure"]["effect"], "none");
        assert!(!body.to_string().contains("private ledger detail"));
    }
    assert_eq!(quota.0.load(Ordering::SeqCst), 2);
    assert_eq!(first, replay);
    let (status, receipt) = lookup(&kernel, &p).await;
    assert_eq!(status, 200);
    assert_eq!(receipt["status"], "failed");
    assert_eq!(receipt["failure"], first.1["failure"]);
    assert_eq!(receipt["failure"]["operation_id"], "op123");
    assert!(receipt["message_id"].is_null());
    let rejection = kernel
        .events()
        .request(EventEnvelope::new(
            TOPIC_AGENT_CMD_SEND,
            "host.ws",
            &p,
            json!({"session_id":"demo","operation_id":"op123","message":"hello"}),
        ))
        .await
        .unwrap_err();
    assert!(matches!(rejection, RuntimeError::Other(code) if code == "QUOTA_EXCEEDED"));
    assert_eq!(quota.0.load(Ordering::SeqCst), 2);
    assert_eq!(rt.snapshot("demo").await.unwrap().current_turn, 0);
    assert!(!rt
        .load_session("demo")
        .await
        .unwrap()
        .iter_events()
        .any(|event| matches!(event.payload, SessionEventPayload::UserMessage { .. })));
    kernel.dispose().await;
}
