//! A real QuickJS program invokes an in-memory provider, never the network.
use super::*;
use agistack_core::agent::delivery::{Outcome, TOOL};

struct Web(AtomicUsize);

#[async_trait]
impl ToolHost for Web {
    fn list_tools(&self) -> Vec<String> {
        vec!["web_fetch".into()]
    }
    fn tool_definition(&self, name: &str) -> Option<ToolDefinition> {
        (name == "web_fetch").then(|| ToolDefinition::name_only(name))
    }
    fn tool_risk(&self, _: &str) -> ToolRiskMetadata {
        ToolRiskMetadata::read_only()
    }
    async fn call(&self, name: &str, _: &str) -> CoreResult<String> {
        assert_eq!(name, "web_fetch");
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"status":200,"truncated":false,"body":"sample"}).to_string())
    }
}

struct Collect(AtomicUsize);

#[async_trait]
impl SurfaceModelPort for Collect {
    async fn generate_step(
        &self,
        header: &EpochHeader,
        messages: &[DerivedModelMessage],
    ) -> CoreResult<ModelStepOutput> {
        let (id, name, args) = match self.0.fetch_add(1, Ordering::SeqCst) {
            0 => (
                "source",
                "web_fetch",
                json!({"url":"https://example.org/","max_bytes":262144}),
            ),
            1 => (
                "program",
                "run_code",
                json!({
                    "allowed_tools":["web_fetch"],
                    "source": r#"
                    for (let i=0; i<8; i++) {
                        try { await tools.web_fetch({url: 'https://example.org/' + i, max_bytes: 262144}); }
                        catch (_) { break; }
                    }
                    return true;
                "#
                }),
            ),
            2 => {
                assert_eq!(header.tool_names, [TOOL]);
                let source = messages
                    .iter()
                    .find(|m| m.call_id.as_deref() == Some("source"))
                    .unwrap();
                assert!(!source.is_error);
                (
                    "status",
                    TOOL,
                    json!({"outcome":"partial","evidence":[source.seq],"remaining":"Verify outstanding sources"}),
                )
            }
            3 => {
                assert!(header.tool_names.is_empty());
                return Ok(ModelStepOutput {
                    content: vec![ContentBlock::Text {
                        text: "Partial sample only".into(),
                    }],
                    stop_reason: Some(StopReason::EndTurn),
                    ..Default::default()
                });
            }
            _ => unreachable!(),
        };
        Ok(ModelStepOutput {
            tool_calls: vec![ToolCallSpec {
                call_id: id.into(),
                name: name.into(),
                raw_arguments: args.to_string(),
            }],
            stop_reason: Some(StopReason::ToolUse),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn s09_shared_limit_across_steps_and_quickjs_preserves_partial_delivery() {
    let web = Arc::new(Web(AtomicUsize::new(0)));
    let runtime = HarnessRuntime::new(
        HarnessConfig {
            use_llm_compaction_summarizer: false,
            default_permission_preset: PermissionPreset::FullAccess,
            ..Default::default()
        },
        Arc::new(InMemorySessionPersistence::new()),
        Arc::new(Collect(AtomicUsize::new(0))),
    )
    .with_tool_provider(web.clone())
    .with_ptc(Arc::new(WasmtimePtcRuntime::new()));
    let result = runtime
        .send_message("s09", "Collect sources", None)
        .await
        .unwrap();
    assert_eq!(web.0.load(Ordering::SeqCst), 8);
    assert_eq!(result.reason, TurnEndReason::Completed);
    let delivery = result.delivery.unwrap();
    assert_eq!(delivery.outcome, Outcome::Partial);
    let events = runtime.load_events_range("s09", 0, None).await.unwrap();
    let budget = events
        .iter()
        .find(|event| {
            matches!(
                &event.payload,
                SessionEventPayload::PluginCustom { event_type, payload, .. }
                    if event_type == "retrieval.budget.v1"
                        && payload["reason"] == "bytes"
                        && payload["fetches"] == 8
            )
        })
        .unwrap();
    assert_eq!(budget.source_event_seqs.len(), 8);
    assert!(budget.source_event_seqs.contains(&delivery.evidence[0]));
}
