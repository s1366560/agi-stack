//! PR-2A tests covering 45s default turn TTL, `Sessions` quota enforcement (create + fork),
//! and `MonthlyModelTokens` enforcement at turn entry AND mid-turn before Step 2 (D-4),
//! verifying uncached input+output vs `count_cache_tokens: true` without double-counting.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agistack_adapters_mem::InMemorySessionPersistence;
use agistack_core::agent::loop_driver::{ModelStepOutput, SurfaceModelPort};
use agistack_core::agent::session::{
    ContentBlock, EpochHeader, StopReason, TokenUsage, ToolCallSpec,
};
use agistack_core::ports::{CoreError, CoreResult, ToolHost};
use agistack_core::tool_definition::ToolDefinition;
use agistack_core::DerivedModelMessage;
use async_trait::async_trait;
use serde_json::json;

use crate::runtime::turn_quota::{
    ModelTokenUsageRecord, TurnQuotaLease, TurnQuotaPort, TurnQuotaRejection,
    DEFAULT_TURN_QUOTA_TTL_MS,
};
use crate::runtime::{HarnessConfig, HarnessRuntime};

#[derive(Default)]
struct BudgetState {
    session_limit: Option<u64>,
    sessions_used: u64,
    active_session_res: BTreeMap<String, String>,
    session_commits: usize,
    session_releases: usize,
    token_limit: Option<u64>,
    count_cache_tokens: bool,
    tokens_used: u64,
    recorded_steps: Vec<ModelTokenUsageRecord>,
    seq: u64,
}

#[derive(Clone, Default)]
struct BudgetQuotaPort {
    state: Arc<Mutex<BudgetState>>,
}

impl BudgetQuotaPort {
    fn new(session_limit: Option<u64>, token_limit: Option<u64>, count_cache_tokens: bool) -> Self {
        Self {
            state: Arc::new(Mutex::new(BudgetState {
                session_limit,
                token_limit,
                count_cache_tokens,
                ..Default::default()
            })),
        }
    }
}

#[async_trait]
impl TurnQuotaPort for BudgetQuotaPort {
    async fn reserve_turn(
        &self,
        _tenant_id: &str,
        _resource_ref: &str,
        _idempotency_key: &str,
        ttl_ms: i64,
    ) -> Result<TurnQuotaLease, TurnQuotaRejection> {
        let mut g = self.state.lock().unwrap();
        g.seq += 1;
        Ok(TurnQuotaLease {
            reservation_id: format!("turn-{}", g.seq),
            lease_expires_at_ms: chrono::Utc::now().timestamp_millis() + ttl_ms,
        })
    }

    async fn renew_turn_reservation(
        &self,
        _tenant_id: &str,
        reservation_id: &str,
        ttl_ms: i64,
    ) -> Result<TurnQuotaLease, TurnQuotaRejection> {
        Ok(TurnQuotaLease {
            reservation_id: reservation_id.to_string(),
            lease_expires_at_ms: chrono::Utc::now().timestamp_millis() + ttl_ms,
        })
    }

    async fn release_turn_reservation(&self, _reservation_id: &str) {}

    async fn reserve_session(
        &self,
        _tenant_id: &str,
        session_id: &str,
        _idempotency_key: &str,
    ) -> Result<Option<String>, TurnQuotaRejection> {
        let mut g = self.state.lock().unwrap();
        let active = g.active_session_res.len() as u64;
        if let Some(limit) = g.session_limit {
            if g.sessions_used + active + 1 > limit {
                return Err(TurnQuotaRejection::QuotaExceeded {
                    message: format!("sessions quota exceeded (limit {limit})"),
                    limit,
                });
            }
        }
        g.seq += 1;
        let id = format!("sres-{}", g.seq);
        g.active_session_res
            .insert(id.clone(), session_id.to_string());
        Ok(Some(id))
    }

    async fn commit_quota_reservation(
        &self,
        reservation_id: &str,
    ) -> Result<(), TurnQuotaRejection> {
        let mut g = self.state.lock().unwrap();
        if g.active_session_res.remove(reservation_id).is_some() {
            g.sessions_used += 1;
            g.session_commits += 1;
        }
        Ok(())
    }

    async fn release_quota_reservation(&self, reservation_id: &str) {
        let mut g = self.state.lock().unwrap();
        if g.active_session_res.remove(reservation_id).is_some() {
            g.session_releases += 1;
        }
    }

    async fn check_monthly_token_budget(&self, _tenant_id: &str) -> Result<(), TurnQuotaRejection> {
        let g = self.state.lock().unwrap();
        if let Some(limit) = g.token_limit {
            if g.tokens_used >= limit {
                return Err(TurnQuotaRejection::QuotaExceeded {
                    message: format!(
                        "monthly_model_tokens quota exceeded ({}/{limit})",
                        g.tokens_used
                    ),
                    limit,
                });
            }
        }
        Ok(())
    }

    async fn record_model_token_usage(
        &self,
        record: ModelTokenUsageRecord,
    ) -> Result<(), TurnQuotaRejection> {
        let mut g = self.state.lock().unwrap();
        let mut billable = record.input_tokens.saturating_add(record.output_tokens);
        if g.count_cache_tokens {
            billable = billable
                .saturating_add(record.cache_read_tokens)
                .saturating_add(record.cache_creation_tokens);
        }
        g.tokens_used = g.tokens_used.saturating_add(billable);
        g.recorded_steps.push(record);
        Ok(())
    }
}

struct NoopPingTool;

#[async_trait]
impl ToolHost for NoopPingTool {
    fn list_tools(&self) -> Vec<String> {
        vec!["ping".into()]
    }

    fn tool_definition(&self, name: &str) -> Option<ToolDefinition> {
        (name == "ping")
            .then(|| ToolDefinition::new("ping", "Ping test tool", json!({ "type": "object" })))
    }

    fn tool_risk(&self, _name: &str) -> agistack_core::agent::tool_pipeline::ToolRiskMetadata {
        agistack_core::agent::tool_pipeline::ToolRiskMetadata::read_only()
    }

    async fn call(&self, _tool: &str, _input_json: &str) -> CoreResult<String> {
        Ok("pong".into())
    }
}

struct TwoStepUsageModel {
    calls: AtomicUsize,
    step1_usage: TokenUsage,
    step2_usage: TokenUsage,
}

#[async_trait]
impl SurfaceModelPort for TwoStepUsageModel {
    async fn generate_step(
        &self,
        _header: &EpochHeader,
        _messages: &[DerivedModelMessage],
    ) -> CoreResult<ModelStepOutput> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            Ok(ModelStepOutput {
                content: vec![ContentBlock::Text {
                    text: "calling ping".into(),
                }],
                tool_calls: vec![ToolCallSpec {
                    call_id: "call-1".into(),
                    name: "ping".into(),
                    raw_arguments: "{}".into(),
                }],
                stream: vec![],
                usage: Some(self.step1_usage.clone()),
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
                usage: Some(self.step2_usage.clone()),
                stop_reason: Some(StopReason::EndTurn),
                resolved_route: None,
            })
        }
    }
}

#[test]
fn default_turn_quota_ttl_is_45_seconds() {
    assert_eq!(DEFAULT_TURN_QUOTA_TTL_MS, 45_000);
}

#[tokio::test]
async fn sessions_quota_enforces_create_and_fork_limits_without_double_charging() {
    let persistence = Arc::new(InMemorySessionPersistence::new());
    let model = Arc::new(TwoStepUsageModel {
        calls: AtomicUsize::new(0),
        step1_usage: TokenUsage::default(),
        step2_usage: TokenUsage::default(),
    });
    let quota = Arc::new(BudgetQuotaPort::new(Some(2), None, false));
    let rt = HarnessRuntime::new(HarnessConfig::default(), persistence, model)
        .with_tool_provider(Arc::new(NoopPingTool))
        .with_turn_quota(quota.clone());

    assert!(rt
        .create_session_header_if_absent_for_tenant("s-1", "acme", None, None, None)
        .await
        .unwrap());
    rt.send_message_with_attachments_for_tenant("s-1", "acme", "seed", None, &[])
        .await
        .unwrap();
    // Re-creating existing session returns false and does not consume quota.
    assert!(!rt
        .create_session_header_if_absent_for_tenant("s-1", "acme", None, None, None)
        .await
        .unwrap());
    assert!(rt
        .create_session_header_if_absent_for_tenant("s-2", "acme", None, None, None)
        .await
        .unwrap());

    // Third session hits Sessions cap -> TurnQuotaExceeded.
    let err = rt
        .create_session_header_if_absent_for_tenant("s-3", "acme", None, None, None)
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::TurnQuotaExceeded(_)));

    // Forking also respects Sessions cap -> TurnQuotaExceeded.
    let fork_err = rt
        .fork_session_for_tenant("s-1", "s-1-fork", "acme")
        .await
        .unwrap_err();
    assert!(
        matches!(fork_err, CoreError::TurnQuotaExceeded(_)),
        "expected TurnQuotaExceeded on fork, got: {fork_err:?}"
    );

    let g = quota.state.lock().unwrap();
    assert_eq!(g.sessions_used, 2);
    assert_eq!(g.session_commits, 2);
    assert!(g.active_session_res.is_empty());
}

#[tokio::test]
async fn monthly_model_tokens_enforces_turn_entry_and_mid_turn_step2_and_cache_policy() {
    // Case 1: Turn-entry rejection when monthly budget is already exhausted (0 LLM calls).
    {
        let persistence = Arc::new(InMemorySessionPersistence::new());
        let model = Arc::new(TwoStepUsageModel {
            calls: AtomicUsize::new(0),
            step1_usage: TokenUsage::default(),
            step2_usage: TokenUsage::default(),
        });
        let quota = Arc::new(BudgetQuotaPort::new(None, Some(100), false));
        quota.state.lock().unwrap().tokens_used = 100;
        let rt = HarnessRuntime::new(HarnessConfig::default(), persistence, model.clone())
            .with_turn_quota(quota);
        rt.create_session_header_if_absent_for_tenant("s-entry", "acme", None, None, None)
            .await
            .unwrap();
        let err = rt
            .send_message_with_attachments_for_tenant("s-entry", "acme", "hello", None, &[])
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::TurnQuotaExceeded(_)));
        assert_eq!(model.calls.load(Ordering::SeqCst), 0);
    }

    // Case 2: Default billing (`count_cache_tokens = false`):
    // Step 1 emits prompt_tokens=150 (100 cached + 20 cache_write + 30 uncached), completion=50.
    // Billable = 30 + 50 = 80. With budget=100, Step 2 proceeds and succeeds!
    {
        let persistence = Arc::new(InMemorySessionPersistence::new());
        let model = Arc::new(TwoStepUsageModel {
            calls: AtomicUsize::new(0),
            step1_usage: TokenUsage {
                prompt_tokens: 150,
                completion_tokens: 50,
                cached_tokens: 100,
                cache_write_tokens: 20,
            },
            step2_usage: TokenUsage {
                prompt_tokens: 15,
                completion_tokens: 5,
                cached_tokens: 0,
                cache_write_tokens: 0,
            },
        });
        let quota = Arc::new(BudgetQuotaPort::new(None, Some(100), false));
        let rt = HarnessRuntime::new(HarnessConfig::default(), persistence, model.clone())
            .with_tool_provider(Arc::new(NoopPingTool))
            .with_turn_quota(quota.clone());
        rt.create_session_header_if_absent_for_tenant("s-default", "acme", None, None, None)
            .await
            .unwrap();
        let res = rt
            .send_message_with_attachments_for_tenant("s-default", "acme", "run ping", None, &[])
            .await
            .unwrap();
        assert_eq!(res.final_text.as_deref(), Some("done"));
        assert_eq!(model.calls.load(Ordering::SeqCst), 2);
        let g = quota.state.lock().unwrap();
        assert_eq!(g.recorded_steps.len(), 2);
        assert_eq!(g.recorded_steps[0].input_tokens, 30);
        assert_eq!(g.recorded_steps[0].output_tokens, 50);
        assert_eq!(g.recorded_steps[0].cache_read_tokens, 100);
        assert_eq!(g.recorded_steps[0].cache_creation_tokens, 20);
        assert_eq!(g.tokens_used, 100);
    }

    // Case 3: Mid-turn Step 2 termination when `count_cache_tokens = true`:
    // Same Step 1 usage now charges 30 + 50 + 100 + 20 = 200 >= 100 -> Step 2 blocked before LLM!
    {
        use agistack_core::SessionPersistencePort;
        let persistence = Arc::new(InMemorySessionPersistence::new());
        let model = Arc::new(TwoStepUsageModel {
            calls: AtomicUsize::new(0),
            step1_usage: TokenUsage {
                prompt_tokens: 150,
                completion_tokens: 50,
                cached_tokens: 100,
                cache_write_tokens: 20,
            },
            step2_usage: TokenUsage::default(),
        });
        let quota = Arc::new(BudgetQuotaPort::new(None, Some(100), true));
        let rt = HarnessRuntime::new(HarnessConfig::default(), persistence.clone(), model.clone())
            .with_tool_provider(Arc::new(NoopPingTool))
            .with_turn_quota(quota.clone());
        rt.create_session_header_if_absent_for_tenant("s-cache", "acme", None, None, None)
            .await
            .unwrap();
        let err = rt
            .send_message_with_attachments_for_tenant("s-cache", "acme", "run ping", None, &[])
            .await
            .unwrap_err();
        assert!(
            matches!(err, CoreError::Harness(ref msg) if msg.starts_with("QUOTA_EXCEEDED:")),
            "mid-turn Step 2 exhaustion must return CoreError::Harness(\"QUOTA_EXCEEDED: ...\") instead of pre-dispatch TurnQuotaExceeded, got: {err:?}"
        );
        assert_eq!(
            model.calls.load(Ordering::SeqCst),
            1,
            "Step 2 must be blocked before calling the provider again"
        );
        assert_eq!(quota.state.lock().unwrap().tokens_used, 200);
        let events = persistence.load_events("s-cache").await.unwrap();
        assert!(
            events.iter().any(|ev| matches!(
                ev.payload,
                agistack_core::agent::session::SessionEventPayload::ToolResult { .. }
            )),
            "Step 1 side effects must remain persisted after mid-turn Step 2 quota exhaustion"
        );
        assert!(
            events.iter().any(|ev| matches!(
                ev.payload,
                agistack_core::agent::session::SessionEventPayload::AssistantAttempt {
                    failure_code: Some(ref code),
                    ..
                } if code == "QUOTA_EXCEEDED"
            )),
            "Step 2 AssistantAttempt must record failure_code = QUOTA_EXCEEDED"
        );
    }
}

#[tokio::test]
async fn fresh_subagent_spawn_enforces_sessions_quota() {
    use agistack_core::SessionPersistencePort;

    let persistence = Arc::new(InMemorySessionPersistence::new());
    let model = Arc::new(TwoStepUsageModel {
        calls: AtomicUsize::new(0),
        step1_usage: TokenUsage::default(),
        step2_usage: TokenUsage::default(),
    });
    let quota = Arc::new(BudgetQuotaPort::new(Some(2), None, false));
    let rt = Arc::new(
        HarnessRuntime::new(HarnessConfig::default(), persistence.clone(), model)
            .with_tool_provider(Arc::new(NoopPingTool))
            .with_turn_quota(quota.clone()),
    );

    assert!(rt
        .create_session_header_if_absent_for_tenant("s-parent", "acme", None, None, None)
        .await
        .unwrap());
    // Seed parent session so subagent spawn has a valid parent log.
    rt.send_message_with_attachments_for_tenant("s-parent", "acme", "seed", None, &[])
        .await
        .unwrap();

    // First fresh subagent consumes the 2nd session slot and succeeds.
    let mut req1 =
        crate::subagent_tools::SubagentSpawnRequest::simple("s-parent", "child 1", None, 1);
    req1.mode = agistack_core::agent::subagent::SubagentMode::Spawn;
    let first = rt
        .spawn_subagent_managed(req1, Some("acme"))
        .await
        .expect("first fresh subagent should fit within max_sessions=2");
    assert!(persistence
        .read_header(&first.child_session_id)
        .await
        .unwrap()
        .is_some());

    // Second fresh subagent exceeds max_sessions=2 -> TurnQuotaExceeded with zero leaked slots.
    let mut req2 =
        crate::subagent_tools::SubagentSpawnRequest::simple("s-parent", "child 2", None, 1);
    req2.mode = agistack_core::agent::subagent::SubagentMode::Spawn;
    let second_err = rt
        .spawn_subagent_managed(req2, Some("acme"))
        .await
        .unwrap_err();
    assert!(
        matches!(second_err, CoreError::TurnQuotaExceeded(_)),
        "expected TurnQuotaExceeded on fresh subagent spawn over cap, got: {second_err:?}"
    );
    let g = quota.state.lock().unwrap();
    assert_eq!(g.sessions_used, 2);
    assert_eq!(g.session_commits, 2);
    assert!(g.active_session_res.is_empty());
}

#[tokio::test]
async fn provider_usage_on_output_limit_is_billed_once_before_any_recovery() {
    struct CutOff;
    #[async_trait]
    impl SurfaceModelPort for CutOff {
        async fn generate_step(
            &self,
            _: &EpochHeader,
            _: &[DerivedModelMessage],
        ) -> CoreResult<ModelStepOutput> {
            Err(CoreError::OutputLimit(TokenUsage {
                prompt_tokens: 150,
                cached_tokens: 100,
                cache_write_tokens: 20,
                completion_tokens: 8192,
            }))
        }
    }
    let quota = Arc::new(BudgetQuotaPort::new(None, Some(8200), false));
    let rt = HarnessRuntime::new(
        HarnessConfig::default(),
        Arc::new(InMemorySessionPersistence::new()),
        Arc::new(CutOff),
    )
    .with_turn_quota(quota.clone());
    rt.create_session_header_if_absent_for_tenant("s-cut", "acme", None, None, None)
        .await
        .unwrap();
    let error = rt
        .send_message_with_attachments_for_tenant("s-cut", "acme", "hello", None, &[])
        .await
        .unwrap_err();
    assert!(error.to_string().contains("OUTPUT_LIMIT"));
    let state = quota.state.lock().unwrap();
    assert_eq!(state.tokens_used, 8222);
    assert_eq!(state.recorded_steps.len(), 1);
}
