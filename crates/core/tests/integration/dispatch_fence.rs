//! Simulate a failed journal append at the two boundaries of a real host effect.
use agistack_core::ports::{Clock, CoreError, CoreResult, ToolHost};
use agistack_core::tool_definition::ToolDefinition;
use agistack_core::{
    AgentLoopDriver, CostBudget, DerivedModelMessage, EpochHeader, LoopHookPort, ModelStepOutput,
    SessionEventPayload as Event, SessionLog, StopReason, SurfaceModelPort, ToolCallSpec,
    ToolExecutionPipeline, ToolStep,
};
use async_trait::async_trait;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Probe {
    fail: &'static str,
    writes: AtomicUsize,
}
impl Clock for Probe {
    fn now_ms(&self) -> i64 {
        1
    }
}
#[async_trait]
impl SurfaceModelPort for Probe {
    async fn generate_step(
        &self,
        _: &EpochHeader,
        _: &[DerivedModelMessage],
    ) -> CoreResult<ModelStepOutput> {
        Ok(ModelStepOutput {
            content: vec![],
            tool_calls: ["a", "b"]
                .into_iter()
                .map(|id| ToolCallSpec {
                    call_id: if self.fail == "none" {
                        format!("{id}-{}", self.writes.load(Ordering::SeqCst))
                    } else if self.fail == "duplicate" {
                        "collision".to_owned()
                    } else {
                        id.to_owned()
                    },
                    name: "write".into(),
                    raw_arguments: format!(r#"{{"id":"{id}"}}"#),
                })
                .collect(),
            stream: vec![],
            usage: None,
            stop_reason: Some(StopReason::ToolUse),
            resolved_route: None,
        })
    }
}
#[async_trait]
impl ToolHost for Probe {
    fn list_tools(&self) -> Vec<String> {
        vec!["write".into()]
    }
    async fn call(&self, _: &str, _: &str) -> CoreResult<String> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok("saved".into())
    }
}
#[async_trait]
impl LoopHookPort for Probe {
    async fn on_session_progress(&self, session: &SessionLog, _: u32, _: u32) -> CoreResult<()> {
        for ev in session.iter_events() {
            match &ev.payload {
                Event::PluginCustom {
                    event_type,
                    payload,
                    ..
                } if event_type == "tool.dispatch.v1"
                    && payload["call_id"] == "a"
                    && self.fail == "intent" =>
                {
                    return Err(CoreError::Storage("intent".into()))
                }
                Event::ToolResult { call_id, .. } if call_id == "a" && self.fail == "result" => {
                    return Err(CoreError::Storage("result".into()))
                }
                _ => (),
            }
        }
        Ok(())
    }
}

#[test]
fn failed_intent_or_result_stops_subsequent_writes() {
    for (fail, expected, advertised_safe) in [
        ("intent", 0, false),
        ("result", 1, false),
        // A provider's concurrency hint cannot authorize overlapping writes.
        ("result", 1, true),
        ("duplicate", 0, true),
    ] {
        let p = Probe {
            fail,
            writes: AtomicUsize::new(0),
        };
        let pipe = ToolExecutionPipeline::default();
        let driver = AgentLoopDriver {
            model: &p,
            tools: &p,
            pipeline: &pipe,
            spill: None,
            hooks: &p,
            clock: &p,
            max_steps_per_turn: 1,
        };
        let mut session = SessionLog::new("s");
        agistack_core::enqueue_session_input(
            &mut session,
            agistack_core::InboxTarget::NextTurn,
            agistack_core::QueuedInput {
                message_id: "u".into(),
                content: vec![agistack_core::ContentBlock::Text {
                    text: "write".into(),
                }],
                source: agistack_core::MessageSource::User,
            },
            1,
        )
        .unwrap();
        let header = EpochHeader {
            provider: "p".into(),
            model: "m".into(),
            reasoning_effort: None,
            max_tokens: None,
            tool_names: p.list_tools(),
        };
        let step = ToolStep::from_definitions(
            vec![ToolDefinition::name_only("write")],
            if advertised_safe { &["write"] } else { &[] },
        );
        let r = futures::executor::block_on(driver.run_turn(
            &mut session,
            1,
            &header,
            &step,
            CostBudget::default(),
        ));
        assert_eq!(p.writes.load(Ordering::SeqCst), expected, "{fail}");
        if fail == "duplicate" {
            assert_eq!(r.unwrap().reason, agistack_core::TurnEndReason::Error);
            assert_eq!(session.iter_events().filter(|e| matches!(&e.payload,
                Event::ToolResult { error: Some(err), .. } if err.code == "TOOL_BATCH_SKIPPED"
            )).count(), 2);
        } else {
            assert!(matches!(r, Err(CoreError::Storage(x)) if x==fail));
        }
    }
}

#[test]
fn only_host_timeouts_on_verified_reads_get_a_second_attempt() {
    struct Slow {
        calls: AtomicUsize,
        verified: bool,
        spoof: bool,
    }
    #[async_trait]
    impl ToolHost for Slow {
        fn list_tools(&self) -> Vec<String> {
            vec!["read".into()]
        }
        fn guarantees_read_only(&self, _: &str) -> bool {
            self.verified
        }
        async fn call(&self, _: &str, _: &str) -> CoreResult<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(if self.spoof {
                CoreError::Tool("TOOL_TIMEOUT: remote".into())
            } else {
                CoreError::ToolTimeout("host".into())
            })
        }
    }
    let pipeline = ToolExecutionPipeline::default();
    let step = ToolStep::from_definitions(vec![ToolDefinition::name_only("read")], &["read"]);
    for (verified, spoof, attempts) in [(false, false, 1), (true, true, 1), (true, false, 2)] {
        let host = Slow {
            calls: AtomicUsize::new(0),
            verified,
            spoof,
        };
        let call = ToolCallSpec {
            call_id: "read1".into(),
            name: "read".into(),
            raw_arguments: "{}".into(),
        };
        let out = futures::executor::block_on(
            pipeline.execute_call("s", &call, &step, &host, None, None),
        );
        assert!(out.is_error);
        assert_eq!(out.error.unwrap().outcome_unknown(), !verified);
        assert_eq!(host.calls.load(Ordering::SeqCst), attempts);
    }
}

#[test]
fn resumed_model_does_not_repeat_completed_writes_with_new_ids() {
    check_resume(false);
}

#[test]
fn legacy_colliding_ids_cannot_erase_completed_writes() {
    check_resume(true);
}

fn check_resume(colliding_ids: bool) {
    let p = Probe {
        fail: "none",
        writes: AtomicUsize::new(0),
    };
    let pipe = ToolExecutionPipeline::default();
    let driver = AgentLoopDriver {
        model: &p,
        tools: &p,
        pipeline: &pipe,
        spill: None,
        hooks: &p,
        clock: &p,
        max_steps_per_turn: 1,
    };
    let mut session = SessionLog::new("s");
    let header = EpochHeader {
        provider: "p".into(),
        model: "m".into(),
        reasoning_effort: None,
        max_tokens: None,
        tool_names: p.list_tools(),
    };
    let step = ToolStep::from_definitions(vec![ToolDefinition::name_only("write")], &[]);
    for turn in 1..=3 {
        if turn == 2 {
            let mut events = session.events().to_vec();
            if colliding_ids {
                for event in &mut events {
                    match &mut event.payload {
                        Event::AssistantMessage { tool_calls, .. } => {
                            for call in tool_calls {
                                call.call_id = "collision".into();
                            }
                        }
                        Event::ToolCall { call_id, .. } | Event::ToolResult { call_id, .. } => {
                            *call_id = "collision".into();
                        }
                        Event::PluginCustom {
                            event_type,
                            payload,
                            ..
                        } if event_type == "tool.dispatch.v1" => {
                            payload["call_id"] = "collision".into();
                        }
                        _ => {}
                    }
                }
            }
            session = SessionLog::from_events("s", events, 0).unwrap();
            session
                .append(
                    Event::PluginCustom {
                        plugin_id: "agistack.agent-runtime".into(),
                        event_type: "operation.bound.v1".into(),
                        payload: serde_json::json!({"turn":2,"parent":{"turn":1}}),
                    },
                    2,
                    None,
                    vec![],
                    "harness-v2",
                    true,
                )
                .unwrap();
        }
        agistack_core::enqueue_session_input(
            &mut session,
            agistack_core::InboxTarget::NextTurn,
            agistack_core::QueuedInput {
                message_id: format!("u{turn}"),
                content: vec![agistack_core::ContentBlock::Text {
                    text: "write".into(),
                }],
                source: agistack_core::MessageSource::User,
            },
            1,
        )
        .unwrap();
        futures::executor::block_on(driver.run_turn(
            &mut session,
            turn,
            &header,
            &step,
            CostBudget::default(),
        ))
        .unwrap();
        assert_eq!(
            p.writes.load(Ordering::SeqCst),
            if turn == 3 { 4 } else { 2 }
        );
    }
}

#[test]
fn uncertain_write_allows_reads_but_cannot_be_reissued_in_the_batch_or_on_resume() {
    use agistack_core::{
        enqueue_session_input, ContentBlock, InboxTarget, MessageSource, QueuedInput, TurnEndReason,
    };
    #[derive(Default)]
    struct Batch {
        calls: std::sync::Mutex<Vec<String>>,
        step: AtomicUsize,
    }
    #[async_trait]
    impl SurfaceModelPort for Batch {
        async fn generate_step(
            &self,
            _: &EpochHeader,
            _: &[DerivedModelMessage],
        ) -> CoreResult<ModelStepOutput> {
            if self.step.fetch_add(1, Ordering::SeqCst) % 2 == 1 {
                return Ok(ModelStepOutput {
                    content: vec![ContentBlock::Text {
                        text: "verified progress".into(),
                    }],
                    stop_reason: Some(StopReason::EndTurn),
                    ..Default::default()
                });
            }
            let tool_calls = ["write", "read", "write", "list"]
                .into_iter()
                .enumerate()
                .map(|(i, name)| ToolCallSpec {
                    call_id: i.to_string(),
                    name: name.to_owned(),
                    raw_arguments: if i == 2 {
                        r#"{"b":2,"a":1}"#
                    } else {
                        r#"{"a":1,"b":2}"#
                    }
                    .into(),
                })
                .collect();
            Ok(ModelStepOutput {
                tool_calls,
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            })
        }
    }
    #[async_trait]
    impl ToolHost for Batch {
        fn list_tools(&self) -> Vec<String> {
            vec!["read".into(), "write".into(), "list".into()]
        }
        fn guarantees_read_only(&self, name: &str) -> bool {
            name != "write"
        }
        async fn call(&self, name: &str, _: &str) -> CoreResult<String> {
            self.calls.lock().unwrap().push(name.into());
            if name == "write" {
                Err(CoreError::Tool("lost acknowledgement".into()))
            } else {
                Ok("read".into())
            }
        }
    }
    let host = Batch::default();
    let clock = Probe {
        fail: "none",
        writes: AtomicUsize::new(0),
    };
    let driver = AgentLoopDriver {
        model: &host,
        tools: &host,
        pipeline: &ToolExecutionPipeline::default(),
        spill: None,
        hooks: &clock,
        clock: &clock,
        max_steps_per_turn: 4,
    };
    let header = EpochHeader {
        provider: "local".into(),
        model: "test".into(),
        reasoning_effort: None,
        max_tokens: None,
        tool_names: host.list_tools(),
    };
    let step = ToolStep::from_definitions(
        header
            .tool_names
            .iter()
            .map(|n| ToolDefinition::name_only(n))
            .collect(),
        &["read", "list"],
    );
    let mut session = SessionLog::new("history");
    for turn in [1, 2] {
        if turn == 2 {
            session = SessionLog::from_events("history", session.events().to_vec(), 0).unwrap();
            session
                .append(
                    Event::PluginCustom {
                        plugin_id: "agistack.agent-runtime".into(),
                        event_type: "operation.bound.v1".into(),
                        payload: serde_json::json!({"turn":2,"parent":{"turn":1}}),
                    },
                    2,
                    None,
                    vec![],
                    "",
                    false,
                )
                .unwrap();
        }
        enqueue_session_input(
            &mut session,
            InboxTarget::NextTurn,
            QueuedInput {
                message_id: format!("m{turn}"),
                content: vec![ContentBlock::Text {
                    text: "check".into(),
                }],
                source: MessageSource::User,
            },
            1,
        )
        .unwrap();
        let outcome = futures::executor::block_on(driver.run_turn(
            &mut session,
            turn,
            &header,
            &step,
            CostBudget::default(),
        ))
        .unwrap();
        assert_eq!(outcome.reason, TurnEndReason::Completed);
    }
    assert_eq!(
        *host.calls.lock().unwrap(),
        ["write", "read", "list", "read", "list"]
    );
    assert_eq!(session.iter_events().filter(|e| matches!(&e.payload,
        Event::ToolResult {error:Some(err),..} if err.code=="TOOL_REPLAY_BLOCKED" && !err.outcome_unknown())).count(),3);
    assert_eq!(
        session
            .iter_events()
            .filter(|e| matches!(&e.payload,
        Event::PluginCustom{event_type,..} if event_type=="tool.dispatch.v1"))
            .count(),
        5
    );
}
