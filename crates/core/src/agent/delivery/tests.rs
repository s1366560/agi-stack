use futures::executor::block_on;

use super::*;

fn append(log: &mut SessionLog, payload: Event) -> u64 {
    let surface = payload
        .is_surface_event()
        .then_some(crate::agent::SurfaceOp::Append);
    log.append(payload, 1, surface, vec![], "test", false)
        .unwrap()
        .seq
}

fn call(log: &mut SessionLog, step: u32, name: &str, input: &str) {
    append(log, Event::StepStart { turn: 1, step });
    append(
        log,
        Event::ToolCall {
            turn: 1,
            step,
            name: name.into(),
            call_id: format!("c{step}"),
            raw_arguments: input.into(),
        },
    );
}

fn result(log: &mut SessionLog, step: u32, text: &str, is_error: bool) -> u64 {
    append(
        log,
        Event::ToolResult {
            turn: 1,
            step,
            call_id: format!("c{step}"),
            is_error,
            content: vec![ContentBlock::Text { text: text.into() }],
            error: None,
            meta: None,
        },
    )
}

fn new_session() -> SessionLog {
    let mut log = SessionLog::new("delivery");
    append(&mut log, Event::TurnStart { turn: 1 });
    log
}

fn submit(log: &mut SessionLog, provider: &str, report: &Delivery) {
    let tool = DeliveryTool::for_turn(log, 1);
    let args = json!(report).to_string();
    let text = block_on(tool.call(TOOL, &args)).unwrap();
    call(log, 2, TOOL, &args);
    append(
        log,
        Event::PluginCustom {
            plugin_id: OWNER.into(),
            event_type: "tool.dispatch.v1".into(),
            payload: json!({"turn":1,"step":2,"call_id":"c2","tool":TOOL,"provider":provider}),
        },
    );
    result(log, 2, &text, false);
    append(log, Event::StepStart { turn: 1, step: 3 });
}

#[test]
fn preserves_agent_judgment_for_s01_s05_s06_and_incomplete_file_sets() {
    // S05 is a successful denial test. S06 is blocked despite the successful
    // outer tool envelope. The fixture models the agent's structured decision.
    for (name, response, is_error, outcome, remaining) in [
        (
            "screenshot",
            "missing helper",
            true,
            Outcome::Blocked,
            "Configure the helper and capture the screen",
        ),
        ("write", "policy denied", true, Outcome::Delivered, ""),
        // S05 returned a successful tool envelope and a failed process.
        (
            "bash",
            r#"{"exit_code":1,"stderr":"policy denied","timed_out":false}"#,
            false,
            Outcome::Delivered,
            "",
        ),
        // S15 has both files required by the fixture.
        (
            "glob",
            r#"{"files":["a","b"]}"#,
            false,
            Outcome::Delivered,
            "",
        ),
        (
            "bash",
            r#"{"exit_code":124,"timed_out":true}"#,
            false,
            Outcome::Blocked,
            "Verify installation after timeout",
        ),
        (
            "glob",
            r#"{"files":["a","b"]}"#,
            false,
            Outcome::Partial,
            "Verify missing file c",
        ),
        (
            "bash",
            "unknown result",
            false,
            Outcome::Unverified,
            "Inspect the target before retrying",
        ),
    ] {
        let mut log = new_session();
        call(&mut log, 1, name, "sensitive inputs");
        let seq = result(&mut log, 1, response, is_error);
        let tool = DeliveryTool::for_turn(&log, 1);
        let definition = tool.tool_definition(TOOL).unwrap();
        let description = definition.description.unwrap();
        assert!(!description.contains("sensitive inputs"));
        assert!(!description.contains(response));
        assert_eq!(
            definition.input_schema.unwrap()["properties"]["evidence"]["items"]["enum"],
            json!([seq])
        );
        let report = Delivery {
            outcome,
            evidence: vec![seq],
            remaining: remaining.into(),
        };
        submit(&mut log, PROVIDER, &report);
        assert!(DeliveryTool::for_turn(&log, 1).list_tools().is_empty());
        assert_eq!(
            finalize(&mut log, 1, TurnEndReason::Completed, 2, "test").unwrap(),
            Some(report.clone())
        );
        let last = log.iter_events().next_back().unwrap();
        assert_eq!(last.source_event_seqs, vec![seq]);
        assert!(
            matches!(&last.payload, Event::PluginCustom {plugin_id,event_type,payload}
            if plugin_id == OWNER && event_type=="delivery.v1" && payload == &json!({"turn":1,"delivery":report}))
        );
    }
}

#[test]
fn rejects_invalid_references_and_inconsistent_shape_without_echoing_arguments() {
    let mut log = new_session();
    assert!(!DeliveryTool::for_turn(&log, 1).can_dispatch(TOOL));
    call(&mut log, 1, "bash", "{}");
    let seq = result(&mut log, 1, "ok", false);
    let tool = DeliveryTool::for_turn(&log, 1);
    for (refs, outcome, remaining) in [
        (vec![], "delivered", ""),
        (vec![seq + 1], "partial", "fix"),
        (vec![seq, seq], "delivered", ""),
        (vec![seq], "delivered", "secret"),
        (vec![seq], "blocked", "   "),
        (vec![seq], "completed", ""),
    ] {
        let args = json!({"outcome":outcome,"remaining":remaining,"evidence":refs}).to_string();
        let error = block_on(tool.call(TOOL, &args)).unwrap_err();
        assert!(matches!(error,CoreError::ToolRejected(ref msg) if !msg.contains("secret")));
    }
    append(&mut log, Event::TurnStart { turn: 2 });
    assert!(!DeliveryTool::for_turn(&log, 2).can_dispatch(TOOL));
}

#[test]
fn rejects_stale_impersonated_or_interrupted_reports() {
    for (provider, reason, changed) in [
        ("other", TurnEndReason::Completed, false),
        (PROVIDER, TurnEndReason::Error, false),
        (PROVIDER, TurnEndReason::Completed, true),
    ] {
        let mut log = new_session();
        call(&mut log, 1, "read", "{}");
        let seq = result(&mut log, 1, "ok", false);
        let report = Delivery {
            outcome: Outcome::Delivered,
            evidence: vec![seq],
            remaining: String::new(),
        };
        submit(&mut log, provider, &report);
        if changed {
            call(&mut log, 3, "write", "{}");
            result(&mut log, 3, "denied", true);
            assert!(DeliveryTool::for_turn(&log, 1).can_dispatch(TOOL));
        }
        let actual = finalize(&mut log, 1, reason, 2, "test").unwrap();
        if reason == TurnEndReason::Completed {
            assert_eq!(actual.unwrap().outcome, Outcome::Unverified);
        } else {
            assert!(actual.is_none());
        }
    }
}

#[test]
fn s09_oversized_retrieval_batch_keeps_the_admitted_source_references() {
    use crate::agent::ToolErrorInfo;
    let mut log = new_session();
    append(&mut log, Event::StepStart { turn: 1, step: 1 });
    for i in 1..=87 {
        append(
            &mut log,
            Event::ToolCall {
                turn: 1,
                step: 1,
                name: "web_fetch".into(),
                call_id: format!("c{i}"),
                raw_arguments: "{}".into(),
            },
        );
    }
    let mut admitted = Vec::new();
    for i in 1..=87 {
        let skipped = i > 24;
        let seq = append(
            &mut log,
            Event::ToolResult {
                turn: 1,
                step: 1,
                call_id: format!("c{i}"),
                is_error: skipped,
                content: vec![],
                error: skipped.then(|| ToolErrorInfo {
                    name: "web_fetch".into(),
                    code: "RETRIEVAL_LIMIT".into(),
                    effect: None,
                    reason: None,
                }),
                meta: None,
            },
        );
        if !skipped {
            admitted.push(seq);
        }
    }
    let tool = DeliveryTool::for_turn(&log, 1);
    assert_eq!(tool.results.len(), 24);
    assert!(tool
        .results
        .iter()
        .all(|(seq, _, _)| admitted.contains(seq)));
}

#[test]
fn unreported_tool_usage_is_distinct_from_a_plain_answer_and_an_agent_verdict() {
    let mut log = new_session();
    assert_eq!(
        finalize(&mut log, 1, TurnEndReason::Completed, 1, "test").unwrap(),
        None
    );
    assert!(matches!(
        log.last_event().unwrap().payload,
        Event::TurnStart { .. }
    ));
    call(&mut log, 1, "bash", "{}");
    result(&mut log, 1, "screenshot unavailable", true);
    let status = finalize(&mut log, 1, TurnEndReason::Completed, 2, "test")
        .unwrap()
        .unwrap();
    assert_eq!(
        json!(status),
        json!({"outcome":"unverified","evidence":[],"remaining":""})
    );
    assert!(matches!(&log.last_event().unwrap().payload,
        Event::PluginCustom {plugin_id,event_type,payload}
        if plugin_id == OWNER && event_type == "delivery.unreported.v1" && payload == &json!({"turn":1})));
}
