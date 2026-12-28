//! Regression tests verifying non-default agent presets are preserved across
//! parked, post-restart, and chained `ask_user` continuations (Codex P2).
use super::*;
use agistack_core::agent::session::{ContentBlock, DerivedRole};
use agistack_core::ports::CoreResult;
use agistack_core::{DerivedModelMessage, EpochHeader, ModelStepOutput, StopReason, ToolCallSpec};
use agistack_harness::{
    AgentPreset, HarnessConfig, HarnessRuntime, PermissionPreset, PresetCatalog,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

const STRICT_PRESET_ID: &str = "custom:strict-reviewer";
const STRICT_MODEL: &str = "strict-reviewer-model";
const STRICT_MAX_TOKENS: u32 = 1234;

fn strict_catalog() -> Arc<PresetCatalog> {
    let mut catalog = PresetCatalog::builtin_default();
    let mut strict = AgentPreset::fallback_default();
    strict.id = STRICT_PRESET_ID.into();
    strict.name = "strict-reviewer".into();
    strict.display_name = "Strict Reviewer".into();
    strict.model = STRICT_MODEL.into();
    strict.max_tokens = Some(STRICT_MAX_TOKENS);
    strict.max_iterations = 7;
    strict.allowed_tools = vec!["ask_user".into()];
    strict.can_spawn = false;
    catalog.insert(strict);
    Arc::new(catalog)
}

type SeenHeader = (String, Option<u32>);

struct PresetObservingAskModel {
    seen_headers: Arc<Mutex<Vec<SeenHeader>>>,
    ask_turns: AtomicUsize,
    max_asks: usize,
}

impl PresetObservingAskModel {
    fn new(max_asks: usize) -> Self {
        Self {
            seen_headers: Arc::new(Mutex::new(Vec::new())),
            ask_turns: AtomicUsize::new(0),
            max_asks,
        }
    }
}

#[async_trait::async_trait]
impl SurfaceModelPort for PresetObservingAskModel {
    async fn generate_step(
        &self,
        h: &EpochHeader,
        messages: &[DerivedModelMessage],
    ) -> CoreResult<ModelStepOutput> {
        self.seen_headers
            .lock()
            .unwrap()
            .push((h.model.clone(), h.max_tokens));
        let last_user_text = messages
            .iter()
            .rev()
            .find(|m| m.role == DerivedRole::User)
            .and_then(|m| {
                m.content.iter().find_map(|b| match b {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
            })
            .unwrap_or_default();

        if last_user_text.contains("plain turn") {
            return Ok(ModelStepOutput {
                content: vec![ContentBlock::Text {
                    text: "plain ack".into(),
                }],
                tool_calls: vec![],
                stream: vec![],
                usage: None,
                stop_reason: Some(StopReason::EndTurn),
                resolved_route: None,
            });
        }

        let ask_idx = self.ask_turns.fetch_add(1, Ordering::SeqCst);
        if ask_idx < self.max_asks {
            let call_id = format!("ask-preset-{}", ask_idx + 1);
            return Ok(ModelStepOutput {
                content: vec![],
                tool_calls: vec![ToolCallSpec {
                    call_id,
                    name: "ask_user".into(),
                    raw_arguments: serde_json::json!({
                        "question": format!("Confirm strict step {}", ask_idx + 1),
                        "options": ["Proceed strictly", "Abort"],
                    })
                    .to_string(),
                }],
                stream: vec![],
                usage: None,
                stop_reason: Some(StopReason::ToolUse),
                resolved_route: None,
            });
        }

        Ok(ModelStepOutput {
            content: vec![ContentBlock::Text {
                text: format!("Done with model={} reply={last_user_text}", h.model),
            }],
            tool_calls: vec![],
            stream: vec![],
            usage: None,
            stop_reason: Some(StopReason::EndTurn),
            resolved_route: None,
        })
    }
}

async fn boot_preset_stack(
    dir: &Path,
    db_path: &Path,
    model: Arc<dyn SurfaceModelPort>,
) -> (HostKernel, Arc<PluginManager>, Arc<HarnessRuntime>) {
    let sqlite = SqliteStore::open(db_path).unwrap();
    let sessions: Arc<dyn SessionPersistencePort> = Arc::new(sqlite.sessions());
    let kernel = HostKernel::new("cloud");
    kernel.attach_journal_port(Arc::new(sqlite.journal()));
    kernel.attach_identity_port(Arc::new(Members));

    let harness = HarnessRuntime::new(
        HarnessConfig {
            default_permission_preset: PermissionPreset::WorkspaceWrite,
            approval_inline_park_timeout_ms: Some(10),
            ..HarnessConfig::default()
        },
        sessions,
        model,
    )
    .with_presets(strict_catalog())
    .with_event_bus(kernel.events().clone())
    .into_arc();

    let pm = PluginManager::new(
        "cloud",
        dir,
        kernel.clone(),
        Arc::new(WasmtimePtcRuntime::new()),
    );
    pm.register_native_plugin(TestLlmCapabilityFactory::passthrough());
    pm.register_native_plugin(Arc::new(AgentRuntimeFactory::new(
        Arc::clone(&harness),
        PermissionPreset::WorkspaceWrite.as_str().to_string(),
    )));
    pm.bootstrap_all(&[LLM_PLUGIN_ID.into(), AGENT_RUNTIME_PLUGIN_ID.into()])
        .await;
    (kernel, pm, harness)
}

#[tokio::test]
async fn parked_and_post_restart_chained_ask_user_preserve_non_default_preset() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("preset-ask-user.sqlite");
    let p = make_principal("tenant-a", "member");
    let sid = "sess-ask-preset-preserve";

    // Boot 1: Turn 1 uses default preset (sets session header to default),
    // then Turn 2 overrides with `custom:strict-reviewer` and parks on ask_user #1.
    let model1 = Arc::new(PresetObservingAskModel::new(2));
    let (kernel1, _pm1, harness1) = boot_preset_stack(
        tmp.path(),
        &db,
        Arc::clone(&model1) as Arc<dyn SurfaceModelPort>,
    )
    .await;

    let (st1, body1) = call_route(
        &kernel1,
        AGENT_RUNTIME_PLUGIN_ID,
        "POST",
        &format!("/sessions/{sid}/messages"),
        BTreeMap::new(),
        p.clone(),
        Some(json!({ "operation_id": "op-t1-default", "message": "plain turn" })),
    )
    .await;
    assert_eq!(st1, 200, "turn 1 failed: {body1}");

    let (st2, body2) = call_route(
        &kernel1,
        AGENT_RUNTIME_PLUGIN_ID,
        "POST",
        &format!("/sessions/{sid}/messages"),
        BTreeMap::new(),
        p.clone(),
        Some(json!({
            "operation_id": "op-t2-strict",
            "message": "review with strict preset",
            "preset_id": STRICT_PRESET_ID,
        })),
    )
    .await;
    assert_eq!(st2, 200, "turn 2 failed: {body2}");
    assert_eq!(body2["status"], "awaiting_user");

    let (_, ap1_body) = call_route(
        &kernel1,
        AGENT_RUNTIME_PLUGIN_ID,
        "GET",
        &format!("/sessions/{sid}/approvals"),
        BTreeMap::new(),
        p.clone(),
        None,
    )
    .await;
    let ap1 = &ap1_body[0];
    assert_eq!(ap1["call_id"], "ask-preset-1");
    let ap1_ms = ap1["created_at_ms"].as_i64().unwrap();

    // Answer parked ask_user #1 -> Turn 3 MUST keep STRICT_MODEL / STRICT_MAX_TOKENS
    // and parks on chained ask_user #2.
    let (st3, body3) = call_route(
        &kernel1,
        AGENT_RUNTIME_PLUGIN_ID,
        "POST",
        &format!("/sessions/{sid}/approvals/ask-preset-1"),
        BTreeMap::new(),
        p.clone(),
        Some(json!({
            "operation_id": "op-t3-ans1",
            "decision": "answer",
            "text": "Proceed strictly",
            "expected_turn": 2,
            "expected_approval_ms": ap1_ms,
        })),
    )
    .await;
    assert_eq!(st3, 200, "turn 3 answer failed: {body3}");
    assert_eq!(body3["status"], "awaiting_user");

    let seen1 = model1.seen_headers.lock().unwrap().clone();
    assert_eq!(
        seen1.len(),
        3,
        "expected 3 model steps in boot 1: {seen1:?}"
    );
    assert_ne!(seen1[0].0, STRICT_MODEL, "turn 1 should use default model");
    assert_eq!(
        seen1[1],
        (STRICT_MODEL.to_string(), Some(STRICT_MAX_TOKENS)),
        "turn 2 must use strict preset"
    );
    assert_eq!(
        seen1[2],
        (STRICT_MODEL.to_string(), Some(STRICT_MAX_TOKENS)),
        "parked continuation turn 3 must preserve strict preset"
    );

    drop(harness1);
    kernel1.dispose().await;

    // Boot 2 (post-restart): Answer chained parked ask_user #2 from Turn 3 ->
    // Turn 4 MUST STILL preserve STRICT_MODEL / STRICT_MAX_TOKENS!
    let model2 = Arc::new(PresetObservingAskModel::new(0));
    let (kernel2, _pm2, _harness2) = boot_preset_stack(
        tmp.path(),
        &db,
        Arc::clone(&model2) as Arc<dyn SurfaceModelPort>,
    )
    .await;

    let (_, ap2_body) = call_route(
        &kernel2,
        AGENT_RUNTIME_PLUGIN_ID,
        "GET",
        &format!("/sessions/{sid}/approvals"),
        BTreeMap::new(),
        p.clone(),
        None,
    )
    .await;
    let ap2 = &ap2_body[0];
    assert_eq!(ap2["call_id"], "ask-preset-2");
    let ap2_ms = ap2["created_at_ms"].as_i64().unwrap();

    let (st4, body4) = call_route(
        &kernel2,
        AGENT_RUNTIME_PLUGIN_ID,
        "POST",
        &format!("/sessions/{sid}/approvals/ask-preset-2"),
        BTreeMap::new(),
        p.clone(),
        Some(json!({
            "operation_id": "op-t4-ans2",
            "decision": "answer",
            "text": "Proceed strictly again",
            "expected_turn": 3,
            "expected_approval_ms": ap2_ms,
        })),
    )
    .await;
    assert_eq!(st4, 200, "turn 4 post-restart answer failed: {body4}");
    assert_eq!(body4["status"], "completed");

    let seen2 = model2.seen_headers.lock().unwrap().clone();
    assert_eq!(
        seen2,
        vec![(STRICT_MODEL.to_string(), Some(STRICT_MAX_TOKENS))],
        "post-restart chained continuation turn 4 must preserve strict preset"
    );
    kernel2.dispose().await;
}

#[tokio::test]
async fn trimmed_answer_decision_gets_message_id_and_resumes_parked_prompt() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("trimmed-answer.sqlite");
    let p = make_principal("tenant-a", "member");
    let sid = "sess-ask-trimmed-decision";

    let model = Arc::new(PresetObservingAskModel::new(1));
    let (kernel, _pm, harness) = boot_preset_stack(
        tmp.path(),
        &db,
        Arc::clone(&model) as Arc<dyn SurfaceModelPort>,
    )
    .await;

    let (st1, body1) = call_route(
        &kernel,
        AGENT_RUNTIME_PLUGIN_ID,
        "POST",
        &format!("/sessions/{sid}/messages"),
        BTreeMap::new(),
        p.clone(),
        Some(json!({ "operation_id": "op-trim-ask", "message": "ask question" })),
    )
    .await;
    assert_eq!(st1, 200, "turn 1 failed: {body1}");
    assert_eq!(body1["status"], "awaiting_user");

    let (_, ap_body) = call_route(
        &kernel,
        AGENT_RUNTIME_PLUGIN_ID,
        "GET",
        &format!("/sessions/{sid}/approvals"),
        BTreeMap::new(),
        p.clone(),
        None,
    )
    .await;
    let ap = &ap_body[0];
    let ap_ms = ap["created_at_ms"].as_i64().unwrap();

    // Send whitespace-padded " answer " which policy::prepare accepts and normalizes.
    let (st2, body2) = call_route(
        &kernel,
        AGENT_RUNTIME_PLUGIN_ID,
        "POST",
        &format!("/sessions/{sid}/approvals/ask-preset-1"),
        BTreeMap::new(),
        p.clone(),
        Some(json!({
            "operation_id": "op-trim-reply",
            "decision": " answer ",
            "text": "Proceed strictly",
            "expected_turn": 1,
            "expected_approval_ms": ap_ms,
        })),
    )
    .await;
    assert_eq!(st2, 200, "trimmed answer failed: {body2}");
    assert_eq!(body2["status"], "completed");
    assert_eq!(
        body2["message_id"], "op-op-trim-reply",
        "trimmed answer decision must receive op-<id> message_id: {body2}"
    );

    let log = harness.load_session(sid).await.unwrap();
    let has_bound = log.events().iter().any(|ev| {
        matches!(
            &ev.payload,
            SessionEventPayload::PluginCustom {
                event_type,
                payload,
                ..
            } if event_type == "operation.bound.v1" && payload["message"] == "op-op-trim-reply"
        )
    });
    assert!(
        has_bound,
        "trimmed answer continuation must bind operation.bound.v1 with its message_id"
    );
    kernel.dispose().await;
}
