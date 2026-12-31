use super::*;
use crate::agent::{
    enqueue_session_input, AgentLoopDriver, ContentBlock, CostBudget, DerivedRole, EpochHeader,
    InboxTarget, LoopCancellation, MessageSource, ModelStepOutput, ModelStepRequest, NoopLoopHook,
    PtcToolInvoker, QueuedInput, StopReason, SurfaceModelPort, TokenUsage, ToolCallSpec,
    ToolExecutionPipeline, ToolPtcDispatch, ToolStep, TurnEndReason,
};
use crate::ports::{Clock, CoreError, CoreResult, ToolHost};
use crate::tool_definition::ToolDefinition;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
struct Sandbox {
    calls: AtomicUsize,
    now: AtomicUsize,
}

impl Clock for Sandbox {
    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst) as i64
    }
}

#[async_trait]
impl ToolHost for Sandbox {
    fn list_tools(&self) -> Vec<String> {
        vec!["web_fetch".into(), "report_delivery".into()]
    }
    async fn call(&self, tool: &str, _: &str) -> CoreResult<String> {
        if tool == "report_delivery" {
            return Ok("recorded".into());
        }
        let i = self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(response(i))
    }
}

// S09's 87 responses and 82 distinct URLs, with all four classes inside
// the first batch as well as when replaying the full legacy history.
fn response(i: usize) -> String {
    let (status, truncated) = match i % 87 {
        0..=8 => (403, false),
        9 => (429, false),
        20..=62 => (200, true),
        _ => (200, false),
    };
    json!({
        "status": status, "truncated": truncated,
        "url": format!("https://example.org/{}", i % 82),
        "body": "文".repeat(3000)
    })
    .to_string()
}

#[derive(Default)]
struct RetrievalModel {
    batch: usize,
    max_bytes: u32,
    prompt_tokens: u64,
    closing: bool,
    delivery: bool,
    fail_answer: bool,
}

#[async_trait]
impl SurfaceModelPort for RetrievalModel {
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
        _: &(dyn Fn(crate::agent::CompactStreamFrame) + Send + Sync),
        _: Option<&LoopCancellation>,
    ) -> CoreResult<ModelStepOutput> {
        if req.step == 1 {
            assert!(serde_json::to_string(req.messages)
                .unwrap()
                .contains("24 web_fetch"));
            return Ok(ModelStepOutput {
                tool_calls: (0..self.batch)
                    .map(|i| ToolCallSpec {
                        call_id: format!("source-{i}"),
                        name: "web_fetch".into(),
                        raw_arguments: json!({
                            "url": format!("https://example.org/{}", i % 82),
                            "max_bytes": self.max_bytes.saturating_sub((i / 82) as u32)
                        })
                        .to_string(),
                    })
                    .collect(),
                usage: Some(TokenUsage {
                    prompt_tokens: self.prompt_tokens,
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
        let payload = serde_json::to_string(req.messages).unwrap();
        assert_eq!(payload.contains("Retrieval limit reached"), self.closing);
        assert_eq!(
            req.tools.iter().any(|t| t.name == "web_fetch"),
            !self.closing
        );
        assert_eq!(
            req.header.tool_names.iter().any(|t| t == "web_fetch"),
            !self.closing
        );
        if self.closing {
            assert_eq!(req.messages[0].role, DerivedRole::System);
            assert!(req.tools.iter().all(|t| t.name == "report_delivery"));
            if self.prompt_tokens < MAX_TOKENS {
                assert!(payload.contains("403"));
            }
            if self.batch >= 24 {
                assert!(payload.contains("429"));
                assert!(payload.contains("https://example.org/11"));
                assert!(payload.contains("truncated"));
                assert!(payload.len() < 120_000);
            }
            if self.delivery && req.step == 2 {
                return Ok(ModelStepOutput {
                    tool_calls: vec![ToolCallSpec {
                        call_id: "report".into(),
                        name: "report_delivery".into(),
                        raw_arguments: "{}".into(),
                    }],
                    ..Default::default()
                });
            }
        }
        if self.fail_answer {
            return Err(CoreError::Llm("PROVIDER_FAILURE".into()));
        }
        Ok(ModelStepOutput {
            content: vec![ContentBlock::Text {
                text: "Only verified sources included".into(),
            }],
            stop_reason: Some(StopReason::EndTurn),
            ..Default::default()
        })
    }
}

fn run(model: RetrievalModel) -> (usize, SessionLog) {
    let host = Sandbox::default();
    let mut session = SessionLog::new("retrieval");
    enqueue_session_input(
        &mut session,
        InboxTarget::NextTurn,
        QueuedInput {
            message_id: "id".into(),
            content: vec![ContentBlock::Text {
                text: "Collect sources".into(),
            }],
            source: MessageSource::User,
        },
        0,
    )
    .unwrap();
    let step = ToolStep::from_definitions(
        host.list_tools()
            .into_iter()
            .map(ToolDefinition::name_only)
            .collect(),
        &[],
    );
    let driver = AgentLoopDriver {
        model: &model,
        tools: &host,
        pipeline: &ToolExecutionPipeline::default(),
        spill: None,
        clock: &host,
        hooks: &NoopLoopHook,
        max_steps_per_turn: 4,
    };
    let result = futures::executor::block_on(driver.run_turn(
        &mut session,
        1,
        &EpochHeader {
            provider: "stub".into(),
            model: "model".into(),
            tool_names: vec![],
            max_tokens: None,
            reasoning_effort: None,
        },
        &step,
        CostBudget::default(),
    ));
    if model.fail_answer {
        assert!(matches!(result, Err(CoreError::Llm(_))));
    } else {
        let result = result.unwrap();
        assert_eq!(result.reason, TurnEndReason::Completed);
        assert_eq!(result.steps_executed, if model.delivery { 3 } else { 2 });
    }
    assert_eq!(
        session
            .iter_events()
            .filter(|e| matches!(e.payload, Event::UserMessage { .. }))
            .count(),
        1
    );
    let limits = session.iter_events().filter(|event| {
        matches!(&event.payload, Event::PluginCustom {event_type, ..} if event_type == CLOSED)
    }).count();
    assert_eq!(limits, usize::from(model.closing));
    (host.calls.load(Ordering::SeqCst), session)
}

#[test]
fn s09_oversized_batch_reserves_fetches_and_reports_without_losing_originals() {
    let (calls, log) = run(RetrievalModel {
        batch: 87,
        max_bytes: 65536,
        prompt_tokens: 6000,
        closing: true,
        delivery: true,
        ..Default::default()
    });
    assert_eq!(calls, 24);
    assert_eq!(
        log.iter_events()
            .filter(|e| matches!(&e.payload, Event::ToolResult { is_error: true, .. }))
            .count(),
        63
    );
    assert!(log.iter_events().any(|e| {
        matches!(&e.payload, Event::ToolResult {content, ..}
            if matches!(&content[..], [ContentBlock::Text{text}] if text.len() > 9000))
    }));
}

#[test]
fn limit_by_requested_bytes_and_do_not_change_small_tasks() {
    assert_eq!(
        run(RetrievalModel {
            batch: 12,
            max_bytes: 262144,
            prompt_tokens: 1,
            closing: true,
            ..Default::default()
        })
        .0,
        8
    );
    assert_eq!(
        run(RetrievalModel {
            batch: 1,
            max_bytes: 1024,
            prompt_tokens: 1,
            closing: false,
            ..Default::default()
        })
        .0,
        1
    );
}

#[test]
fn s09_sources_survive_terminal_model_failure_before_the_limit() {
    let (calls, log) = run(RetrievalModel {
        batch: 21,
        max_bytes: 65536,
        prompt_tokens: 6044,
        fail_answer: true,
        ..Default::default()
    });
    assert_eq!(calls, 21);
    let progress = log.iter_events().find(|evt| {
        matches!(&evt.payload, Event::PluginCustom {event_type,..} if event_type == PROGRESS)
    }).unwrap();
    assert_eq!(progress.source_event_seqs.len(), 21);
    for seq in &progress.source_event_seqs {
        assert!(matches!(
            &log.event(*seq).unwrap().payload,
            Event::ToolResult {
                is_error: false,
                ..
            }
        ));
    }
    assert!(!format!("{:?}", progress.payload).contains("https://"));
    assert!(log.iter_events().any(|evt| matches!(
        &evt.payload,
        Event::TurnEnd {
            reason: TurnEndReason::Error,
            ..
        }
    )));
}

#[test]
fn before_next_dispatch_enforce_reported_tokens_and_elapsed_clock() {
    assert_eq!(
        run(RetrievalModel {
            batch: 1,
            max_bytes: 65536,
            prompt_tokens: MAX_TOKENS,
            closing: true,
            ..Default::default()
        })
        .0,
        0
    );
    let host = Arc::new(Sandbox::default());
    let pool = Arc::new(WebFetchBudget::new(host.clone()));
    let pipeline = pool.guard_pipeline(&ToolExecutionPipeline::default());
    let step = ToolStep::from_definitions(vec![ToolDefinition::name_only("web_fetch")], &[]);
    let ptc = ToolPtcDispatch::new(
        "s",
        &pipeline,
        &step,
        host.as_ref(),
        None,
        &["web_fetch".into()],
        32,
    );
    let fetch = || futures::executor::block_on(ptc.invoke_tool("", "web_fetch", json!({})));
    assert!(fetch().is_ok());
    host.now.store(MAX_WALL_MS as usize, Ordering::SeqCst);
    assert!(fetch().is_err());
    assert_eq!(host.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn direct_and_ptc_fetches_share_one_budget_across_batches() {
    let host = Sandbox::default();
    let pool = Arc::new(WebFetchBudget::default());
    let pipeline = ToolExecutionPipeline::default();
    let step = ToolStep::from_definitions(vec![ToolDefinition::name_only("web_fetch")], &[]);
    for i in 0..87 {
        let guarded = pool.guard_pipeline(&pipeline);
        let allowed = if i % 2 == 0 {
            let call = ToolCallSpec {
                call_id: format!("s{i}"),
                name: WEB.into(),
                raw_arguments: "{}".into(),
            };
            !futures::executor::block_on(guarded.execute_call("s", &call, &step, &host, None, None))
                .is_error
        } else {
            let ptc =
                ToolPtcDispatch::new("s", &guarded, &step, &host, None, &["web_fetch".into()], 32);
            futures::executor::block_on(ptc.invoke_tool("", WEB, json!({}))).is_ok()
        };
        assert_eq!(allowed, i < 24);
    }
    assert_eq!(host.calls.load(Ordering::SeqCst), 24);
}

mod projection;
