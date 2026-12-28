use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};

use agistack_adapters_mem::InMemorySessionPersistence;
use agistack_core::agent::loop_driver::{ModelStepOutput, SurfaceModelPort};
use agistack_core::agent::session::{
    ContentBlock, DerivedModelMessage, EpochHeader, MessageSource, SessionEventEnvelope,
    SessionEventPayload as Event, SessionHeader, SessionLog, SessionMetaUpdate,
    SessionPersistencePort, StopReason, SurfaceOp, ToolErrorInfo, TurnEndReason,
};
use agistack_core::agent::session_lease::{SessionLeasePort, SessionLeaseToken};
use agistack_core::ports::{CoreError, CoreResult};
use agistack_runtime::{HostEventBus, HostModelMetadata};
use async_trait::async_trait;
use serde_json::json;
use tokio::sync::{mpsc, Mutex};

use super::super::{
    TurnDispatchError,
    TurnFailureClass::{OutcomeUnknown, PreExecutionRejected},
};
use crate::attachments::{AttachmentMeta, AttachmentStorePort};
use crate::guards::PendingApproval;
use crate::runtime::checkpoint::InputFence;
use crate::runtime::turn_executor::TurnInput;
use crate::runtime_types::HarnessConfig;
use crate::session_actor::HarnessRuntime;

pub(super) static FOLLOW_UP: crate::runtime::FollowUp = crate::runtime::FollowUp {
    turn: 1,
    expires_at_ms: u64::MAX,
    require_success: true,
    rewrite: false,
    parent: None,
};

pub(super) fn text(value: &str) -> Vec<ContentBlock> {
    vec![ContentBlock::Text { text: value.into() }]
}

pub(super) struct CountingModel(pub(super) Arc<AtomicUsize>, pub(super) bool);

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

pub(super) struct BarrierDenyLease {
    pub(super) entered_tx: mpsc::UnboundedSender<()>,
    pub(super) release_rx: Mutex<mpsc::UnboundedReceiver<()>>,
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

pub(super) struct FailingAttachments;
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

pub(super) struct FailMetaPersistence {
    pub(super) inner: Arc<InMemorySessionPersistence>,
    pub(super) fail_meta: AtomicBool,
    pub(super) probe: std::sync::Mutex<Option<Arc<super::super::SessionSlot>>>,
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

pub(super) fn mk_appr(sid: &str, call_id: &str, kind: &str, created_at_ms: i64) -> PendingApproval {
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

pub(super) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub(super) fn base_cfg(ttl_ms: u64) -> HarnessConfig {
    HarnessConfig {
        use_llm_compaction_summarizer: false,
        approval_ttl_ms: ttl_ms,
        ..HarnessConfig::default()
    }
}

pub(super) fn send_req<'a>(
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
        system_prompt_override: None,
        max_steps_override: None,
        parked_ask_user: None,
    }
}

pub(super) fn mk_fence<'a>(attempt: &'a str, msg_id: &'a str, created_ms: u64) -> InputFence<'a> {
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

pub(super) async fn send_err(
    rt: &HarnessRuntime,
    sid: &str,
    t: &str,
    p: &str,
) -> TurnDispatchError {
    rejected(rt, send_req(sid, t, p, &[], None)).await
}

pub(super) fn assert_unknown(err: TurnDispatchError, needle: &str) {
    assert_eq!(err.1, OutcomeUnknown);
    assert!(err.0.to_string().contains(needle), "unexpected: {}", err.0);
}

pub(super) fn assert_pre_exec(err: TurnDispatchError, needle: &str) {
    assert_eq!(err.1, PreExecutionRejected);
    assert!(err.0.to_string().contains(needle), "unexpected: {}", err.0);
}

pub(super) async fn mk_session(rt: &HarnessRuntime, sid: &str, tenant: &str) {
    rt.create_session_header_for_tenant(sid, tenant, None, None, None)
        .await
        .unwrap();
}

pub(super) async fn mk_session_ms(
    rt: &HarnessRuntime,
    store: &InMemorySessionPersistence,
    sid: &str,
    tenant: &str,
) -> u64 {
    mk_session(rt, sid, tenant).await;
    store.read_header(sid).await.unwrap().unwrap().created_at_ms
}

pub(super) fn mk_mem_rt(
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

pub(super) fn mk_stream_rt(
    store: &Arc<InMemorySessionPersistence>,
    calls: &Arc<AtomicUsize>,
    ready: &Arc<AtomicBool>,
    bus: Option<HostEventBus>,
) -> Arc<HarnessRuntime> {
    let model: Arc<dyn SurfaceModelPort> = Arc::new(CountingModel(Arc::clone(calls), false));
    let ready = Arc::clone(ready);
    let m = Arc::clone(&model);
    let mut rt =
        HarnessRuntime::new(base_cfg(60_000), store.clone(), model).with_model_stream(move || {
            ready.load(Ordering::SeqCst).then(|| {
                let meta = HostModelMetadata {
                    owner_plugin: "test-model".into(),
                    provider: "local".into(),
                    model: "test".into(),
                    llm_intelligence: false,
                    context_limit: Some(32_000),
                };
                (meta, Arc::clone(&m))
            })
        });
    if let Some(b) = bus {
        rt = rt.with_event_bus(b);
    }
    rt.with_attachments(Arc::new(FailingAttachments)).into_arc()
}

pub(super) fn assert_staged(rt: &HarnessRuntime, expected: &PendingApproval) {
    let ledger = &rt.approvals;
    let (sid, id) = (&expected.session_id, &expected.call_id);
    assert_eq!(ledger.call_presence(sid, id), (false, true, false));
    // Promote the original staged value after all rejection checks, without re-recording it.
    let _rx = ledger.activate_staged_and_register_waiter(sid, id, "tenant-a", &expected.tool_name);
    assert!(ledger.list_pending(sid).contains(expected));
    ledger.remove_waiter(sid, id);
}

pub(super) async fn rejected(rt: &HarnessRuntime, req: TurnInput<'_>) -> TurnDispatchError {
    rt.send_message_at_depth_classified(req).await.unwrap_err()
}

pub(super) async fn seed_awaiting_human(store: &InMemorySessionPersistence, sid: &str, ts: u64) {
    let mut log = SessionLog::new(sid);
    let entries = [
        (Event::TurnStart { turn: 1 }, None),
        (
            Event::UserMessage {
                message_id: "seed-msg-1".into(),
                source: MessageSource::User,
                content: text("seed"),
            },
            Some(SurfaceOp::Append),
        ),
        (
            Event::ToolCall {
                turn: 1,
                step: 1,
                call_id: "call-durable".into(),
                name: "shell_exec".into(),
                raw_arguments: r#"{"cmd":"ls"}"#.into(),
            },
            None,
        ),
        (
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
        ),
        (
            Event::PluginCustom {
                plugin_id: agistack_agent_runtime_contracts::AGENT_RUNTIME_PLUGIN_ID.into(),
                event_type: "supervisor.review.v1".into(),
                payload: json!({ "turn": 1, "decision": "paused" }),
            },
            None,
        ),
        (
            Event::TurnEnd {
                turn: 1,
                reason: TurnEndReason::AwaitingHuman,
            },
            None,
        ),
    ];
    for (payload, op) in entries {
        log.append(payload, ts, op, vec![], "harness-v2", false)
            .unwrap();
    }
    store.append_events(sid, log.events()).await.unwrap();
}
