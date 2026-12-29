use super::*;
use agistack_core::{SessionEventEnvelope, SessionEventPayload};
use serde_json::json;

fn event(session_id: &str) -> HarnessEvent {
    HarnessEvent::SessionEvent {
        session_id: session_id.into(),
        tenant_id: None,
        event: SessionEventEnvelope {
            seq: 1,
            timestamp_ms: 0,
            ignorable: false,
            surface_op: None,
            source_event_seqs: Vec::new(),
            generation_digest: String::new(),
            payload: SessionEventPayload::TurnStart { turn: 1 },
        },
    }
}

fn activity() -> (
    broadcast::Sender<HarnessEvent>,
    watch::Sender<u64>,
    Activity,
) {
    let (tx, events) = broadcast::channel(8);
    let (wtx, waiters) = watch::channel(0);
    (tx, wtx, Activity { events, waiters })
}

#[test]
fn wait_budget_is_optional_and_capped() {
    assert_eq!(wait_budget(&json!({})), None);
    assert_eq!(wait_budget(&json!({"wait_ms": 0})), None);
    assert_eq!(wait_budget(&json!({"wait_ms": "10"})), None);
    assert_eq!(
        wait_budget(&json!({"wait_ms": 250})),
        Some(Duration::from_millis(250))
    );
    assert_eq!(
        wait_budget(&json!({"wait_ms": u64::MAX})),
        Some(Duration::from_millis(MAX_WAIT_MS))
    );
}

#[test]
fn idle_only_when_nothing_is_new() {
    assert!(is_idle::<u8, u8>(&[], &[]));
    assert!(!is_idle::<u8, u8>(&[1], &[]));
    assert!(!is_idle::<u8, u8>(&[], &[1]));
}

#[tokio::test]
async fn appended_session_event_wakes_early() {
    let (tx, _w, mut act) = activity();
    let deadline = Instant::now() + Duration::from_secs(10);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(5)).await;
        let _ = tx.send(event("other"));
        let _ = tx.send(event("s1"));
        // Keep the sender alive until the waiter has observed the event.
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let start = Instant::now();
    assert!(act.wait("s1", deadline).await);
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn approval_waiter_change_wakes_early() {
    let (_tx, wtx, mut act) = activity();
    let deadline = Instant::now() + Duration::from_secs(10);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(5)).await;
        wtx.send_modify(|v| *v += 1);
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let start = Instant::now();
    assert!(act.wait("s1", deadline).await);
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn other_sessions_do_not_wake_and_deadline_returns_false() {
    let (tx, _w, mut act) = activity();
    let deadline = Instant::now() + Duration::from_millis(50);
    let _ = tx.send(event("other"));
    assert!(!act.wait("s1", deadline).await);
    assert!(Instant::now() >= deadline);
}

#[tokio::test]
async fn lagged_receiver_wakes_so_the_caller_re_reads() {
    let (tx, events) = broadcast::channel(1);
    let (_wtx, waiters) = watch::channel(0);
    let mut act = Activity { events, waiters };
    for _ in 0..3 {
        let _ = tx.send(event("other"));
    }
    assert!(
        act.wait("s1", Instant::now() + Duration::from_secs(5))
            .await
    );
}
