//! Sanitized reproductions of the large-file, missing-diagnostics and fork cases.
use agistack_core::{
    enqueue_session_input,
    ports::{Clock, CoreError, CoreResult, ToolHost},
    tool_definition::ToolDefinition,
    AgentLoopDriver, CompactStreamFrame as Frame, ContentBlock, CostBudget, DerivedModelMessage,
    EpochHeader, InboxTarget, LoopCancellation, MessageSource, ModelStepOutput, ModelStepRequest,
    NoopLoopHook, QueuedInput, SessionEventPayload as Event, SessionLog, StopReason,
    SurfaceModelPort, ToolCallSpec, ToolExecutionPipeline, ToolStep,
};
use async_trait::async_trait;
use std::{collections::VecDeque, sync::Mutex};

enum Reply {
    Truncated,
    CutOnly,
    Billable,
    Batch,
    Oversize,
    Malformed,
    Blank,
    Prose,
    Call(&'static str),
    Complete,
    ServiceFailure,
    Denied,
    LimitWithCall,
}
struct Fixture {
    replies: Mutex<VecDeque<Reply>>,
    requests: Mutex<Vec<(String, bool)>>,
    writes: Mutex<Vec<String>>,
}
impl Clock for Fixture {
    fn now_ms(&self) -> i64 {
        100
    }
}
fn text(s: &str) -> ContentBlock {
    ContentBlock::Text { text: s.into() }
}
fn call(arg: &str) -> ToolCallSpec {
    ToolCallSpec {
        call_id: "same_id".into(),
        name: "write".into(),
        raw_arguments: format!(r#"{{"file":"{arg}"}}"#),
    }
}
#[async_trait]
impl SurfaceModelPort for Fixture {
    async fn generate_step(
        &self,
        _: &EpochHeader,
        _: &[DerivedModelMessage],
    ) -> CoreResult<ModelStepOutput> {
        unreachable!()
    }
    async fn stream_step(
        &self,
        req: &ModelStepRequest<'_>,
        emit: &(dyn Fn(Frame) + Send + Sync),
        _: Option<&LoopCancellation>,
    ) -> CoreResult<ModelStepOutput> {
        let prompt = serde_json::to_string(req.messages).unwrap();
        self.requests
            .lock()
            .unwrap()
            .push((prompt, req.tools.iter().any(|t| t.exclusive)));
        let mut out = ModelStepOutput::default();
        match self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected extra generation")
        {
            Reply::Blank => return Err(CoreError::Llm("OUTPUT_LIMIT: no text".into())),
            Reply::ServiceFailure => return Err(CoreError::Llm("PROVIDER_FAILURE".into())),
            Reply::Denied => {
                return Err(CoreError::Llm("INSUFFICIENT_QUOTA: private-detail".into()))
            }
            Reply::Billable => {
                emit(Frame::ToolCallDelta {
                    call_id: "cut".into(),
                    name: Some("write".into()),
                    delta: "{".into(),
                });
                return Err(CoreError::OutputLimit(agistack_core::TokenUsage {
                    completion_tokens: 8192,
                    ..Default::default()
                }));
            }
            Reply::CutOnly => {
                emit(Frame::ToolCallDelta {
                    call_id: "cut".into(),
                    name: Some("write".into()),
                    delta: "{".into(),
                });
                return Err(CoreError::Llm("INCOMPLETE_TOOL_CALL: injected".into()));
            }
            Reply::Batch => {
                out.tool_calls = vec![call("a"), call("b")];
                out.stop_reason = Some(StopReason::ToolUse);
            }
            Reply::Oversize => {
                out.tool_calls.push(call(&"文".repeat(1500)));
                out.stop_reason = Some(StopReason::ToolUse);
            }
            Reply::Malformed => {
                let mut unsafe_call = call("a");
                unsafe_call.raw_arguments = "{".into();
                out.tool_calls.push(unsafe_call);
                out.stop_reason = Some(StopReason::ToolUse);
            }
            Reply::Truncated => {
                emit(Frame::ThinkingDelta {
                    text: "private-thought".into(),
                });
                emit(Frame::TextDelta {
                    text: "preparing".into(),
                });
                emit(Frame::ToolCallDelta {
                    call_id: "cut".into(),
                    name: Some("write".into()),
                    delta: "private-data".into(),
                });
                return Err(CoreError::Llm("OUTPUT_LIMIT: private-detail".into()));
            }
            Reply::Call(a) => {
                out.tool_calls.push(call(a));
                out.stop_reason = Some(StopReason::ToolUse);
            }
            Reply::LimitWithCall => {
                out.tool_calls.push(call("private-data"));
                out.stop_reason = Some(StopReason::MaxTokens);
            }
            Reply::Prose => {
                out.content.push(text("partial"));
                out.stop_reason = Some(StopReason::MaxTokens);
            }
            Reply::Complete => {
                out.content.push(text("ok"));
                out.stop_reason = Some(StopReason::EndTurn);
            }
        }
        Ok(out)
    }
}
#[async_trait]
impl ToolHost for Fixture {
    fn list_tools(&self) -> Vec<String> {
        vec!["write".into()]
    }
    async fn call(&self, _: &str, args: &str) -> CoreResult<String> {
        if args == call("probe").raw_arguments {
            return Err(CoreError::ToolRejected("fixture denied".into()));
        }
        self.writes.lock().unwrap().push(args.to_string());
        Ok("written".into())
    }
    fn dispatch_provider(&self, _: &str) -> String {
        "stub".into()
    }
}
impl Fixture {
    fn new(replies: impl IntoIterator<Item = Reply>) -> Self {
        Self {
            replies: Mutex::new(replies.into_iter().collect()),
            requests: Mutex::default(),
            writes: Mutex::default(),
        }
    }
    fn run(&self, s: &mut SessionLog, turn: u32) {
        self.run_config(s, turn, "model-a", CostBudget::default());
    }
    fn run_config(&self, s: &mut SessionLog, turn: u32, model: &str, budget: CostBudget) {
        enqueue_session_input(
            s,
            InboxTarget::NextTurn,
            QueuedInput {
                message_id: format!("u{turn}"),
                content: vec![text("test")],
                source: MessageSource::User,
            },
            1,
        )
        .unwrap();
        let driver = AgentLoopDriver {
            model: self,
            tools: self,
            pipeline: &ToolExecutionPipeline::default(),
            spill: None,
            hooks: &NoopLoopHook,
            clock: self,
            max_steps_per_turn: 10,
        };
        let header = EpochHeader {
            provider: "stub".into(),
            model: model.into(),
            reasoning_effort: None,
            max_tokens: Some(8192),
            tool_names: vec![],
        };
        let tools = ToolStep::from_definitions(vec![ToolDefinition::name_only("write")], &[]);
        let _ = futures::executor::block_on(driver.run_turn(s, turn, &header, &tools, budget));
    }
}

#[test]
fn resumed_model_uses_late_receipts_once_without_replaying_writes_or_queued_prompts() {
    use agistack_core::{fold_session_inbox, StaticToolStepProvider, TurnRunOptions};

    let f = Fixture::new([
        Reply::Call("part1"),
        Reply::ServiceFailure,
        Reply::Call("part1"),
        Reply::Call("part2"),
        Reply::Complete,
    ]);
    let mut log = SessionLog::new("late");
    f.run(&mut log, 1);
    enqueue_session_input(
        &mut log,
        InboxTarget::NextTurn,
        QueuedInput {
            message_id: "later".into(),
            content: vec![text("unrelated prompt")],
            source: MessageSource::User,
        },
        101,
    )
    .unwrap();
    for id in ["child-a", "child-b", "child-c"] {
        enqueue_session_input(
            &mut log,
            InboxTarget::NextTurn,
            QueuedInput {
                message_id: format!("sub-settled-v2:[\"{id}\",\"{id}\",\"\",true]"),
                content: vec![text(id)],
                source: MessageSource::SubagentSettled {
                    sender_session_id: id.into(),
                    summary: id.into(),
                    stop_reason: "model_policy_unavailable".into(),
                },
            },
            102,
        )
        .unwrap();
    }
    let mut log = SessionLog::from_events("late", log.events().to_vec(), 0).unwrap();
    assert_eq!(f.requests.lock().unwrap().len(), 2);
    log.append(
        Event::PluginCustom {
            plugin_id: "agistack.agent-runtime".into(),
            event_type: "operation.bound.v1".into(),
            payload: serde_json::json!({"turn":2,"parent":{"turn":1}}),
        },
        103,
        None,
        vec![],
        "test",
        true,
    )
    .unwrap();
    let driver = AgentLoopDriver {
        model: &f,
        tools: &f,
        pipeline: &ToolExecutionPipeline::default(),
        spill: None,
        hooks: &NoopLoopHook,
        clock: &f,
        max_steps_per_turn: 10,
    };
    let tools = ToolStep::from_definitions(vec![ToolDefinition::name_only("write")], &[]);
    futures::executor::block_on(driver.run_admitted_turn(
        &mut log,
        TurnRunOptions {
            turn: 2,
            header: &EpochHeader {
                provider: "stub".into(),
                model: "model-a".into(),
                reasoning_effort: None,
                max_tokens: Some(8192),
                tool_names: vec![],
            },
            tool_step_provider: &StaticToolStepProvider(&tools),
            budget: CostBudget::default(),
            cancel: None,
            max_parallel_tool_calls: 1,
            generation_digest: "",
            context_window: None,
        },
        true,
    ))
    .unwrap();
    let requests = f.requests.lock().unwrap();
    for id in ["child-a", "child-b", "child-c"] {
        assert_eq!(requests[2].0.matches(id).count(), 1);
    }
    assert!(!requests[2].0.contains("unrelated prompt"));
    let pending = fold_session_inbox(&log).unwrap().next_turn;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].message_id, "later");
    assert_eq!(
        *f.writes.lock().unwrap(),
        [call("part1").raw_arguments, call("part2").raw_arguments]
    );
}

#[test]
fn s14_recovery_changes_request_and_never_replays_committed_writes() {
    let f = Fixture::new([
        Reply::Call("part1"),
        Reply::Truncated,
        Reply::Call("part1"),
        Reply::Call("part2"),
        Reply::Call("part2"),
        Reply::Complete,
    ]);
    let mut s = SessionLog::new("files");
    f.run(&mut s, 1);
    let req = f.requests.lock().unwrap();
    assert!(req[2].0.contains("OUTPUT_LIMIT") && req[2].1);
    assert_ne!(req[1], req[2]);
    assert_eq!(
        *f.writes.lock().unwrap(),
        [call("part1").raw_arguments, call("part2").raw_arguments]
    );
    let events = serde_json::to_string(s.events()).unwrap();
    assert!(events.contains("TOOL_ALREADY_COMPLETED") && events.contains("model.truncation.v1"));
    assert!(!events.contains("private-"));
}
#[test]
fn receipts_and_last_round_are_request_only_and_do_not_hide_duplicate_submissions() {
    let f = Fixture::new([
        Reply::Call("part1"),
        Reply::Call("part1"),
        Reply::Complete,
        Reply::Complete,
    ]);
    let mut s = SessionLog::new("receipt");
    f.run_config(&mut s, 1, "model-a", CostBudget::rounds(3));
    f.run(&mut s, 2);
    let req = f.requests.lock().unwrap();
    assert_eq!(req.len(), 4);
    assert!(!req[0].0.contains("model rounds left"));
    assert!(req[1].0.contains("2/3 model rounds left"));
    assert!(req[1].0.contains("submission receipt"));
    assert!(req[2].0.contains("1/3 model rounds left"));
    assert!(req[2].0.contains("same tool and arguments"));
    assert!(!req[2].0.contains("report_delivery"));
    assert!(!req[3].0.contains("same tool and arguments"));
    assert!(!req[3].0.contains("model rounds left"));
    assert_eq!(f.writes.lock().unwrap().len(), 2);
    let stored = serde_json::to_string(s.events()).unwrap();
    assert!(!stored.contains("model rounds left"));
    assert!(!stored.contains("same tool and arguments"));
}

#[test]
fn s14_to_s18_error_survives_fork_and_does_not_pollute_subsequent_turns() {
    let f = Fixture::new([
        Reply::Truncated,
        Reply::Truncated,
        Reply::Complete,
        Reply::Complete,
    ]);
    let mut s = SessionLog::new("files");
    f.run(&mut s, 1);
    let mut branch = s.fork("b", None, 110).unwrap();
    f.run(&mut branch, 2);
    f.run(&mut branch, 3);
    let req = f.requests.lock().unwrap();
    assert!(req[2].0.contains("OUTPUT_LIMIT") && req[2].0.contains("preparing"));
    assert!(!req[2].0.contains("private-"));
    assert!(!req[3].0.contains("OUTPUT_LIMIT"));
    assert!(f.writes.lock().unwrap().is_empty());
}
#[test]
fn s18_empty_limit_and_s07_quota_are_terminal_and_explainable() {
    for (reply, code) in [
        (Reply::Blank, "OUTPUT_LIMIT"),
        (Reply::Denied, "INSUFFICIENT_QUOTA"),
    ] {
        let f = Fixture::new([reply, Reply::Complete]);
        let mut s = SessionLog::new("empty");
        f.run(&mut s, 1);
        assert_eq!(f.requests.lock().unwrap().len(), 1);
        f.run(&mut s, 2);
        let requests = f.requests.lock().unwrap();
        assert!(requests[1].0.contains(code) && !requests[1].0.contains("private-detail"));
    }
}
#[test]
fn partial_prose_stays_visible_but_is_not_delivered() {
    let f = Fixture::new([Reply::Prose]);
    let mut s = SessionLog::new("prose");
    f.run(&mut s, 1);
    assert!(s.iter_events().any(|e|matches!(&e.payload,Event::AssistantMessage{interrupted:true,content,..} if *content==[text("partial")])));
    assert!(
        matches!(&s.last_event().unwrap().payload,Event::TurnEnd{reason,..} if serde_json::to_value(reason).unwrap()=="max_tokens")
    );
}
#[test]
fn even_a_well_formed_call_with_length_stop_is_never_executed() {
    let f = Fixture::new([Reply::LimitWithCall, Reply::Complete]);
    let mut s = SessionLog::new("never-execute");
    f.run(&mut s, 1);
    assert!(f.writes.lock().unwrap().is_empty());
    assert!(!serde_json::to_string(s.events())
        .unwrap()
        .contains("private-data"));
}

#[test]
fn recovery_admission_stops_multi_call_malformed_and_oversized_actions() {
    for reply in [Reply::Batch, Reply::Malformed, Reply::Oversize] {
        let f = Fixture::new([Reply::CutOnly, reply]);
        let mut s = SessionLog::new("admission");
        f.run(&mut s, 1);
        assert!(f.writes.lock().unwrap().is_empty());
        assert_eq!(f.requests.lock().unwrap().len(), 2);
        assert!(matches!(
            s.last_event().unwrap().payload,
            Event::TurnEnd {
                reason: agistack_core::TurnEndReason::Error,
                ..
            }
        ));
    }
}

#[test]
fn truncated_usage_exhausts_budget_before_recovery_and_keeps_visible_progress() {
    let f = Fixture::new([Reply::Billable]);
    let mut s = SessionLog::new("usage");
    f.run_config(&mut s, 1, "model-a", CostBudget::tokens(8192));
    assert_eq!(f.requests.lock().unwrap().len(), 1);
    assert!(s.iter_events().any(|e|matches!(&e.payload,Event::PluginCustom{event_type,payload,..}
        if event_type=="model.truncation.v1" && payload["usage"]["completion_tokens"]==8192 && payload["max_tokens"]==8192 && payload["argument_bytes"]==1)));
    let f = Fixture::new([Reply::Truncated, Reply::Blank]);
    let mut s = SessionLog::new("progress");
    f.run(&mut s, 1);
    assert!(s.iter_events().any(|e|matches!(&e.payload,Event::AssistantMessage{interrupted:true,content,..} if *content==[text("preparing")])));
}

#[test]
fn s01_last_confirmed_route_tracks_switch_and_never_claims_old_model() {
    let f = Fixture::new([Reply::Complete, Reply::Complete, Reply::Complete]);
    let mut s = SessionLog::new("switch");
    for (turn, model) in [(1, "echo"), (2, "deepseek-flash"), (3, "deepseek-flash")] {
        f.run_config(&mut s, turn, model, CostBudget::default());
    }
    let requests = f.requests.lock().unwrap();
    assert!(!requests[1].0.contains("stub/echo"));
    assert!(requests[2].0.contains("stub/deepseek-flash"));
}

#[test]
fn s14_t1_t3_t4_and_s18_t5_t6_evidence_isolated_across_two_inherited_forks() {
    let f = Fixture::new([
        Reply::Call("probe"),
        Reply::Call("setup"),
        Reply::Truncated,
        Reply::Truncated,
        Reply::Complete,
        Reply::CutOnly,
        Reply::Truncated,
        Reply::Truncated,
        Reply::Truncated,
        Reply::Call("check"),
        Reply::Truncated,
        Reply::Truncated,
        Reply::Blank,
    ]);
    let mut parent = SessionLog::new("s14");
    for t in 1..=4 {
        f.run(&mut parent, t);
    }
    let mut inherited = parent
        .fork("s16", None, 111)
        .unwrap()
        .fork("s17", None, 112)
        .unwrap();
    let mut leaf = inherited.fork("s18", None, 113).unwrap();
    for t in 5..=6 {
        f.run(&mut leaf, t);
    }
    let failures: Vec<_> = leaf
        .iter_events()
        .filter_map(|e| match e.payload {
            Event::TurnEnd {
                turn,
                reason: agistack_core::TurnEndReason::Error,
            } => Some(turn),
            _ => None,
        })
        .collect();
    assert_eq!(failures, [1, 3, 4, 5, 6]);
    let req = f.requests.lock().unwrap();
    let cause = &req[4].0;
    assert!(
        cause.contains("OUTPUT_LIMIT")
            && cause.contains("earlier_tool_failure")
            && cause.contains("last_tool_return_without_error")
    );
    assert!(!cause.contains("private-"));
    assert_eq!(req.len(), 13);
    for retry in [3, 6, 8, 11] {
        assert!(req[retry].1 && req[retry].0.contains("Recovery after"));
        assert_ne!(req[retry].0, req[retry - 1].0);
    }
    assert_eq!(f.writes.lock().unwrap().len(), 2);
    assert!(!parent
        .iter_events()
        .any(|e| matches!(e.payload, Event::TurnEnd { turn: 5 | 6, .. })));
}
