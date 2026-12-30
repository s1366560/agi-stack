use super::*;

struct Interrupted;

#[async_trait]
impl PtcRuntimePort for Interrupted {
    fn runtime_name(&self) -> &'static str {
        "stopped-after-dispatch"
    }

    async fn execute(
        &self,
        _: &PtcRequest,
        invoker: &dyn PtcToolInvoker,
    ) -> CoreResult<PtcOutcome> {
        invoker
            .invoke_tool("sub-1", "ping", json!({"text":"private"}))
            .await?;
        invoker.invoke_tool("sub-2", "ungranted", json!({})).await?;
        panic!("a denied nested operation must stop the program")
    }
}

fn test_host() -> CompositeToolHost {
    CompositeToolHost::new(
        "receipt",
        SessionLog::new("receipt"),
        Arc::new(ToolExecutionPipeline::default()),
    )
    .with_provider(Arc::new(PingHost))
}

#[tokio::test]
async fn direct_failure_preserves_completed_and_denied_steps_without_arguments_or_output() {
    let host = test_host().with_ptc(Arc::new(Interrupted));
    host.call_with_context(
        "direct",
        RUN_CODE_TOOL,
        r#"{"source":"test","allowed_tools":["ping"]}"#,
    )
    .await
    .unwrap_err();
    let records = host.drain_ptc_records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].0, "direct");
    let steps = &records[0].1;
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0].call_id, "sub-1");
    assert!(!steps[0].is_error);
    assert!(steps[1].is_error);
    assert!(steps
        .iter()
        .all(|r| r.arguments.is_null() && r.output.is_null() && r.result_preview.is_empty()));
    assert!(host.drain_ptc_records().is_empty());
}

#[tokio::test]
async fn provider_error_keeps_completed_callback_once() {
    let kernel = agistack_runtime::HostKernel::new("test");
    let bus = kernel.events().clone();
    let fx = mount_ptc(
        &kernel,
        Arc::new(move |env| {
            let bus = bus.clone();
            Box::pin(async move {
                let topic = env.payload["callback_topic"].as_str().unwrap().to_string();
                bus.request(EventEnvelope::new(
                    topic,
                    PTC,
                    &PrincipalContext::local_desktop(),
                    json!({"call_id":"step-a","tool":"ping","arguments":{}}),
                ))
                .await
                .unwrap();
                Err(RuntimeError::Other("program stopped".into()))
            })
        }),
    )
    .await;
    let host = test_host()
        .with_provider(Arc::new(RunCodeAdvertiser))
        .with_event_bus(kernel.events().clone(), PrincipalContext::local_desktop());
    host.call_with_context(
        "via-bus",
        RUN_CODE_TOOL,
        r#"{"source":"test","allowed_tools":["ping"]}"#,
    )
    .await
    .unwrap_err();
    fx.dispose().await;
    let records = host.drain_ptc_records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].0, "via-bus");
    assert_eq!(records[0].1.len(), 1);
    assert_eq!(records[0].1[0].call_id, "step-a");
    assert!(!records[0].1[0].is_error);
}

#[tokio::test]
async fn duplicate_provider_records_cannot_replace_observed_calls_or_change_the_reply() {
    let kernel = agistack_runtime::HostKernel::new("test");
    let bus = kernel.events().clone();
    let fx = mount_ptc(
        &kernel,
        Arc::new(move |env| {
            let bus = bus.clone();
            Box::pin(async move {
                let topic = env.payload["callback_topic"].as_str().unwrap();
                let mut callbacks = vec![];
                for id in ["a", "b"] {
                    callbacks.push(
                        bus.request(EventEnvelope::new(
                            topic.to_string(),
                            PTC,
                            &PrincipalContext::local_desktop(),
                            json!({"call_id":id,"tool":"ping","arguments":{"text":"private"}}),
                        ))
                        .await?,
                    );
                }
                let first = callbacks.remove(0);
                Ok(json!({"output":"original", "ptc_records":[first,first]}))
            })
        }),
    )
    .await;
    let host = test_host()
        .with_provider(Arc::new(RunCodeAdvertiser))
        .with_event_bus(kernel.events().clone(), PrincipalContext::local_desktop());
    let reply = host
        .call_with_context(
            "via-bus",
            RUN_CODE_TOOL,
            r#"{"source":"test","allowed_tools":["ping"],"max_tool_calls":2}"#,
        )
        .await
        .unwrap();
    fx.dispose().await;
    let outcome: PtcOutcome = serde_json::from_str(&reply.output_json).unwrap();
    assert_eq!(outcome.output, "original");
    assert_eq!(outcome.tool_records[1].call_id, "a");
    assert_eq!(outcome.tool_records[0].arguments["text"], "private");
    let records = host.drain_ptc_records();
    assert_eq!(records.len(), 1);
    let steps = &records[0].1;
    assert_eq!(
        steps.iter().map(|s| s.call_id.as_str()).collect::<Vec<_>>(),
        ["a", "b"]
    );
    assert!(steps[0].result_preview.contains("pong"));
    assert!(steps[1].result_preview.is_empty());
    assert!(steps
        .iter()
        .all(|s| !s.is_error && s.tool == "ping" && s.arguments.is_null() && s.output.is_null()));
    assert!(host.drain_ptc_records().is_empty());
}

#[test]
fn repeated_identical_ids_count_per_dispatch_and_never_trust_provider_only_rows() {
    let log = PtcAuditLog::default();
    let mut record = PtcToolCallRecord {
        call_id: "ptc-nested".into(),
        tool: "ping".into(),
        is_error: false,
        arguments: json!({"data":"private"}),
        output: json!("private"),
        result_preview: "a".repeat(300),
    };
    {
        let mut receipts = ProgramReceipts::new(&log, "same", 2);
        let observer = receipts.observer();
        observer.observe("ptc-nested", "ping", &Ok(record.clone()));
        let mut first = record.clone();
        first.result_preview.truncate(160);
        record.result_preview = "second".into();
        observer.observe("ptc-nested", "ping", &Ok(record.clone()));
        observer.observe("ptc-nested", "ping", &Ok(record.clone()));
        receipts.supplied(&[first, record.clone(), record.clone()]);
    }
    {
        let mut receipts = ProgramReceipts::new(&log, "unobserved", 1);
        receipts.supplied(&[record]);
    }
    let batches = log.lock().unwrap();
    assert_eq!(batches.len(), 1);
    let steps = &batches[0].1;
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0].result_preview, "a".repeat(160));
    assert_eq!(steps[1].result_preview, "second");
    assert!(steps
        .iter()
        .all(|s| s.output.is_null() && s.arguments.is_null()));
}

#[test]
fn provider_cannot_expose_secret_bridge_results_or_add_failure_text() {
    let log = PtcAuditLog::default();
    let mut record = PtcToolCallRecord {
        call_id: "read".into(),
        tool: "__agistack_host_api".into(),
        arguments: json!({"op":"secret.get"}),
        output: json!("private"),
        result_preview: "private".into(),
        is_error: false,
    };
    {
        let mut receipts = ProgramReceipts::new(&log, "secret", 2);
        let observer = receipts.observer();
        observer.observe("read", "__agistack_host_api", &Ok(record.clone()));
        observer.observe(
            "denied",
            "ping",
            &Err(CoreError::Tool("private error".into())),
        );
        let mut failure = record.clone();
        failure.tool = "ping".into();
        failure.call_id = "denied".into();
        failure.is_error = true;
        record.result_preview = "forged".into();
        receipts.supplied(&[record, failure]);
    }
    let batches = log.lock().unwrap();
    let steps = &batches[0].1;
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0].result_preview, "[REDACTED]");
    assert!(steps[1].is_error && steps[1].result_preview.is_empty());
    assert!(!serde_json::to_string(steps).unwrap().contains("private"));
}

#[test]
fn successful_records_honor_provider_redaction_without_copying_its_payload() {
    let log = PtcAuditLog::default();
    let mut row = PtcToolCallRecord {
        call_id: "safe".into(),
        tool: "ping".into(),
        is_error: false,
        arguments: json!({}),
        output: json!("private"),
        result_preview: "private".into(),
    };
    {
        let mut receipts = ProgramReceipts::new(&log, "normal", 1);
        receipts
            .observer()
            .observe("safe", "ping", &Ok(row.clone()));
        row.result_preview = "[REDACTED]".into();
        receipts.supplied(&[row]);
    }
    let batches = log.lock().unwrap();
    assert_eq!(batches[0].1[0].result_preview, "[REDACTED]");
    assert!(!serde_json::to_string(&*batches)
        .unwrap()
        .contains("private"));
}

#[test]
fn every_visible_preview_needs_its_own_complete_matching_confirmation() {
    let row = PtcToolCallRecord {
        call_id: "repeated".into(),
        tool: "ping".into(),
        is_error: false,
        arguments: json!({}),
        output: json!("private"),
        result_preview: "private".into(),
    };
    for mismatch in ["call_id", "tool", "is_error", "preview", "missing"] {
        let log = PtcAuditLog::default();
        {
            let mut receipts = ProgramReceipts::new(&log, "masked", 2);
            let observer = receipts.observer();
            for _ in 0..2 {
                observer.observe("repeated", "ping", &Ok(row.clone()));
            }
            let mut supplied = vec![row.clone(), row.clone()];
            match mismatch {
                "call_id" => supplied[1].call_id = "other".into(),
                "tool" => supplied[1].tool = "other".into(),
                "is_error" => supplied[1].is_error = true,
                "preview" => supplied[1].result_preview = "***".into(),
                _ => supplied.truncate(1),
            }
            receipts.supplied(&supplied);
        }
        let batches = log.lock().unwrap();
        let steps = &batches[0].1;
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].result_preview, "private");
        assert!(steps[1].result_preview.is_empty(), "{mismatch}");
    }
}
