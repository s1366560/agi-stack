use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use agistack_adapters_mem::InMemorySessionPersistence;
use agistack_core::agent::loop_driver::{ModelStepOutput, SurfaceModelPort};
use agistack_core::agent::session::{
    ContentBlock, EpochHeader, MessageSource, SessionEventEnvelope, SessionEventPayload,
    SessionHeader, SessionLog, SessionPersistencePort, StopReason, SurfaceOp, ToolErrorInfo,
    TurnEndReason,
};
use agistack_core::agent::session_lease::{SessionLeasePort, SessionLeaseToken};
use agistack_core::ports::CoreResult;
use agistack_core::DerivedModelMessage;
use async_trait::async_trait;

use crate::runtime::durable_hitl::ParkedAskUserReply;
use crate::runtime::{HarnessConfig, HarnessRuntime, InputFence};

struct CountingModel(Arc<AtomicUsize>);

#[async_trait]
impl SurfaceModelPort for CountingModel {
    async fn generate_step(
        &self,
        _h: &EpochHeader,
        _messages: &[DerivedModelMessage],
    ) -> CoreResult<ModelStepOutput> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ModelStepOutput {
            content: vec![ContentBlock::Text {
                text: "duplicate-continuation".into(),
            }],
            tool_calls: vec![],
            stream: vec![],
            usage: None,
            stop_reason: Some(StopReason::EndTurn),
            resolved_route: None,
        })
    }
}

/// Simulates a second cloud replica acquiring the distributed session write lease
/// ONLY AFTER a peer replica has already answered and committed the parked `ask_user`.
struct PeerCommitBeforeLeaseGrant {
    store: Arc<InMemorySessionPersistence>,
    call_id: String,
    peer_committed: AtomicBool,
}

#[async_trait]
impl SessionLeasePort for PeerCommitBeforeLeaseGrant {
    async fn acquire_session_lease(
        &self,
        session_id: &str,
        _expected_tenant: Option<&str>,
        owner: &str,
        now_ms: i64,
        ttl_ms: i64,
    ) -> CoreResult<Option<SessionLeaseToken>> {
        if !self.peer_committed.swap(true, Ordering::SeqCst) {
            let existing = self.store.load_events(session_id).await?;
            let existing_len = existing.len();
            let mut log = SessionLog::from_events(session_id, existing, 0)?;
            let ts = u64::try_from(now_ms.max(0)).unwrap_or(0);
            log.append(
                SessionEventPayload::UserMessage {
                    message_id: "op-peer-answer".into(),
                    content: vec![ContentBlock::Text {
                        text: "[Human Answer] Peer answered first".into(),
                    }],
                    source: MessageSource::injected(format!(
                        "hitl_resolution|answer|{}|ask_user",
                        self.call_id
                    )),
                },
                ts,
                Some(SurfaceOp::Append),
                vec![],
                "harness-v2",
                false,
            )?;
            log.append(
                SessionEventPayload::TurnStart { turn: 2 },
                ts + 1,
                None,
                vec![],
                "harness-v2",
                false,
            )?;
            log.append(
                SessionEventPayload::TurnEnd {
                    turn: 2,
                    reason: TurnEndReason::Completed,
                },
                ts + 2,
                None,
                vec![],
                "harness-v2",
                false,
            )?;
            self.store
                .append_events(session_id, &log.events()[existing_len..])
                .await?;
        }
        Ok(Some(SessionLeaseToken {
            session_id: session_id.to_string(),
            owner: owner.to_string(),
            epoch: 2,
            expires_at_ms: now_ms + ttl_ms,
        }))
    }

    async fn renew_session_lease(
        &self,
        session_id: &str,
        _expected_tenant: Option<&str>,
        owner: &str,
        epoch: i64,
        now_ms: i64,
        ttl_ms: i64,
    ) -> CoreResult<Option<SessionLeaseToken>> {
        Ok(Some(SessionLeaseToken {
            session_id: session_id.to_string(),
            owner: owner.to_string(),
            epoch,
            expires_at_ms: now_ms + ttl_ms,
        }))
    }

    async fn release_session_lease(
        &self,
        _session_id: &str,
        _expected_tenant: Option<&str>,
        _owner: &str,
        _epoch: i64,
    ) -> CoreResult<bool> {
        Ok(true)
    }

    async fn append_events_with_lease(
        &self,
        session_id: &str,
        _expected_tenant: Option<&str>,
        _lease: &SessionLeaseToken,
        _now_ms: i64,
        events: &[SessionEventEnvelope],
    ) -> CoreResult<()> {
        self.store.append_events(session_id, events).await
    }
}

#[tokio::test]
async fn parked_ask_user_revalidates_under_distributed_write_lease_against_peer_commit() {
    let store = Arc::new(InMemorySessionPersistence::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let lease = Arc::new(PeerCommitBeforeLeaseGrant {
        store: Arc::clone(&store),
        call_id: "ask-peer-race".into(),
        peer_committed: AtomicBool::new(false),
    });

    let rt = HarnessRuntime::new(
        HarnessConfig::default(),
        Arc::clone(&store) as Arc<dyn SessionPersistencePort>,
        Arc::new(CountingModel(Arc::clone(&calls))),
    )
    .with_session_leases(lease)
    .into_arc();

    let sid = "s-peer-race";
    let created_ms = 1_700_000_000_000u64;
    let approval_ts = chrono::Utc::now().timestamp_millis().max(1_700_000_000_001) as u64;
    store
        .write_header(&SessionHeader {
            session_id: sid.into(),
            tenant_id: "tenant-a".into(),
            format_version: 3,
            parent_session_id: None,
            inherited_event_count: 0,
            agent_preset: None,
            title: None,
            workspace_root: None,
            workspace_binding: None,
            visibility: Default::default(),
            pinned: false,
            archived: false,
            created_at_ms: created_ms,
            updated_at_ms: created_ms,
        })
        .await
        .unwrap();

    let mut log = SessionLog::new(sid);
    log.append(
        SessionEventPayload::TurnStart { turn: 1 },
        approval_ts - 2,
        None,
        vec![],
        "harness-v2",
        false,
    )
    .unwrap();
    log.append(
        SessionEventPayload::ToolCall {
            turn: 1,
            step: 1,
            call_id: "ask-peer-race".into(),
            name: "ask_user".into(),
            raw_arguments: r#"{"question":"Pick one","options":["A","B"]}"#.into(),
        },
        approval_ts - 1,
        None,
        vec![],
        "harness-v2",
        false,
    )
    .unwrap();
    log.append(
        SessionEventPayload::ToolResult {
            turn: 1,
            step: 1,
            call_id: "ask-peer-race".into(),
            is_error: true,
            content: vec![ContentBlock::Text {
                text: "Pick one".into(),
            }],
            error: Some(ToolErrorInfo {
                effect: None,
                name: "ask_user".into(),
                code: "AWAITING_HUMAN".into(),
                reason: Some("Pick one".into()),
            }),
            meta: None,
        },
        approval_ts,
        Some(SurfaceOp::Append),
        vec![],
        "harness-v2",
        false,
    )
    .unwrap();
    log.append(
        SessionEventPayload::TurnEnd {
            turn: 1,
            reason: TurnEndReason::AwaitingHuman,
        },
        approval_ts + 1,
        None,
        vec![],
        "harness-v2",
        false,
    )
    .unwrap();
    store.append_events(sid, log.events()).await.unwrap();

    // Hydrate pending approval locally on Replica B just like GET /approvals does.
    let pending = rt.list_pending_approvals_durable(sid).await;
    assert_eq!(pending.len(), 1);
    let expected_ms = pending[0].created_at_ms;

    // Replica B attempts to resume with a distinct operation ID while Peer Replica A
    // commits its answer before Replica B acquires the distributed write lease.
    let ok = || true;
    let res = rt
        .resume_parked_ask_user_for_tenant(
            ParkedAskUserReply {
                session_id: sid,
                expected_tenant: "tenant-a",
                call_id: "ask-peer-race",
                expected_turn: 1,
                expected_approval_ms: expected_ms,
                text: "B's late answer",
                preset_id: None,
            },
            InputFence {
                operation_attempt: Some("att-replica-b"),
                admission: None,
                message_id: "op-replica-b",
                session_created_at_ms: created_ms,
                sender: None,
                authorized: &ok,
                answer_only: false,
                follow_up: None,
            },
        )
        .await
        .expect("stale parked answer must return Ok(None), not storage error");

    assert!(
        res.is_none(),
        "second replica must reject already-answered parked prompt under write lease"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "second replica must NOT invoke model after peer already committed answer"
    );
}
