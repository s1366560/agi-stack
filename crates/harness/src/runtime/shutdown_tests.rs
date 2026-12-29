//! TDD tests for [`HarnessRuntime::cancel_and_drain_active_turns`].

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agistack_adapters_mem::InMemorySessionPersistence;
use agistack_core::agent::loop_driver::{ModelStepOutput, SurfaceModelPort};
use agistack_core::agent::session::{
    ContentBlock, DerivedModelMessage, EpochHeader, StopReason, ToolCallSpec,
};
use agistack_core::agent::tool_pipeline::ToolRiskMetadata;
use agistack_core::ports::{CoreResult, ToolHost};
use agistack_core::tool_definition::ToolDefinition;
use async_trait::async_trait;
use serde_json::json;
use tokio::sync::Notify;

use crate::guards::PermissionPreset;
use crate::runtime::turn_quota::{TurnQuotaLease, TurnQuotaPort, TurnQuotaRejection};
use crate::runtime::{HarnessConfig, HarnessRuntime};

struct CountingTurnQuotaPort {
    active: Arc<AtomicUsize>,
    released: Arc<AtomicUsize>,
}

#[async_trait]
impl TurnQuotaPort for CountingTurnQuotaPort {
    async fn reserve_turn(
        &self,
        _tenant_id: &str,
        _session_id: &str,
        _attempt_id: &str,
        _ttl_ms: i64,
    ) -> Result<TurnQuotaLease, TurnQuotaRejection> {
        self.active.fetch_add(1, Ordering::SeqCst);
        Ok(TurnQuotaLease {
            reservation_id: format!("res-{}", uuid::Uuid::new_v4().simple()),
            lease_expires_at_ms: chrono::Utc::now().timestamp_millis() + 60_000,
        })
    }

    async fn renew_turn_reservation(
        &self,
        _tenant_id: &str,
        reservation_id: &str,
        _ttl_ms: i64,
    ) -> Result<TurnQuotaLease, TurnQuotaRejection> {
        Ok(TurnQuotaLease {
            reservation_id: reservation_id.to_string(),
            lease_expires_at_ms: chrono::Utc::now().timestamp_millis() + 60_000,
        })
    }

    async fn release_turn_reservation(&self, _reservation_id: &str) {
        self.active.fetch_sub(1, Ordering::SeqCst);
        self.released.fetch_add(1, Ordering::SeqCst);
    }
}

struct BlockingToolModel {
    entered: Arc<Notify>,
    step_count: AtomicUsize,
}

#[async_trait]
impl SurfaceModelPort for BlockingToolModel {
    async fn generate_step(
        &self,
        _header: &EpochHeader,
        _messages: &[DerivedModelMessage],
    ) -> CoreResult<ModelStepOutput> {
        let step = self.step_count.fetch_add(1, Ordering::SeqCst);
        if step == 0 {
            self.entered.notify_waiters();
            Ok(ModelStepOutput {
                content: vec![],
                tool_calls: vec![ToolCallSpec {
                    call_id: "slow-1".into(),
                    name: "slow_wait".into(),
                    raw_arguments: "{}".into(),
                }],
                stream: vec![],
                usage: None,
                stop_reason: Some(StopReason::ToolUse),
                resolved_route: None,
            })
        } else {
            Ok(ModelStepOutput {
                content: vec![ContentBlock::Text {
                    text: "done".into(),
                }],
                tool_calls: vec![],
                stream: vec![],
                usage: None,
                stop_reason: Some(StopReason::EndTurn),
                resolved_route: None,
            })
        }
    }
}

struct SlowTool {
    started: Arc<Notify>,
    hold_duration: Duration,
}

#[async_trait]
impl ToolHost for SlowTool {
    fn list_tools(&self) -> Vec<String> {
        vec!["slow_wait".into()]
    }

    fn tool_definition(&self, name: &str) -> Option<ToolDefinition> {
        (name == "slow_wait").then(|| {
            ToolDefinition::new(
                "slow_wait",
                "Slow tool for shutdown drain testing",
                json!({"type": "object", "properties": {}}),
            )
        })
    }

    fn tool_risk(&self, _name: &str) -> ToolRiskMetadata {
        ToolRiskMetadata::read_only()
    }

    async fn call(&self, _tool: &str, _input_json: &str) -> CoreResult<String> {
        self.started.notify_waiters();
        tokio::time::sleep(self.hold_duration).await;
        Ok("finished".into())
    }
}

#[tokio::test]
async fn cancel_and_drain_active_turns_cancels_in_flight_turn_and_releases_quota() {
    let store = Arc::new(InMemorySessionPersistence::new());
    let model_entered = Arc::new(Notify::new());
    let tool_started = Arc::new(Notify::new());
    let active_quota = Arc::new(AtomicUsize::new(0));
    let released_quota = Arc::new(AtomicUsize::new(0));

    let cfg = HarnessConfig {
        use_llm_compaction_summarizer: false,
        default_tool_timeout_ms: 30_000,
        default_permission_preset: PermissionPreset::FullAccess,
        ..HarnessConfig::default()
    };
    let harness = HarnessRuntime::new(
        cfg,
        store,
        Arc::new(BlockingToolModel {
            entered: Arc::clone(&model_entered),
            step_count: AtomicUsize::new(0),
        }),
    )
    .with_tool_provider(Arc::new(SlowTool {
        started: Arc::clone(&tool_started),
        hold_duration: Duration::from_secs(10),
    }))
    .with_turn_quota(Arc::new(CountingTurnQuotaPort {
        active: Arc::clone(&active_quota),
        released: Arc::clone(&released_quota),
    }))
    .into_arc();

    // No active turns -> returns { canceled: 0, remaining: 0 } immediately.
    assert_eq!(
        harness
            .cancel_and_drain_active_turns(Duration::from_millis(200))
            .await,
        crate::runtime::TurnDrainReport {
            canceled: 0,
            remaining: 0,
        }
    );

    let turn_harness = Arc::clone(&harness);
    let started_wait = tool_started.notified();
    let turn_task = tokio::spawn(async move {
        turn_harness
            .send_message("sess-drain-1", "trigger slow tool", None)
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), started_wait)
        .await
        .expect("slow tool must enter before shutdown cancel");
    assert_eq!(active_quota.load(Ordering::SeqCst), 1);

    let started = Instant::now();
    let report = harness
        .cancel_and_drain_active_turns(Duration::from_secs(3))
        .await;
    assert_eq!(
        report,
        crate::runtime::TurnDrainReport {
            canceled: 1,
            remaining: 0,
        }
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "turn should cancel and drain promptly instead of waiting 10s"
    );
    let _ = tokio::time::timeout(Duration::from_secs(1), turn_task)
        .await
        .expect("turn task must settle after drain");
    assert_eq!(
        active_quota.load(Ordering::SeqCst),
        0,
        "turn quota reservation must be released during drain"
    );
    assert_eq!(released_quota.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cancel_and_drain_active_turns_respects_bounded_timeout() {
    let store = Arc::new(InMemorySessionPersistence::new());
    let cfg = HarnessConfig {
        use_llm_compaction_summarizer: false,
        default_permission_preset: PermissionPreset::FullAccess,
        ..HarnessConfig::default()
    };
    let harness = HarnessRuntime::new(
        cfg,
        store,
        Arc::new(BlockingToolModel {
            entered: Arc::new(Notify::new()),
            step_count: AtomicUsize::new(0),
        }),
    )
    .into_arc();

    // Hold a session slot lock beyond the drain timeout to simulate an un-interruptible
    // critical section (for example, a stalled persistence flush).
    let (_slot, stuck_guard) = harness.actors.acquire_live_slot("sess-drain-timeout").await;

    let started = Instant::now();
    let report = harness
        .cancel_and_drain_active_turns(Duration::from_millis(120))
        .await;
    let elapsed = started.elapsed();
    assert_eq!(
        report,
        crate::runtime::TurnDrainReport {
            canceled: 1,
            remaining: 1,
        }
    );
    assert!(
        elapsed >= Duration::from_millis(100) && elapsed < Duration::from_millis(800),
        "drain must wait up to bounded timeout then return promptly (elapsed={elapsed:?})"
    );
    drop(stuck_guard);
}

#[tokio::test]
async fn cancel_and_drain_active_turns_wakes_approval_waiters_and_waits_for_locked_slots() {
    use crate::ApprovalDecision;

    let store = Arc::new(InMemorySessionPersistence::new());
    let cfg = HarnessConfig {
        use_llm_compaction_summarizer: false,
        default_permission_preset: PermissionPreset::WorkspaceWrite,
        ..HarnessConfig::default()
    };
    let harness = HarnessRuntime::new(
        cfg,
        store,
        Arc::new(BlockingToolModel {
            entered: Arc::new(Notify::new()),
            step_count: AtomicUsize::new(0),
        }),
    )
    .into_arc();

    // 1. Register a suspended approval waiter on a session with an existing slot and hold the
    //    slot lock briefly (simulating a pre-turn setup or parked approval turn).
    let sid = "sess-approval-locked";
    let (_slot, guard) = harness.actors.acquire_live_slot(sid).await;

    let rx = harness
        .approvals
        .register_waiter(sid, "call-1", "default", "bash");

    // Release the locked pre-turn slot shortly after drain begins.
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        drop(guard);
    });

    let report = harness
        .cancel_and_drain_active_turns(Duration::from_secs(2))
        .await;
    assert_eq!(
        report,
        crate::runtime::TurnDrainReport {
            canceled: 1,
            remaining: 0,
        }
    );

    // Waiter channel must have been woken/canceled immediately by shutdown drain.
    let waiter_res = tokio::time::timeout(Duration::from_millis(200), rx)
        .await
        .expect("approval waiter must resolve immediately on shutdown drain");
    assert!(
        matches!(waiter_res, Err(_) | Ok(ApprovalDecision::Deny { .. })),
        "expected canceled/denied approval waiter, got {waiter_res:?}"
    );
}

#[tokio::test]
async fn cancel_and_drain_active_turns_cancels_active_subagents() {
    use crate::SubagentSpawnRequest;
    use agistack_core::agent::subagent::SubagentStatus;

    let store = Arc::new(InMemorySessionPersistence::new());
    let tool_started = Arc::new(Notify::new());
    let cfg = HarnessConfig {
        use_llm_compaction_summarizer: false,
        default_tool_timeout_ms: 30_000,
        default_permission_preset: PermissionPreset::FullAccess,
        ..HarnessConfig::default()
    };
    let harness = HarnessRuntime::new(
        cfg,
        store,
        Arc::new(BlockingToolModel {
            entered: Arc::new(Notify::new()),
            step_count: AtomicUsize::new(0),
        }),
    )
    .with_tool_provider(Arc::new(SlowTool {
        started: Arc::clone(&tool_started),
        hold_duration: Duration::from_secs(10),
    }))
    .into_arc();

    assert!(harness
        .create_session_header_if_absent_for_tenant("parent-drain-1", "default", None, None, None)
        .await
        .unwrap());

    let mut req = SubagentSpawnRequest::simple("parent-drain-1", "run slow child tool", None, 1);
    req.wait = false;
    let started_wait = tool_started.notified();
    let outcome = harness
        .spawn_subagent_managed(req, Some("default"))
        .await
        .expect("spawn background subagent");
    tokio::time::timeout(Duration::from_secs(2), started_wait)
        .await
        .expect("subagent slow tool must start");

    let started = Instant::now();
    let report = harness
        .cancel_and_drain_active_turns(Duration::from_secs(3))
        .await;
    assert!(
        report.canceled >= 1,
        "expected at least 1 canceled active subagent turn, got {report:?}"
    );
    assert_eq!(
        report.remaining, 0,
        "subagent turn must drain cleanly on shutdown: {report:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "subagent must cancel promptly instead of waiting 10s"
    );

    // Wait briefly for child settlement to land in subagent tree.
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let list = harness
            .subagents
            .list_for_session_for_tenant("parent-drain-1", Some("default"));
        let child_settled = list
            .iter()
            .find(|r| r.child_session_id == outcome.child_session_id)
            .is_some_and(|r| r.status != SubagentStatus::Active);
        if child_settled || Instant::now() >= deadline {
            assert!(
                child_settled,
                "child subagent '{}' must leave Active state after shutdown drain: {list:?}",
                outcome.child_session_id
            );
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
