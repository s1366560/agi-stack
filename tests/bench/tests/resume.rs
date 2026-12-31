//! Exercise both the journal race and the real driver replay guard. No
//! network or external applications participate in these measurements.
use agistack_core::{
    enqueue_session_input, fold_session_inbox,
    ports::{Clock, CoreError, CoreResult, ToolHost},
    tool_definition::ToolDefinition,
    AgentLoopDriver, ContentBlock, CostBudget, DerivedModelMessage, EpochHeader, InboxTarget,
    MessageSource, ModelStepOutput, NoopLoopHook, QueuedInput, SessionEventPayload as Event,
    SessionLog, StaticToolStepProvider, StopReason, SurfaceModelPort, ToolCallSpec,
    ToolExecutionPipeline, ToolStep, TurnEndReason, TurnRunOptions,
};
use agistack_runtime::journal::{JournalBatch, JournalEntry, JournalQuery, ScopedJournal};
use agistack_storage_sqlite::SqliteStore;
use async_trait::async_trait;
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

const RECEIPT: &str = "operation.v1";
const INPUT: &str = "operation.input.v1";
const SAMPLES: i64 = 128;
const MAX_P95: Duration = Duration::from_millis(50);

fn reservation(rev: i64, channel: &str, writer: &str) -> JournalBatch {
    let row = |category: &str, body: String| JournalEntry {
        category: category.into(),
        seq: rev + 1,
        channel: channel.into(),
        item: format!("session-{rev}"),
        body,
    };
    JournalBatch {
        expected_revision: rev,
        body: "{}".into(),
        append: vec![
            row(
                RECEIPT,
                serde_json::json!({"attempt":writer,"status":"accepted"}).to_string(),
            ),
            row(INPUT, "x".repeat(4096)),
        ],
        ..Default::default()
    }
}

#[derive(Default)]
struct Work {
    requests: AtomicUsize,
    writes: AtomicUsize,
}

impl Clock for Work {
    fn now_ms(&self) -> i64 {
        100
    }
}

#[async_trait]
impl ToolHost for Work {
    fn list_tools(&self) -> Vec<String> {
        vec!["write".into()]
    }
    fn dispatch_provider(&self, _: &str) -> String {
        "bench".into()
    }
    async fn call(&self, _: &str, arguments: &str) -> CoreResult<String> {
        let actual: serde_json::Value = serde_json::from_str(arguments).unwrap();
        let next = self.writes.fetch_add(1, Ordering::SeqCst);
        assert_eq!(actual["part"], next, "duplicate or skipped write");
        Ok("recorded".into())
    }
}

#[async_trait]
impl SurfaceModelPort for Work {
    async fn generate_step(
        &self,
        _: &EpochHeader,
        _: &[DerivedModelMessage],
    ) -> CoreResult<ModelStepOutput> {
        let n = self.requests.fetch_add(1, Ordering::SeqCst);
        let call = |part: usize| ToolCallSpec {
            call_id: format!("call-{n}-{part}"),
            name: "write".into(),
            raw_arguments: format!(r#"{{"part":{part}}}"#),
        };
        let calls = match n {
            0 => (0..64).map(call).collect(),
            1 => return Err(CoreError::Llm("PROVIDER_FAILURE".into())),
            // A fresh provider call ID must not replay an existing write.
            2 => vec![call(37)],
            3 => vec![call(64)],
            4 => {
                return Ok(ModelStepOutput {
                    content: vec![ContentBlock::Text {
                        text: "ready".into(),
                    }],
                    stop_reason: Some(StopReason::EndTurn),
                    ..Default::default()
                })
            }
            _ => panic!("unexpected extra inference"),
        };
        Ok(ModelStepOutput {
            tool_calls: calls,
            stop_reason: Some(StopReason::ToolUse),
            ..Default::default()
        })
    }
}

#[tokio::test]
#[ignore = "release-mode measurements run via make bench"]
async fn resume_reconciles_late_children_and_dispatches_only_missing_work() {
    let header = EpochHeader {
        provider: "bench".into(),
        model: "offline".into(),
        reasoning_effort: None,
        max_tokens: None,
        tool_names: vec![],
    };
    let tools = ToolStep::from_definitions(vec![ToolDefinition::name_only("write")], &[]);
    let mut samples = Vec::new();
    for _ in 0..64 {
        let work = Work::default();
        let driver = AgentLoopDriver {
            model: &work,
            tools: &work,
            clock: &work,
            pipeline: &ToolExecutionPipeline::default(),
            spill: None,
            hooks: &NoopLoopHook,
            max_steps_per_turn: 8,
        };
        let mut log = SessionLog::new("files");
        enqueue_session_input(
            &mut log,
            InboxTarget::NextTurn,
            QueuedInput {
                message_id: "request".into(),
                source: MessageSource::User,
                content: vec![ContentBlock::Text {
                    text: "write parts".into(),
                }],
            },
            1,
        )
        .unwrap();
        let failure = driver
            .run_turn(&mut log, 1, &header, &tools, CostBudget::default())
            .await;
        assert!(matches!(failure, Err(CoreError::Llm(_))));
        assert_eq!(work.writes.load(Ordering::SeqCst), 64);
        for id in ["a", "b", "c"] {
            enqueue_session_input(
                &mut log,
                InboxTarget::NextTurn,
                QueuedInput {
                    message_id: id.into(),
                    source: MessageSource::SubagentSettled {
                        sender_session_id: id.into(),
                        summary: "ok".into(),
                        stop_reason: "completed".into(),
                    },
                    content: vec![ContentBlock::Text { text: "ok".into() }],
                },
                101,
            )
            .unwrap();
        }
        let saved = log.events().to_vec();
        let start = Instant::now();
        let mut log = SessionLog::from_events("files", saved, 0).unwrap();
        log.append(
            Event::PluginCustom {
                plugin_id: "agistack.agent-runtime".into(),
                event_type: "operation.bound.v1".into(),
                payload: serde_json::json!({"turn":2,"parent":{"turn":1}}),
            },
            102,
            None,
            vec![],
            "bench",
            true,
        )
        .unwrap();
        let resumed = driver
            .run_admitted_turn(
                &mut log,
                TurnRunOptions {
                    turn: 2,
                    header: &header,
                    tool_step_provider: &StaticToolStepProvider(&tools),
                    budget: CostBudget::default(),
                    cancel: None,
                    max_parallel_tool_calls: 1,
                    generation_digest: "bench",
                    context_window: None,
                },
                true,
            )
            .await
            .unwrap();
        samples.push(start.elapsed());
        assert_eq!(resumed.reason, TurnEndReason::Completed);
        assert_eq!(work.writes.load(Ordering::SeqCst), 65);
        assert!(fold_session_inbox(&log).unwrap().next_turn.is_empty());
        assert_eq!(
            log.iter_events()
                .filter(|e| matches!(
                    &e.payload,
                    Event::UserMessage {
                        source: MessageSource::SubagentSettled { .. },
                        ..
                    }
                ))
                .count(),
            3
        );
    }
    samples.sort_unstable();
    let p95 = samples[samples.len() * 95 / 100];
    println!("Driver replay, 64 writes + 3 late reports + 1 new write, p95={p95:?}");
    assert!(p95 < MAX_P95, "driver replay p95={p95:?}");
}

async fn inspect(journal: &ScopedJournal, channel: &str) -> Vec<JournalEntry> {
    journal
        .page(
            "tenant",
            "owner",
            JournalQuery {
                category: RECEIPT.into(),
                second_category: Some(INPUT.into()),
                channel: channel.into(),
                through: i64::MAX,
                limit: 1024,
                ..Default::default()
            },
        )
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "release-mode measurements run via make bench"]
async fn concurrent_resume_reserves_one_successor_and_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("resume.sqlite");
    let open = || {
        ScopedJournal::owned(
            "agistack.agent-runtime",
            Arc::new(SqliteStore::open(&path).unwrap().journal()),
        )
    };
    let (manual, automatic) = (open(), open());
    let mut samples = Vec::new();
    for revision in 0..SAMPLES {
        let channel = format!("project:resume-{revision}");
        let start = Instant::now();
        let (a, b) = tokio::join!(
            manual.compare_and_append("tenant", "owner", reservation(revision, &channel, "manual")),
            automatic.compare_and_append(
                "tenant",
                "owner",
                reservation(revision, &channel, "auto")
            ),
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_ne!(a, b, "exactly one reservation must commit");
        let (left, right) = tokio::join!(inspect(&manual, &channel), inspect(&automatic, &channel));
        samples.push(start.elapsed());
        for rows in [left, right] {
            assert_eq!(rows.len(), 2);
            assert!(rows
                .iter()
                .all(|r| r.seq == revision + 1 && r.item == format!("session-{revision}")));
            let winner = rows.iter().find(|r| r.category == RECEIPT).unwrap();
            let receipt: serde_json::Value = serde_json::from_str(&winner.body).unwrap();
            assert_eq!(receipt["attempt"], if a { "manual" } else { "auto" });
            assert!(rows
                .iter()
                .any(|r| r.category == INPUT && r.body.len() == 4096));
        }
    }
    drop((manual, automatic));
    let reopened = open();
    let last = format!("project:resume-{}", SAMPLES - 1);
    assert!(!reopened
        .compare_and_append(
            "tenant",
            "owner",
            reservation(SAMPLES - 1, &last, "late-ack")
        )
        .await
        .unwrap());
    assert_eq!(
        reopened.load("tenant", "owner").await.unwrap().unwrap().0,
        SAMPLES
    );
    assert_eq!(inspect(&reopened, "").await.len(), (SAMPLES * 2) as usize);
    samples.sort_unstable();
    let p95 = samples[samples.len() * 95 / 100];
    println!("SQLite resume race and readback, {SAMPLES} samples, p95={p95:?}");
    assert!(p95 < MAX_P95, "resume race p95={p95:?}");
}
