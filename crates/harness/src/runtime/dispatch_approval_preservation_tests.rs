use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use agistack_adapters_mem::InMemorySessionPersistence;
use agistack_core::agent::loop_driver::{ModelStepOutput, SurfaceModelPort};
use agistack_core::agent::session::{
    ContentBlock, DerivedModelMessage, EpochHeader, InboxTarget, MessageSource, QueuedInput,
    SessionEventEnvelope, SessionEventPayload, SessionHeader, SessionLog, SessionMetaUpdate,
    SessionPersistencePort, StopReason, SurfaceOp, ToolErrorInfo, TurnEndReason,
};
use agistack_core::agent::session_lease::{SessionLeasePort, SessionLeaseToken};
use agistack_core::ports::{CoreError, CoreResult};
use agistack_runtime::{HostEventBus, HostModelMetadata};
use async_trait::async_trait;
use serde_json::json;
use tokio::sync::{mpsc, Mutex};

use crate::attachments::{AttachmentMeta, AttachmentStorePort};
use crate::guards::{PendingApproval, PermissionPreset};
use crate::runtime::approval_broker::ApprovalDecision;
use crate::runtime::checkpoint::{InputFence, ResumeCheckpoint};
use crate::runtime::dispatch::{TurnDispatchError, TurnFailureClass};
use crate::runtime::turn_executor::TurnInput;
use crate::runtime_types::HarnessConfig;
use crate::session_actor::HarnessRuntime;

struct CountingModel(Arc<AtomicUsize>, bool);

#[async_trait]
impl SurfaceModelPort for CountingModel {
    async fn generate_step(
        &self,
        _: &EpochHeader,
        _: &[DerivedModelMessage],
    ) -> CoreResult<ModelStepOutput> {
        self.0.fetch_add(1, Ordering::SeqCst);
        if self.1 {
            return Err(CoreError::Tool("synthetic mid-turn model error".into()));
        }
        Ok(ModelStepOutput {
            content: vec![ContentBlock::Text { text: "ok".into() }],
            tool_calls: vec![],
            stream: vec![],
            usage: None,
            stop_reason: Some(StopReason::EndTurn),
            resolved_route: None,
        })
    }
}

struct BarrierDenyLease {
    entered_tx: mpsc::UnboundedSender<()>,
    release_rx: Mutex<mpsc::UnboundedReceiver<()>>,
}

#[async_trait]
impl SessionLeasePort for BarrierDenyLease {
    async fn acquire_session_lease(
        &self,
        _: &str,
        _: Option<&str>,
        _: &str,
        _: i64,
        _: i64,
    ) -> CoreResult<Option<SessionLeaseToken>> {
        let _ = self.entered_tx.send(());
        let _ = self.release_rx.lock().await.recv().await;
        Ok(None)
    }
    async fn renew_session_lease(
        &self,
        _: &str,
        _: Option<&str>,
        _: &str,
        _: i64,
        _: i64,
        _: i64,
    ) -> CoreResult<Option<SessionLeaseToken>> {
        Ok(None)
    }
    async fn release_session_lease(
        &self,
        _: &str,
        _: Option<&str>,
        _: &str,
        _: i64,
    ) -> CoreResult<bool> {
        Ok(true)
    }
    async fn append_events_with_lease(
        &self,
        _: &str,
        _: Option<&str>,
        _: &SessionLeaseToken,
        _: i64,
        _: &[SessionEventEnvelope],
    ) -> CoreResult<()> {
        Ok(())
    }
}

struct FailingAttachments;
impl AttachmentStorePort for FailingAttachments {
    fn save_bytes(&self, _: &str, _: &str, _: &str, _: &[u8]) -> CoreResult<AttachmentMeta> {
        Err(CoreError::Storage("attachment write error".into()))
    }
    fn get_meta(&self, _: &str) -> CoreResult<Option<AttachmentMeta>> {
        Ok(None)
    }
    fn read_bytes(&self, _: &str) -> CoreResult<Option<(AttachmentMeta, Vec<u8>)>> {
        Err(CoreError::Storage("synthetic attachment read error".into()))
    }
    fn list_for_session(&self, _: &str) -> CoreResult<Vec<AttachmentMeta>> {
        Ok(vec![])
    }
    fn exists_for_session(&self, _: &str, _: &str) -> CoreResult<bool> {
        Ok(false)
    }
}

struct FailMetaPersistence {
    inner: Arc<InMemorySessionPersistence>,
    fail_meta: AtomicBool,
}

#[async_trait]
impl SessionPersistencePort for FailMetaPersistence {
    async fn read_header(&self, sid: &str) -> CoreResult<Option<SessionHeader>> {
        self.inner.read_header(sid).await
    }
    async fn write_header(&self, h: &SessionHeader) -> CoreResult<()> {
        self.inner.write_header(h).await
    }
    async fn append_events(&self, sid: &str, ev: &[SessionEventEnvelope]) -> CoreResult<()> {
        self.inner.append_events(sid, ev).await
    }
    async fn load_events(&self, sid: &str) -> CoreResult<Vec<SessionEventEnvelope>> {
        self.inner.load_events(sid).await
    }
    async fn list_session_ids(&self) -> CoreResult<Vec<String>> {
        self.inner.list_session_ids().await
    }
    async fn list_session_headers(&self) -> CoreResult<Vec<SessionHeader>> {
        self.inner.list_session_headers().await
    }
    async fn delete_session(&self, sid: &str) -> CoreResult<bool> {
        self.inner.delete_session(sid).await
    }
    async fn update_session_meta_for_tenant(
        &self,
        sid: &str,
        t: &str,
        u: &SessionMetaUpdate,
        ms: u64,
    ) -> CoreResult<bool> {
        if self.fail_meta.load(Ordering::SeqCst) {
            return Err(CoreError::Storage("synthetic phase2 meta error".into()));
        }
        self.inner
            .update_session_meta_for_tenant(sid, t, u, ms)
            .await
    }
}

fn mk_appr(sid: &str, call_id: &str, kind: &str, created_at_ms: i64) -> PendingApproval {
    PendingApproval {
        call_id: call_id.into(),
        session_id: sid.into(),
        tool_name: if kind == "ask_user" {
            "ask_user"
        } else {
            "shell_exec"
        }
        .into(),
        kind: kind.into(),
        reason: format!("confirm {call_id}"),
        raw_arguments: format!(r#"{{"cmd":"echo {call_id}"}}"#),
        options: vec!["approve_once".into(), "deny".into()],
        created_at_ms,
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn base_cfg(ttl_ms: u64) -> HarnessConfig {
    HarnessConfig {
        default_permission_preset: PermissionPreset::FullAccess,
        use_llm_compaction_summarizer: false,
        approval_ttl_ms: ttl_ms,
        ..HarnessConfig::default()
    }
}

fn send_req<'a>(
    sid: &'a str,
    tenant: &'a str,
    prompt: &'a str,
    atts: &'a [String],
    op: Option<InputFence<'a>>,
) -> TurnInput<'a> {
    TurnInput {
        session_id: sid,
        expected_tenant: Some(tenant),
        prompt,
        operation: op,
        resume: None,
        enqueue_user_prompt: true,
        preset_id: None,
        attachment_ids: atts,
        depth: 0,
        source: MessageSource::User,
        allowed_tools_override: None,
        max_steps_override: None,
    }
}

fn mk_fence<'a>(
    attempt: &'a str,
    msg_id: &'a str,
    created_ms: u64,
    allow: &'a (dyn Fn() -> bool + Send + Sync),
) -> InputFence<'a> {
    InputFence {
        operation_attempt: Some(attempt),
        sender: None,
        admission: None,
        message_id: msg_id,
        session_created_at_ms: created_ms,
        authorized: allow,
    }
}

async fn send_err(rt: &HarnessRuntime, sid: &str, t: &str, p: &str) -> TurnDispatchError {
    rt.send_message_at_depth_classified(send_req(sid, t, p, &[], None))
        .await
        .unwrap_err()
}

fn assert_pre_exec(err: TurnDispatchError, needle: &str) {
    assert_eq!(err.1, TurnFailureClass::PreExecutionRejected);
    assert!(err.0.to_string().contains(needle), "unexpected: {}", err.0);
}

async fn mk_session(rt: &HarnessRuntime, sid: &str, tenant: &str) {
    rt.create_session_header_for_tenant(sid, tenant, None, None, None)
        .await
        .unwrap();
}

fn mk_mem_rt(
    store: &Arc<InMemorySessionPersistence>,
    calls: &Arc<AtomicUsize>,
    ttl_ms: u64,
) -> HarnessRuntime {
    let p: Arc<dyn SessionPersistencePort> = store.clone();
    HarnessRuntime::new(
        base_cfg(ttl_ms),
        p,
        Arc::new(CountingModel(Arc::clone(calls), false)),
    )
}

fn mk_stream_rt(
    store: &Arc<InMemorySessionPersistence>,
    calls: &Arc<AtomicUsize>,
    ready: &Arc<AtomicBool>,
    bus: Option<HostEventBus>,
) -> Arc<HarnessRuntime> {
    let model: Arc<dyn SurfaceModelPort> = Arc::new(CountingModel(Arc::clone(calls), false));
    let p: Arc<dyn SessionPersistencePort> = store.clone();
    let mut rt = HarnessRuntime::new(base_cfg(60_000), p, Arc::clone(&model)).with_model_stream({
        let ready = Arc::clone(ready);
        let model = Arc::clone(&model);
        move || {
            ready.load(Ordering::SeqCst).then(|| {
                (
                    HostModelMetadata {
                        owner_plugin: "test-model".into(),
                        provider: "local".into(),
                        model: "test".into(),
                        llm_intelligence: false,
                        context_limit: Some(32_000),
                    },
                    Arc::clone(&model),
                )
            })
        }
    });
    if let Some(b) = bus {
        rt = rt.with_event_bus(b);
    }
    rt.with_attachments(Arc::new(FailingAttachments)).into_arc()
}

fn assert_no_rejected_events(events: &[SessionEventEnvelope], msg_id: &str) {
    assert!(!events.iter().any(|e| match &e.payload {
        SessionEventPayload::UserMessage { message_id, .. } => message_id == msg_id,
        SessionEventPayload::PluginCustom {
            event_type,
            payload,
            ..
        } => {
            event_type == "operation.bound.v1" && payload["message"] == msg_id
        }
        _ => false,
    }));
}

async fn seed_awaiting_human(store: &InMemorySessionPersistence, sid: &str, ts: u64) {
    let mut log = SessionLog::new(sid);
    let push = |log: &mut SessionLog, payload, op| {
        log.append(payload, ts, op, vec![], "harness-v2", false)
            .unwrap();
    };
    push(&mut log, SessionEventPayload::TurnStart { turn: 1 }, None);
    push(
        &mut log,
        SessionEventPayload::UserMessage {
            message_id: "seed-msg-1".into(),
            source: MessageSource::User,
            content: vec![ContentBlock::Text {
                text: "seed".into(),
            }],
        },
        Some(SurfaceOp::Append),
    );
    push(
        &mut log,
        SessionEventPayload::ToolCall {
            turn: 1,
            step: 1,
            call_id: "call-durable".into(),
            name: "shell_exec".into(),
            raw_arguments: r#"{"cmd":"ls"}"#.into(),
        },
        None,
    );
    push(
        &mut log,
        SessionEventPayload::ToolResult {
            turn: 1,
            step: 1,
            call_id: "call-durable".into(),
            is_error: true,
            content: vec![ContentBlock::Text {
                text: "awaiting approval".into(),
            }],
            error: Some(ToolErrorInfo {
                effect: None,
                name: "shell_exec".into(),
                code: "APPROVAL_REQUIRED".into(),
                reason: Some("confirm durable shell".into()),
            }),
            meta: None,
        },
        Some(SurfaceOp::Append),
    );
    push(
        &mut log,
        SessionEventPayload::PluginCustom {
            plugin_id: agistack_agent_runtime_contracts::AGENT_RUNTIME_PLUGIN_ID.into(),
            event_type: "supervisor.review.v1".into(),
            payload: json!({ "turn": 1, "decision": "paused" }),
        },
        None,
    );
    push(
        &mut log,
        SessionEventPayload::TurnEnd {
            turn: 1,
            reason: TurnEndReason::AwaitingHuman,
        },
        None,
    );
    store.append_events(sid, log.events()).await.unwrap();
}

#[tokio::test]
async fn pre_execution_rejections_preserve_full_approval_identity_and_lifecycle_across_all_carriers(
) {
    let store = Arc::new(InMemorySessionPersistence::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let ready = Arc::new(AtomicBool::new(false));
    let bus = HostEventBus::new();
    let rt = mk_stream_rt(&store, &calls, &ready, Some(bus.clone()));

    let sid = "s-stage0-a1";
    mk_session(&rt, sid, "tenant-a").await;
    let hdr_ms = store.read_header(sid).await.unwrap().unwrap().created_at_ms;
    let ts = now_ms();
    seed_awaiting_human(&store, sid, ts as u64).await;
    let hydrated = rt.hydrate_pending_approvals(sid).await;
    assert_eq!(hydrated.len(), 1);
    let durable_expected = hydrated[0].clone();

    let mem_expected = mk_appr(sid, "call-mem-ask", "ask_user", ts);
    rt.approvals.record_pending(mem_expected.clone());
    rt.approvals.mark_inline_broker_attached();
    rt.approvals
        .stage_pending(mk_appr(sid, "call-staged", "tool_approval", ts + 1));
    let waiter_expected = mk_appr(sid, "call-waiter", "tool_approval", ts + 2);
    rt.approvals.record_pending(waiter_expected.clone());
    let mut waiter_rx = rt
        .approvals
        .register_waiter(sid, "call-waiter", "tenant-a", "shell_exec");
    rt.approvals.grant_session_tool(sid, "read_file");
    rt.approvals
        .grant_once_fingerprint(sid, "write_file", r#"{"path":"a.txt"}"#);

    let events_before = store.load_events(sid).await.unwrap().len();
    let allow_fn = || true;

    // 1) MODEL_UNAVAILABLE
    let fence = mk_fence("att-model", "msg-rejected-model", hdr_ms, &allow_fn);
    let err = rt
        .send_message_at_depth_classified(send_req(sid, "tenant-a", "hi", &[], Some(fence)))
        .await
        .unwrap_err();
    assert_pre_exec(err, "MODEL_UNAVAILABLE");

    // 2) PLUGIN_UPDATING
    let guard = bus
        .begin_replacement(&[agistack_agent_runtime_contracts::AGENT_RUNTIME_PLUGIN_ID.into()])
        .unwrap();
    assert_pre_exec(
        send_err(&rt, sid, "tenant-a", "hi2").await,
        "PLUGIN_UPDATING",
    );
    guard.finish(true);

    // 3) Attachment store read error
    ready.store(true, Ordering::SeqCst);
    let bad_att = vec!["att-missing".to_string()];
    let err = rt
        .send_message_at_depth_classified(send_req(sid, "tenant-a", "att", &bad_att, None))
        .await
        .unwrap_err();
    assert_pre_exec(err, "synthetic attachment read error");

    // 4) Idle wakeup on supervision-paused session (SUPERVISOR_DECISION_REQUIRED)
    let mut wakeup = send_req(sid, "tenant-a", "", &[], None);
    wakeup.enqueue_user_prompt = false;
    assert_pre_exec(
        rt.send_message_at_depth_classified(wakeup)
            .await
            .unwrap_err(),
        "SUPERVISOR_DECISION_REQUIRED",
    );

    // A1: Full 8-field PendingApproval equality + all 4 carrier tiers + grants + allows_resume
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(!rt.approvals.allows_resume(sid));
    let pending = rt.approvals.list_pending(sid);
    assert_eq!(pending.len(), 3);
    assert!(pending.contains(&durable_expected));
    assert!(pending.contains(&mem_expected));
    assert!(pending.contains(&waiter_expected));
    let cp_check = |id: &str| rt.approvals.call_presence(sid, id);
    assert_eq!(cp_check("call-durable"), (false, false, true));
    assert_eq!(cp_check("call-mem-ask"), (false, false, true));
    assert_eq!(cp_check("call-staged"), (false, true, false));
    assert_eq!(cp_check("call-waiter"), (true, false, true));

    // Resume remains fail-closed while approvals are pending.
    let cp = ResumeCheckpoint {
        intervention: None,
        parent_message: "seed-msg-1",
        tail: events_before as u64,
        turn: 1,
        step: 1,
        revision: 1,
        upgrade: None,
    };
    let rfence = mk_fence("att-resume", "msg-resume-blocked", hdr_ms, &allow_fn);
    let rerr = rt
        .resume_operation_for_tenant(sid, "tenant-a", None, rfence, cp)
        .await
        .unwrap_err();
    assert!(rerr.to_string().contains("approval pending at checkpoint"));

    // A4: no rejected TurnStart / UserMessage / operation.bound.v1 persisted.
    let after = store.load_events(sid).await.unwrap();
    assert_eq!(after.len(), events_before);
    assert_no_rejected_events(&after, "msg-rejected-model");

    // Grants untouched; exact (tenant, call_id, created_at_ms) resolution still succeeds.
    assert!(rt
        .approvals
        .is_granted_and_consume(sid, "read_file", &json!({})));
    assert!(rt
        .approvals
        .is_granted_and_consume(sid, "write_file", &json!({"path": "a.txt"})));
    assert!(rt
        .approvals
        .resolve_waiter_at(
            sid,
            Some("tenant-a"),
            "call-waiter",
            ApprovalDecision::ApproveOnce,
            Some(waiter_expected.created_at_ms),
        )
        .unwrap());
    assert_eq!(waiter_rx.try_recv().unwrap(), ApprovalDecision::ApproveOnce);

    let res = rt
        .resolve_approval_for_tenant(
            sid,
            "tenant-a",
            "call-mem-ask",
            ApprovalDecision::Answer { text: "yes".into() },
        )
        .await
        .unwrap();
    assert_eq!(res.reason, TurnEndReason::Completed);
}

#[tokio::test]
async fn terminated_expired_deleted_and_cancelled_approvals_keep_original_lifecycle() {
    let store = Arc::new(InMemorySessionPersistence::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let rt = mk_mem_rt(&store, &calls, 1_000)
        .with_model_stream(|| None)
        .into_arc();

    // 1) Pruned expired approval stays absent (no resurrection)
    let sid_exp = "s-expired";
    mk_session(&rt, sid_exp, "t1").await;
    let ts = now_ms();
    let old_ms = ts - 10_000;
    rt.approvals
        .record_pending(mk_appr(sid_exp, "call-pruned", "tool_approval", old_ms));
    assert_eq!(rt.approvals.prune_expired_pending(ts, 1_000), 1);
    assert_pre_exec(send_err(&rt, sid_exp, "t1", "x").await, "MODEL_UNAVAILABLE");
    assert!(rt.approvals.list_pending(sid_exp).is_empty());

    // 2) Unpruned expired approval retains original created_at_ms (zero TTL extension)
    let expired = mk_appr(sid_exp, "call-old", "tool_approval", old_ms);
    rt.approvals.record_pending(expired.clone());
    let _ = send_err(&rt, sid_exp, "t1", "x2").await;
    assert_eq!(rt.approvals.list_pending(sid_exp), vec![expired]);
    let rerr = rt
        .resolve_approval_for_tenant(sid_exp, "t1", "call-old", ApprovalDecision::ApproveOnce)
        .await
        .unwrap_err();
    assert!(rerr.to_string().contains("has expired"));

    // 3) Explicitly cancelled approvals stay cancelled
    let sid_c = "s-cancelled";
    mk_session(&rt, sid_c, "t1").await;
    rt.approvals
        .record_pending(mk_appr(sid_c, "call-c", "tool_approval", ts));
    let _rx = rt
        .approvals
        .register_waiter(sid_c, "call-c", "t1", "shell_exec");
    assert_eq!(rt.approvals.cancel_session_waiters(sid_c), 1);
    let _ = send_err(&rt, sid_c, "t1", "x3").await;
    assert!(rt.approvals.list_pending(sid_c).is_empty());
    assert!(rt.approvals.allows_resume(sid_c));

    // 4) Deleted session keeps clear_session lifecycle (zero resurrection)
    let sid_d = "s-deleted";
    mk_session(&rt, sid_d, "t1").await;
    rt.approvals
        .record_pending(mk_appr(sid_d, "call-d", "tool_approval", ts));
    rt.approvals.grant_session_tool(sid_d, "shell_exec");
    rt.delete_session_for_tenant(sid_d, "t1").await.unwrap();
    assert_eq!(
        send_err(&rt, sid_d, "t1", "after-del").await.1,
        TurnFailureClass::PreExecutionRejected
    );
    assert!(rt.approvals.list_pending(sid_d).is_empty());
    assert!(!rt
        .approvals
        .is_granted_and_consume(sid_d, "shell_exec", &json!({})));
}

#[tokio::test]
async fn post_admission_failure_before_model_call_stays_outcome_unknown_while_preserving_approvals()
{
    let store = Arc::new(FailMetaPersistence {
        inner: Arc::new(InMemorySessionPersistence::new()),
        fail_meta: AtomicBool::new(true),
    });
    let calls = Arc::new(AtomicUsize::new(0));
    let p: Arc<dyn SessionPersistencePort> = store.clone();
    let rt = HarnessRuntime::new(
        base_cfg(60_000),
        Arc::clone(&p),
        Arc::new(CountingModel(Arc::clone(&calls), false)),
    )
    .into_arc();

    let sid = "s-phase2-unknown";
    mk_session(&rt, sid, "t1").await;
    let expected = mk_appr(sid, "call-p2", "tool_approval", now_ms());
    rt.approvals.record_pending(expected.clone());

    // Fails in Phase 2 (initialize_first_surface_turn) BEFORE model is ever called.
    let err = send_err(&rt, sid, "t1", "hello").await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(err.1, TurnFailureClass::OutcomeUnknown);
    assert_eq!(rt.approvals.list_pending(sid), vec![expected]);

    // Phase 3 failure inside driver.run_admitted_turn also stays OutcomeUnknown.
    store.fail_meta.store(false, Ordering::SeqCst);
    let rt_fail = HarnessRuntime::new(
        base_cfg(60_000),
        p,
        Arc::new(CountingModel(Arc::clone(&calls), true)),
    )
    .into_arc();
    assert_eq!(
        send_err(&rt_fail, sid, "t1", "hello2").await.1,
        TurnFailureClass::OutcomeUnknown
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn rejected_send_never_freezes_normal_queue_and_admitted_send_clears_superseded_pending() {
    let store = Arc::new(InMemorySessionPersistence::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let ready = Arc::new(AtomicBool::new(false));
    let rt = mk_stream_rt(&store, &calls, &ready, None);

    let sid = "s-queue-nonfreeze";
    mk_session(&rt, sid, "t1").await;
    let hdr_ms = store.read_header(sid).await.unwrap().unwrap().created_at_ms;
    let expected = mk_appr(sid, "call-q", "tool_approval", now_ms());
    rt.approvals.record_pending(expected.clone());

    let slot = rt.actors.slot_for(sid).await;
    let queued_seq = slot.inbox.push(
        InboxTarget::NextTurn,
        QueuedInput {
            message_id: "legit-queued-msg".into(),
            content: vec![ContentBlock::Text {
                text: "queued note".into(),
            }],
            source: MessageSource::User,
        },
        Some("t1".into()),
    );

    let allow_fn = || true;
    let fence = mk_fence("att-rej", "rejected-send-msg", hdr_ms, &allow_fn);
    let err = rt
        .send_message_at_depth_classified(send_req(sid, "t1", "rejected", &[], Some(fence)))
        .await
        .unwrap_err();
    assert_pre_exec(err, "MODEL_UNAVAILABLE");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(rt.approvals.list_pending(sid), vec![expected]);
    assert!(slot
        .inbox
        .is_seq_committed_for_lane("t1", InboxTarget::NextTurn, queued_seq));

    let events = store.load_events(sid).await.unwrap();
    assert!(events.iter().any(|e| matches!(
        &e.payload,
        SessionEventPayload::InboxSpliced { inserted, .. }
            if inserted.iter().any(|q| q.message_id == "legit-queued-msg")
    )));
    assert!(!events
        .iter()
        .any(|e| matches!(e.payload, SessionEventPayload::TurnStart { .. })));
    assert_no_rejected_events(&events, "rejected-send-msg");

    ready.store(true, Ordering::SeqCst);
    let ok = rt
        .send_message_with_attachments_for_tenant(sid, "t1", "admitted", None, &[])
        .await
        .unwrap();
    assert_eq!(ok.reason, TurnEndReason::Completed);
    assert!(rt.approvals.list_pending(sid).is_empty());
    assert!(rt.approvals.allows_resume(sid));
}

#[tokio::test]
async fn concurrent_resolve_approval_wakes_without_deadlock_when_send_is_rejected() {
    let store = Arc::new(InMemorySessionPersistence::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
    let (release_tx, release_rx) = mpsc::unbounded_channel();
    let lease = Arc::new(BarrierDenyLease {
        entered_tx,
        release_rx: Mutex::new(release_rx),
    });
    let rt = mk_mem_rt(&store, &calls, 60_000)
        .with_session_leases(lease)
        .into_arc();

    let sid = "s-concurrent-resolve";
    mk_session(&rt, sid, "t1").await;
    rt.approvals
        .record_pending(mk_appr(sid, "call-race", "ask_user", now_ms()));

    let rt_bg = Arc::clone(&rt);
    let send_task = tokio::spawn(async move { send_err(&rt_bg, sid, "t1", "contended").await });
    tokio::time::timeout(Duration::from_secs(3), entered_rx.recv())
        .await
        .expect("send enters lease gate under slot.lock")
        .unwrap();

    let rt_res = Arc::clone(&rt);
    let resolve_task = tokio::spawn(async move {
        rt_res
            .resolve_approval_for_tenant(
                sid,
                "t1",
                "call-race",
                ApprovalDecision::Answer { text: "ok".into() },
            )
            .await
    });
    tokio::task::yield_now().await;
    release_tx.send(()).unwrap();

    let s_err = tokio::time::timeout(Duration::from_secs(3), send_task)
        .await
        .expect("send must not deadlock")
        .unwrap();
    assert_eq!(s_err.1, TurnFailureClass::PreExecutionRejected);

    tokio::time::timeout(Duration::from_secs(3), entered_rx.recv())
        .await
        .expect("resolve wakes on slot_rx and takes preserved pending approval")
        .unwrap();
    release_tx.send(()).unwrap();

    let r_err = tokio::time::timeout(Duration::from_secs(3), resolve_task)
        .await
        .expect("resolve completes without deadlock")
        .unwrap()
        .unwrap_err();
    assert!(!r_err.to_string().contains("no pending approval"));
}

#[tokio::test]
async fn cross_tenant_rejected_send_and_resolve_fail_closed_preserving_owner_approvals() {
    let store = Arc::new(InMemorySessionPersistence::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let rt = mk_mem_rt(&store, &calls, 60_000).into_arc();

    let sid = "s-tenant-iso";
    mk_session(&rt, sid, "tenant-a").await;
    let ts = now_ms();
    let pending_a = mk_appr(sid, "call-a-pending", "tool_approval", ts);
    rt.approvals.record_pending(pending_a.clone());
    rt.approvals.mark_inline_broker_attached();
    rt.approvals
        .stage_pending(mk_appr(sid, "call-a-staged", "tool_approval", ts + 1));
    let _rx = rt
        .approvals
        .register_waiter(sid, "call-a-pending", "tenant-a", "shell_exec");
    rt.approvals.grant_session_tool(sid, "read_file");

    assert_eq!(
        send_err(&rt, sid, "tenant-b", "intrude").await.1,
        TurnFailureClass::PreExecutionRejected
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let res_err = rt
        .resolve_approval_for_tenant(
            sid,
            "tenant-b",
            "call-a-pending",
            ApprovalDecision::ApproveOnce,
        )
        .await
        .unwrap_err();
    assert!(res_err.to_string().contains("tenant ownership changed"));

    assert!(!rt.approvals.allows_resume(sid));
    assert_eq!(rt.approvals.list_pending(sid), vec![pending_a]);
    assert_eq!(
        rt.approvals.call_presence(sid, "call-a-pending"),
        (true, false, true)
    );
    assert_eq!(
        rt.approvals.call_presence(sid, "call-a-staged"),
        (false, true, false)
    );
    assert!(rt
        .approvals
        .is_granted_and_consume(sid, "read_file", &json!({})));
}
