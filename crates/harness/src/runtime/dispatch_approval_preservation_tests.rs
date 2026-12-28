use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use agistack_adapters_mem::InMemorySessionPersistence;
use agistack_core::agent::loop_driver::{ModelStepOutput, SurfaceModelPort};
use agistack_core::agent::projections::fold_session_inbox;
use agistack_core::agent::session::{
    ContentBlock, DerivedModelMessage, EpochHeader, InboxTarget, MessageSource, QueuedInput,
    SessionEventEnvelope, SessionEventPayload as Event, SessionHeader, SessionLog,
    SessionMetaUpdate, SessionPersistencePort, StopReason, SurfaceOp, ToolErrorInfo, TurnEndReason,
};
use agistack_core::agent::session_lease::{SessionLeasePort, SessionLeaseToken};
use agistack_core::ports::{CoreError, CoreResult};
use agistack_runtime::{HostEventBus, HostModelMetadata};
use async_trait::async_trait;
use serde_json::json;
use tokio::sync::{mpsc, Mutex};

use super::{
    TurnDispatchError,
    TurnFailureClass::{OutcomeUnknown, PreExecutionRejected},
};
use crate::attachments::{AttachmentMeta, AttachmentStorePort};
use crate::guards::PendingApproval;
use crate::runtime::approval_broker::without_inline_approval;
use crate::runtime::approval_broker::ApprovalDecision::{Answer, ApproveOnce};
use crate::runtime::checkpoint::{InputFence, ResumeCheckpoint};
use crate::runtime::turn_executor::TurnInput;
use crate::runtime_types::HarnessConfig;
use crate::session_actor::HarnessRuntime;

static FOLLOW_UP: crate::runtime::FollowUp = crate::runtime::FollowUp {
    turn: 1,
    expires_at_ms: u64::MAX,
    require_success: true,
    rewrite: false,
    parent: None,
};

fn text(value: &str) -> Vec<ContentBlock> {
    vec![ContentBlock::Text { text: value.into() }]
}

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
            // The same text as the admission gate cannot prove rejection inside the driver.
            return Err(CoreError::Tool(
                "MODEL_UNAVAILABLE: no authorized model provider".into(),
            ));
        }
        Ok(ModelStepOutput {
            content: text("ok"),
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
    probe: std::sync::Mutex<Option<Arc<super::SessionSlot>>>,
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
        if let Some(slot) = self.probe.lock().unwrap().take() {
            let policy = slot.active_spawn_policy.lock().unwrap().unwrap();
            assert!(!policy.can_spawn);
            assert_eq!((policy.current_depth, policy.max_spawn_depth), (0, 1));
        }
        self.inner.load_events(sid).await
    }
    async fn list_session_ids(&self) -> CoreResult<Vec<String>> {
        self.inner.list_session_ids().await
    }
    async fn update_session_meta_for_tenant(
        &self,
        sid: &str,
        t: &str,
        u: &SessionMetaUpdate,
        ms: u64,
    ) -> CoreResult<bool> {
        let updated = self
            .inner
            .update_session_meta_for_tenant(sid, t, u, ms)
            .await?;
        if self.fail_meta.load(Ordering::SeqCst) {
            return Err(CoreError::Storage("synthetic metadata error".into()));
        }
        Ok(updated)
    }
}

fn mk_appr(sid: &str, call_id: &str, kind: &str, created_at_ms: i64) -> PendingApproval {
    let tool = if kind == "ask_user" {
        kind
    } else {
        "shell_exec"
    };
    PendingApproval {
        call_id: call_id.into(),
        session_id: sid.into(),
        tool_name: tool.into(),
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

fn mk_fence<'a>(attempt: &'a str, msg_id: &'a str, created_ms: u64) -> InputFence<'a> {
    InputFence {
        answer_only: false,
        follow_up: None,
        operation_attempt: Some(attempt),
        sender: None,
        admission: None,
        message_id: msg_id,
        session_created_at_ms: created_ms,
        authorized: &|| true,
    }
}

async fn send_err(rt: &HarnessRuntime, sid: &str, t: &str, p: &str) -> TurnDispatchError {
    rejected(rt, send_req(sid, t, p, &[], None)).await
}

fn assert_unknown(err: TurnDispatchError, needle: &str) {
    assert_eq!(err.1, OutcomeUnknown);
    assert!(err.0.to_string().contains(needle), "unexpected: {}", err.0);
}

fn assert_pre_exec(err: TurnDispatchError, needle: &str) {
    assert_eq!(err.1, PreExecutionRejected);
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
    HarnessRuntime::new(
        base_cfg(ttl_ms),
        store.clone(),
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
    let mut rt = HarnessRuntime::new(base_cfg(60_000), store.clone(), model.clone())
        .with_model_stream({
            let ready = Arc::clone(ready);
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

fn assert_staged(rt: &HarnessRuntime, expected: &PendingApproval) {
    let ledger = &rt.approvals;
    let (sid, id) = (&expected.session_id, &expected.call_id);
    assert_eq!(ledger.call_presence(sid, id), (false, true, false));
    // Promote the original staged value after all rejection checks, without re-recording it.
    let _rx = ledger.activate_staged_and_register_waiter(sid, id, "tenant-a", &expected.tool_name);
    assert!(ledger.list_pending(sid).contains(expected));
    ledger.remove_waiter(sid, id);
}

async fn rejected(rt: &HarnessRuntime, req: TurnInput<'_>) -> TurnDispatchError {
    rt.send_message_at_depth_classified(req).await.unwrap_err()
}

async fn seed_awaiting_human(store: &InMemorySessionPersistence, sid: &str, ts: u64) {
    let mut log = SessionLog::new(sid);
    let mut push = |payload, op| {
        log.append(payload, ts, op, vec![], "harness-v2", false)
            .unwrap();
    };
    push(Event::TurnStart { turn: 1 }, None);
    push(
        Event::UserMessage {
            message_id: "seed-msg-1".into(),
            source: MessageSource::User,
            content: text("seed"),
        },
        Some(SurfaceOp::Append),
    );
    push(
        Event::ToolCall {
            turn: 1,
            step: 1,
            call_id: "call-durable".into(),
            name: "shell_exec".into(),
            raw_arguments: r#"{"cmd":"ls"}"#.into(),
        },
        None,
    );
    push(
        Event::ToolResult {
            turn: 1,
            step: 1,
            call_id: "call-durable".into(),
            is_error: true,
            content: text("awaiting approval"),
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
        Event::PluginCustom {
            plugin_id: agistack_agent_runtime_contracts::AGENT_RUNTIME_PLUGIN_ID.into(),
            event_type: "supervisor.review.v1".into(),
            payload: json!({ "turn": 1, "decision": "paused" }),
        },
        None,
    );
    push(
        Event::TurnEnd {
            turn: 1,
            reason: TurnEndReason::AwaitingHuman,
        },
        None,
    );
    store.append_events(sid, log.events()).await.unwrap();
}

#[tokio::test]
async fn a1_rejected_input_preserves_all_approval_carriers_and_grants() {
    let store = Arc::new(InMemorySessionPersistence::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let ready = Arc::new(AtomicBool::new(false));
    let bus = HostEventBus::new();
    let rt = mk_stream_rt(&store, &calls, &ready, Some(bus.clone()));

    let ledger = &rt.approvals;
    let sid = "s-stage0-a1";
    mk_session(&rt, sid, "tenant-a").await;
    let hdr_ms = store.read_header(sid).await.unwrap().unwrap().created_at_ms;
    let ts = now_ms();
    seed_awaiting_human(&store, sid, ts as u64).await;
    let hydrated = rt.hydrate_pending_approvals(sid).await;
    assert_eq!(hydrated.len(), 1);
    let durable_expected = hydrated[0].clone();

    let mem_expected = mk_appr(sid, "call-mem-ask", "ask_user", ts);
    ledger.record_pending(mem_expected.clone());
    ledger.mark_inline_broker_attached();
    let staged = mk_appr(sid, "call-staged", "tool_approval", ts + 1);
    ledger.stage_pending(staged.clone());
    let waiter_expected = mk_appr(sid, "call-waiter", "tool_approval", ts + 2);
    ledger.record_pending(waiter_expected.clone());
    let mut waiter_rx = ledger.register_waiter(sid, "call-waiter", "tenant-a", "shell_exec");
    ledger.grant_session_tool(sid, "read_file");
    ledger.grant_once_fingerprint(sid, "write_file", r#"{"path":"a.txt"}"#);

    let before = store.load_events(sid).await.unwrap();
    let ordinary = |attempt, msg| {
        let fence = mk_fence(attempt, msg, hdr_ms);
        send_req(sid, "tenant-a", "hi", &[], Some(fence))
    };
    let err = rejected(&rt, ordinary("att-model", "msg-rejected-model")).await;
    assert_pre_exec(err, "MODEL_UNAVAILABLE");

    let other = || ordinary("other", "msg-other");
    let mut injected = other();
    injected.source = MessageSource::injected("hitl_resolution|answer|test");
    let mut child = other();
    child.source = MessageSource::AgentMessage {
        sender_session_id: "parent".into(),
    };
    let mut follow = other();
    follow.operation.as_mut().unwrap().follow_up = Some(&FOLLOW_UP);
    let mut answer = other();
    answer.operation.as_mut().unwrap().answer_only = true;
    let mut idle = other();
    idle.enqueue_user_prompt = false;
    let mut missing = other();
    missing.operation.as_mut().unwrap().operation_attempt = None;
    for req in [injected, child, follow, answer, idle, missing] {
        assert_unknown(rejected(&rt, req).await, "MODEL_UNAVAILABLE");
    }
    let unattended = without_inline_approval(rejected(&rt, other())).await;
    assert_unknown(unattended, "MODEL_UNAVAILABLE");
    let mut stale = other();
    stale.operation.as_mut().unwrap().authorized = &|| false;
    assert_unknown(rejected(&rt, stale).await, "stale agent operation");

    let guard = bus
        .begin_replacement(&[agistack_agent_runtime_contracts::AGENT_RUNTIME_PLUGIN_ID.into()])
        .unwrap();
    let err = rejected(&rt, ordinary("att-plugin", "msg-plugin")).await;
    assert_pre_exec(err, "PLUGIN_UPDATING");
    let unattended = without_inline_approval(rejected(&rt, other())).await;
    assert_unknown(unattended, "PLUGIN_UPDATING");
    guard.finish(true);

    ready.store(true, Ordering::SeqCst);
    // A journaled send still rejects an echo-only model at admission.
    let err = rejected(&rt, ordinary("att-echo", "msg-echo")).await;
    assert_pre_exec(err, "MODEL_UNAVAILABLE");
    let atts = ["att-missing".into()];
    let attachment = send_req(sid, "tenant-a", "att", &atts, None);
    assert_unknown(
        rejected(&rt, attachment).await,
        "synthetic attachment read error",
    );
    let mut wakeup = send_req(sid, "tenant-a", "", &[], None);
    wakeup.enqueue_user_prompt = false;
    assert_unknown(rejected(&rt, wakeup).await, "SUPERVISOR_DECISION_REQUIRED");

    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(!ledger.allows_resume(sid));
    let pending = ledger.list_pending(sid);
    assert_eq!(pending.len(), 3);
    assert!(pending.contains(&durable_expected));
    assert!(pending.contains(&mem_expected));
    assert!(pending.contains(&waiter_expected));
    let cp_check = |id: &str| ledger.call_presence(sid, id);
    assert_eq!(cp_check("call-durable"), (false, false, true));
    assert_eq!(cp_check("call-mem-ask"), (false, false, true));
    assert_eq!(cp_check("call-staged"), (false, true, false));
    assert_eq!(cp_check("call-waiter"), (true, false, true));

    // Resume remains fail-closed while approvals are pending.
    let cp = ResumeCheckpoint {
        intervention: None,
        parent_message: "seed-msg-1",
        tail: before.len() as u64,
        turn: 1,
        step: 1,
        revision: 1,
        upgrade: None,
    };
    let rfence = mk_fence("att-resume", "msg-resume-blocked", hdr_ms);
    let rerr = rt
        .resume_operation_for_tenant(sid, "tenant-a", None, rfence, cp)
        .await
        .unwrap_err();
    assert!(rerr.to_string().contains("approval pending at checkpoint"));

    assert_eq!(store.load_events(sid).await.unwrap(), before);
    assert_staged(&rt, &staged);

    // Grants untouched; exact (tenant, call_id, created_at_ms) resolution still succeeds.
    assert!(ledger.is_granted_and_consume(sid, "read_file", &json!({})));
    assert!(ledger.is_granted_and_consume(sid, "write_file", &json!({"path": "a.txt"})));
    assert!(ledger
        .resolve_waiter_at(
            sid,
            Some("tenant-a"),
            "call-waiter",
            ApproveOnce,
            Some(waiter_expected.created_at_ms),
        )
        .unwrap());
    assert_eq!(waiter_rx.try_recv().unwrap(), ApproveOnce);

    let res = rt
        .resolve_approval_for_tenant(
            sid,
            "tenant-a",
            "call-mem-ask",
            Answer { text: "yes".into() },
        )
        .await
        .unwrap();
    assert_eq!(res.reason, TurnEndReason::Completed);
    assert!(ledger.list_pending(sid).contains(&durable_expected));
}

#[tokio::test]
async fn a2_no_resurrection_or_ttl_extension() {
    let store = Arc::new(InMemorySessionPersistence::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let rt = mk_mem_rt(&store, &calls, 1_000)
        .with_model_stream(|| None)
        .into_arc();

    let ledger = &rt.approvals;
    let sid_exp = "s-expired";
    mk_session(&rt, sid_exp, "t1").await;
    let ts = now_ms();
    let old_ms = ts - 10_000;
    ledger.record_pending(mk_appr(sid_exp, "call-pruned", "tool_approval", old_ms));
    assert_eq!(ledger.prune_expired_pending(ts, 1_000), 1);
    assert_unknown(send_err(&rt, sid_exp, "t1", "x").await, "MODEL_UNAVAILABLE");
    assert!(ledger.list_pending(sid_exp).is_empty());

    // A rejected turn must not extend the original TTL.
    let expired = mk_appr(sid_exp, "call-old", "tool_approval", old_ms);
    ledger.record_pending(expired.clone());
    let err = send_err(&rt, sid_exp, "t1", "x2").await;
    assert_unknown(err, "MODEL_UNAVAILABLE");
    assert_eq!(ledger.list_pending(sid_exp), vec![expired]);
    let rerr = rt
        .resolve_approval_for_tenant(sid_exp, "t1", "call-old", ApproveOnce)
        .await
        .unwrap_err();
    assert!(rerr.to_string().contains("has expired"));

    let sid_c = "s-cancelled";
    mk_session(&rt, sid_c, "t1").await;
    ledger.record_pending(mk_appr(sid_c, "call-c", "tool_approval", ts));
    let _rx = ledger.register_waiter(sid_c, "call-c", "t1", "shell_exec");
    assert_eq!(ledger.cancel_session_waiters(sid_c), 1);
    assert_unknown(send_err(&rt, sid_c, "t1", "x3").await, "MODEL_UNAVAILABLE");
    assert!(ledger.list_pending(sid_c).is_empty());
    assert!(ledger.allows_resume(sid_c));

    let sid_d = "s-deleted";
    mk_session(&rt, sid_d, "t1").await;
    ledger.record_pending(mk_appr(sid_d, "call-d", "tool_approval", ts));
    ledger.grant_session_tool(sid_d, "shell_exec");
    rt.delete_session_for_tenant(sid_d, "t1").await.unwrap();
    let deleted = send_err(&rt, sid_d, "t1", "after-del").await;
    assert_eq!(deleted.1, OutcomeUnknown);
    assert!(ledger.list_pending(sid_d).is_empty());
    assert!(!ledger.is_granted_and_consume(sid_d, "shell_exec", &json!({})));
}

#[tokio::test]
async fn a3_policy_precedes_load_and_uncertain_failures_stay_unknown() {
    let store = Arc::new(FailMetaPersistence {
        inner: Arc::new(InMemorySessionPersistence::new()),
        fail_meta: AtomicBool::new(true),
        probe: Default::default(),
    });
    let calls = Arc::new(AtomicUsize::new(0));
    let mut presets = crate::preset::PresetCatalog::default();
    let mut preset = crate::preset::AgentPreset::fallback_default();
    preset.can_spawn = false;
    preset.max_spawn_depth = 1;
    presets.insert(preset);
    let rt = HarnessRuntime::new(
        base_cfg(60_000),
        store.clone(),
        Arc::new(CountingModel(Arc::clone(&calls), true)),
    )
    .with_presets(Arc::new(presets))
    .into_arc();

    let sid = "s-phase2-unknown";
    mk_session(&rt, sid, "t1").await;
    let expected = mk_appr(sid, "call-p2", "tool_approval", now_ms());
    rt.approvals.record_pending(expected.clone());

    // The write commits, then the fixture returns an error before model execution.
    let slot = rt.actors.slot_for(sid).await;
    let created = store.read_header(sid).await.unwrap().unwrap().created_at_ms;
    let req = |id| send_req(sid, "t1", "hello", &[], Some(mk_fence(id, id, created)));
    let mut follow = req("follow");
    follow.operation.as_mut().unwrap().follow_up = Some(&FOLLOW_UP);
    assert_unknown(rejected(&rt, follow).await, "STALE_FOLLOW_UP");
    *store.probe.lock().unwrap() = Some(slot.clone());
    let err = rejected(&rt, req("before-model")).await;
    assert!(store.probe.lock().unwrap().is_none());
    assert!(slot.active_spawn_policy.lock().unwrap().is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_unknown(err, "synthetic metadata error");
    let header = store.read_header(sid).await.unwrap().unwrap();
    assert_eq!(header.title.as_deref(), Some("hello"));
    assert_eq!(rt.approvals.list_pending(sid), vec![expected]);

    store.fail_meta.store(false, Ordering::SeqCst);
    assert_unknown(rejected(&rt, req("in-driver")).await, "MODEL_UNAVAILABLE");
    assert!(rt.approvals.list_pending(sid).is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a4_independent_queue_commits_and_delivers_once_after_rejection() {
    let store = Arc::new(InMemorySessionPersistence::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let ready = Arc::new(AtomicBool::new(false));
    let rt = mk_stream_rt(&store, &calls, &ready, None);
    let sid = "s-queue-nonfreeze";
    mk_session(&rt, sid, "t1").await;
    let created = store.read_header(sid).await.unwrap().unwrap().created_at_ms;
    let expected = mk_appr(sid, "call-q", "tool_approval", now_ms());
    rt.approvals.record_pending(expected.clone());
    let slot = rt.actors.slot_for(sid).await;
    let queued = QueuedInput {
        message_id: "legit-queued-msg".into(),
        content: text("queued note"),
        source: MessageSource::User,
    };
    let seq = slot
        .inbox
        .push(InboxTarget::NextTurn, queued.clone(), Some("t1".into()));
    let fence = mk_fence("att-rej", "rejected-send-msg", created);
    let req = send_req(sid, "t1", "rejected", &[], Some(fence));
    assert_pre_exec(rejected(&rt, req).await, "MODEL_UNAVAILABLE");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(rt.approvals.list_pending(sid), vec![expected]);
    assert!(slot
        .inbox
        .is_seq_committed_for_lane("t1", InboxTarget::NextTurn, seq));
    let log = rt.load_session(sid).await.unwrap();
    let snapshot = fold_session_inbox(&log).unwrap();
    assert_eq!(snapshot.next_turn, std::slice::from_ref(&queued));
    assert!(!log.events().iter().any(|e| matches!(
        e.payload,
        Event::TurnStart { .. } | Event::UserMessage { .. }
    )));

    ready.store(true, Ordering::SeqCst);
    let ok = rt
        .send_message_with_attachments_for_tenant(sid, "t1", "admitted", None, &[])
        .await
        .unwrap();
    assert_eq!(ok.reason, TurnEndReason::Completed);
    assert!(rt.approvals.list_pending(sid).is_empty());
    assert!(rt.approvals.allows_resume(sid));
    // Each turn claims one ordinary input. Finish the second without another enqueue.
    let mut drain = send_req(sid, "t1", "", &[], None);
    drain.enqueue_user_prompt = false;
    rt.send_message_at_depth(drain).await.unwrap();
    let log = rt.load_session(sid).await.unwrap();
    assert_eq!(fold_session_inbox(&log).unwrap(), Default::default());
    let mut inserted = vec![];
    let mut delivered = vec![];
    for event in log.events() {
        match &event.payload {
            Event::InboxSpliced {
                inserted: batch, ..
            } => inserted.extend(batch.iter().cloned()),
            Event::UserMessage {
                message_id,
                source,
                content,
            } => delivered.push(QueuedInput {
                message_id: message_id.clone(),
                source: source.clone(),
                content: content.clone(),
            }),
            Event::PluginCustom { event_type, .. } => assert_ne!(event_type, "operation.bound.v1"),
            _ => {}
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(inserted, delivered);
    assert_eq!(delivered.len(), 2);
    assert_eq!(delivered[0], queued);
    assert_ne!(delivered[1].message_id, "rejected-send-msg");
    assert_eq!(delivered[1].source, MessageSource::User);
    assert_eq!(delivered[1].content, text("admitted"));
}

#[tokio::test]
async fn a5_resolver_waits_without_deadlock_across_rejection() {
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
    let pending = mk_appr(sid, "call-race", "ask_user", now_ms());
    rt.approvals.record_pending(pending.clone());
    let busy = "currently leased by another writer";
    tokio::time::timeout(Duration::from_secs(3), async {
        let created = store.read_header(sid).await.unwrap().unwrap().created_at_ms;
        let fence = mk_fence("att", "msg", created);
        let req = send_req(sid, "t1", "contended", &[], Some(fence));
        let mut send = Box::pin(rejected(&rt, req));
        assert!(futures::poll!(&mut send).is_pending());
        entered_rx.recv().await.unwrap();
        let (waiting, blocked) = tokio::sync::oneshot::channel();
        let resolver = rt.clone();
        let task = tokio::spawn(async move {
            let answer = Answer { text: "ok".into() };
            let mut future =
                Box::pin(resolver.resolve_approval_for_tenant(sid, "t1", "call-race", answer));
            assert!(futures::poll!(&mut future).is_pending());
            waiting.send(()).unwrap();
            future.await
        });
        blocked.await.unwrap();
        assert_eq!(rt.approvals.list_pending(sid), [pending]);
        release_tx.send(()).unwrap();
        assert_unknown(send.await, busy);
        entered_rx.recv().await.unwrap();
        release_tx.send(()).unwrap();
        assert!(task.await.unwrap().unwrap_err().to_string().contains(busy));
    })
    .await
    .expect("send and resolver must both finish");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a6_cross_tenant_send_and_resolution_fail_closed() {
    let store = Arc::new(InMemorySessionPersistence::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let rt = mk_mem_rt(&store, &calls, 60_000).into_arc();

    let ledger = &rt.approvals;
    let sid = "s-tenant-iso";
    mk_session(&rt, sid, "tenant-a").await;
    let ts = now_ms();
    let pending_a = mk_appr(sid, "call-a-pending", "tool_approval", ts);
    ledger.record_pending(pending_a.clone());
    ledger.mark_inline_broker_attached();
    let staged = mk_appr(sid, "call-a-staged", "tool_approval", ts + 1);
    ledger.stage_pending(staged.clone());
    let _rx = ledger.register_waiter(sid, "call-a-pending", "tenant-a", "shell_exec");
    ledger.grant_session_tool(sid, "read_file");

    assert_unknown(
        send_err(&rt, sid, "tenant-b", "intrude").await,
        "tenant ownership changed",
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let res_err = rt
        .resolve_approval_for_tenant(sid, "tenant-b", "call-a-pending", ApproveOnce)
        .await
        .unwrap_err();
    assert!(res_err.to_string().contains("tenant ownership changed"));

    assert!(!ledger.allows_resume(sid));
    assert_eq!(ledger.list_pending(sid), vec![pending_a]);
    assert_eq!(
        ledger.call_presence(sid, "call-a-pending"),
        (true, false, true)
    );
    assert_staged(&rt, &staged);
    assert!(ledger.is_granted_and_consume(sid, "read_file", &json!({})));
}
