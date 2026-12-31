//! Common Agent protocol interpretation for standalone guests and pre-v3
//! continuations. Only events belonging to this private session and run count.
use agistack_bot_bridge::{
    progress_update, update, BotSourceFailure, MAX_BYTES, PROGRESS_PEER_MESSAGE,
    PROGRESS_PEER_TOOL_FAILED, PROGRESS_PEER_TOOL_FINISHED,
};
use serde_json::{json, Value};
pub(crate) mod activity;
pub(crate) mod failure;

pub(crate) const PROVIDER: &str = "agistack.agent-runtime";
pub(crate) const TARGETS: &str = "agent.command.targets";
pub(crate) const OPEN: &str = "agent.command.open_private";
pub(crate) const EVENTS: &str = "agent.session.events";
pub(crate) const SEND: &str = "agent.command.send_message";
pub(crate) const STEER: &str = "agent.command.steer_private";
pub(crate) const APPROVE: &str = "agent.command.resolve_approval";
pub(crate) const CANCEL: &str = "agent.command.cancel";
#[cfg(feature = "in-host")]
pub const TOPICS: [&str; 7] = [TARGETS, OPEN, EVENTS, SEND, STEER, APPROVE, CANCEL];

fn result(status: &str, reason: &str, text: &str) -> Value {
    match status {
        "completed" if reason == "completed" && !text.trim().is_empty() => {
            update("completed", text)
        }
        "cancelled" if reason == "aborted" => update("cancelled", text),
        "failed" if reason != "completed" => {
            update("failed", if text.is_empty() { reason } else { text })
        }
        _ => update("unknown", "The Agent did not return a complete result."),
    }
}

// A terminal event belongs to the original private session. An incomplete
// history is never a reason to send a replacement turn.
fn replay(events: &[Value]) -> Value {
    let mut answer = String::new();
    let mut end = "";
    let mut interrupted = false;
    let mut evidence = failure::Evidence::default();
    for event in events {
        let payload = &event["payload"];
        evidence.absorb(payload);
        match payload["type"].as_str() {
            Some("turn_start" | "user_message") => {
                answer.clear();
                end = "";
                interrupted = false;
            }
            Some("assistant_attempt") => interrupted = true,
            Some("assistant_message") => {
                interrupted = payload["data"]["interrupted"] == true;
                answer = payload["data"]["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|item| item["kind"] == "text")
                    .filter_map(|item| item["text"].as_str())
                    .collect();
            }
            Some("turn_end") => end = payload["data"]["reason"].as_str().unwrap_or(""),
            _ => {}
        }
    }
    if end == "awaiting_human" {
        return agistack_bot_bridge::missing_approval();
    }
    if interrupted && end == "completed" {
        return update("unknown", "The Agent response was interrupted.");
    }
    let status = crate::policy::process(
        "bridge.finish",
        json!({"reason":end,"has_text":!answer.trim().is_empty()}),
    )
    .unwrap_or(Value::Null);
    evidence.finish(status.as_str().unwrap_or_default(), end, &answer)
}

// A private session is stable across adapter restarts. A terminal answer
// belongs only to the run pinned by the original user input.
pub(crate) fn replay_for_run(events: &[Value], run_id: Option<&str>) -> Value {
    let Some(run) = run_id else {
        return replay(events);
    };
    let mut matched = false;
    for (seq, event) in events.iter().enumerate() {
        if event["seq"].as_u64() != Some(seq as u64) {
            return update("unknown", "Incomplete private Agent history");
        }
        let payload = &event["payload"];
        let data = &payload["data"];
        if payload["type"] == "inbox_spliced" && data["target"] == "next_turn" {
            for input in data["inserted"].as_array().into_iter().flatten() {
                if input["source"]["kind"] == "user" {
                    if matched || input["message_id"] != run {
                        return update("unknown", "Private Agent run mismatch");
                    }
                    matched = true;
                }
            }
        }
    }
    if !matched {
        return update("unknown", "Private Agent run not confirmed");
    }
    replay(events)
}

// A newer turn, stale reply or an unrelated private snapshot cannot supply a
// diagnostic for this command. Only copy validated facts, never replayed text.
pub(crate) fn command_source(
    snapshot: &Value,
    sid: &str,
    run_id: Option<&str>,
    reply: &Value,
) -> Option<BotSourceFailure> {
    if snapshot["session_id"] != sid || reply["session_id"] != sid {
        return None;
    }
    let events = snapshot["events"].as_array()?;
    let latest = events.iter().rev().map(|e| &e["payload"]).find(|p| {
        matches!(
            p["type"].as_str(),
            Some("turn_start" | "turn_end" | "user_message")
        )
    })?;
    if latest["type"] != "turn_end"
        || latest["data"]["turn"].as_u64()? != reply["turn"].as_u64()?
        || latest["data"]["reason"] != reply["reason"]
    {
        return None;
    }
    BotSourceFailure::from_receipt(&replay_for_run(events, run_id))
}

#[test]
fn replay_requires_a_terminal_event_for_the_latest_turn() {
    let mut log = vec![
        json!({"payload":{"type":"assistant_message","data":{"content":[{"kind":"text","text":"ok"}]}}}),
    ];
    assert_eq!(replay(&log)["status"], "unknown");
    log.push(json!({"payload":{"type":"turn_end","data":{"reason":"completed"}}}));
    assert_eq!(replay(&log)["text"], "ok");
    log[0]["payload"]["data"]["interrupted"] = json!(true);
    assert_eq!(replay(&log)["status"], "unknown");
    log.push(json!({"payload":{"type":"turn_start","data":{}}}));
    assert_eq!(replay(&log)["status"], "unknown");
}

#[test]
fn private_recovery_requires_the_original_run_and_contiguous_events() {
    let mut events = vec![
        json!({"seq":0,"payload":{"type":"inbox_spliced","data":{"target":"next_turn","inserted":[{"source":{"kind":"user"},"message_id":"run-a"}]}}}),
        json!({"seq":1,"payload":{"type":"assistant_message","data":{"content":[{"kind":"text","text":"finished"}]}}}),
        json!({"seq":2,"payload":{"type":"turn_end","data":{"reason":"completed"}}}),
    ];
    assert_eq!(replay_for_run(&events, Some("run-b"))["status"], "unknown");
    assert_eq!(
        replay_for_run(&events, Some("run-a"))["status"],
        "completed"
    );
    events[2]["seq"] = json!(4);
    assert_eq!(replay_for_run(&events, Some("run-a"))["status"], "unknown");
}

#[test]
fn historical_private_errors_keep_only_the_latest_structured_cause() {
    let attempt = json!({"payload":{"type":"assistant_attempt","data":{"failure_code":"PROVIDER_FAILURE","diagnostic_id":"LLM-0123456789abcdef01234567","stream":[{"text":"secret-content"}]}}});
    let failed = json!({"payload":{"type":"turn_end","data":{"reason":"error"}}});
    let tool = json!({"payload":{"type":"tool_result","data":{"is_error":true,"error":{"code":"EXECUTION_FAILED","reason":"private-path"}}}});
    let skipped = json!({"payload":{"type":"tool_result","data":{"is_error":true,"error":{"code":"TOOL_BATCH_SKIPPED"}}}});
    let v = replay(&[
        tool.clone(),
        skipped.clone(),
        attempt.clone(),
        failed.clone(),
    ]);
    assert_eq!(v["source_failure"]["code"], "PROVIDER_FAILURE");
    assert_eq!(
        v["source_failure"]["diagnostic_id"],
        "LLM-0123456789abcdef01234567"
    );
    assert!(!v.to_string().contains("secret-content"));
    let v = replay(&[tool, skipped, failed.clone()]);
    assert_eq!(v["source_failure"]["code"], "EXECUTION_FAILED");
    assert!(!v.to_string().contains("private-path"));
    let v = replay(&[attempt, json!({"payload":{"type":"turn_start"}}), failed]);
    assert!(v["source_failure"].is_null());
    let v = replay(&[json!({"payload":{"type":"turn_end","data":{"reason":"max_tokens"}}})]);
    assert_eq!(v["status"], "failed");
    assert_eq!(v["source_failure"]["code"], "OUTPUT_LIMIT");
}

#[test]
fn delegated_tool_errors_link_only_to_the_matching_public_tool_name() {
    for (name, code) in [
        ("run_code", "EXECUTION_FAILED"),
        ("web_fetch", "EXECUTION_FAILED"),
        ("run_code", "PTC_TIMEOUT"),
    ] {
        let result = replay(&[
            json!({"payload":{"type":"tool_result","data":{"is_error":false,"content":["secret"]}}}),
            json!({"payload":{"type":"tool_call","data":{"call_id":"a","name":name,"raw_arguments":"secret"}}}),
            json!({"payload":{"type":"tool_call","data":{"call_id":"b","name":"read"}}}),
            json!({"payload":{"type":"tool_result","data":{"step":3,"call_id":"a","is_error":true,"error":{"code":code,"reason":"secret"}}}}),
            json!({"payload":{"type":"tool_result","data":{"step":3,"call_id":"b","is_error":true,"error":{"code":"TOOL_BATCH_SKIPPED"}}}}),
            json!({"payload":{"type":"turn_end","data":{"reason":"error"}}}),
        ]);
        assert_eq!(result["source_failure"]["code"], code);
        assert_eq!(result["source_failure"]["tool"], name);
        assert_eq!(result["source_failure"]["completed_calls"], 1);
        assert_eq!(result["source_failure"]["step"], 3);
        assert_eq!(result["retryable"], false);
        assert!(!result.to_string().contains("secret"));
    }
}

#[test]
fn typed_delivery_is_consistent_for_direct_and_recovered_receipts() {
    for (outcome, status) in [
        ("delivered", "completed"),
        ("blocked", "failed"),
        ("partial", "failed"),
        ("unverified", "failed"),
    ] {
        let report = json!({"delivery":{"outcome":outcome,"remaining":"secret","evidence":[2]}});
        let direct = failure::Evidence::direct(&report).finish("completed", "completed", "answer");
        let recovered = replay(&[
            json!({"payload":{"type":"assistant_message","data":{"content":[{"kind":"text","text":"answer"}]}}}),
            json!({"payload":{"type":"plugin_custom","data":{"plugin_id":PROVIDER,"event_type":"delivery.v1","payload":report}}}),
            json!({"payload":{"type":"turn_end","data":{"reason":"completed"}}}),
        ]);
        assert_eq!(direct["status"], status);
        assert_eq!(direct, recovered);
        assert!(!direct.to_string().contains("secret"));
    }
}

#[test]
fn missing_delivery_is_unverified_only_with_tool_activity() {
    let answer = json!({"payload":{"type":"assistant_message","data":{"content":[{"kind":"text","text":"done"}]}}});
    let end = json!({"payload":{"type":"turn_end","data":{"reason":"completed"}}});
    assert_eq!(
        replay(&[answer.clone(), end.clone()])["status"],
        "completed"
    );
    let activity = [
        json!({"payload":{"type":"plugin_custom","data":{"plugin_id":PROVIDER,"event_type":"delivery.unreported.v1","payload":{"turn":1}}}}),
        json!({"payload":{"type":"tool_result","data":{"is_error":false}}}),
        json!({"payload":{"type":"tool_result","data":{"is_error":true}}}),
    ];
    for event in activity {
        let v = replay(&[event, answer.clone(), end.clone()]);
        assert_eq!(v["status"], "failed");
        assert_eq!(v["source_failure"]["code"], "DELIVERY_UNVERIFIED");
    }
}

#[test]
fn late_model_failure_supersedes_two_tool_errors_after_107_results() {
    let mut events = Vec::new();
    for i in 0..107 {
        events.push(json!({"payload":{"type":"tool_result","data":{
            "call_id":format!("call-{i}"),"is_error":i==20||i==21,"error":{"code":"EXECUTION_FAILED"}
        }}}));
    }
    for code in ["PROVIDER_FAILURE", "PARTIAL_RESPONSE"] {
        let attempt = json!({"payload":{"type":"assistant_attempt","data":{"step":10,"failure_code":code,
            "diagnostic_id":"LLM-0123456789abcdef01234567","stream":["private"]}}});
        let end = json!({"payload":{"type":"turn_end","data":{"reason":"error"}}});
        let result = replay(&[events.clone(), vec![attempt, end]].concat());
        let source = BotSourceFailure::from_receipt(&result).unwrap();
        assert_eq!(source.code, code);
        assert_eq!(source.step, Some(10));
        assert_eq!(source.completed_calls, Some(105));
        assert_eq!(source.partial, code == "PARTIAL_RESPONSE");
        assert!(!result.to_string().contains("private"));
    }
}

#[test]
fn command_diagnostic_requires_matching_session_run_and_terminal_turn() {
    let mut snapshot = json!({"session_id":"private","events":[
        {"seq":0,"payload":{"type":"inbox_spliced","data":{"target":"next_turn","inserted":[{"source":{"kind":"user"},"message_id":"run"}]}}},
        {"seq":1,"payload":{"type":"assistant_attempt","data":{"failure_code":"PROVIDER_FAILURE"}}},
        {"seq":2,"payload":{"type":"turn_end","data":{"turn":1,"reason":"error"}}}
    ]});
    let mut reply = json!({"session_id":"private","turn":1,"reason":"error"});
    let source = command_source(&snapshot, "private", Some("run"), &reply).unwrap();
    assert_eq!(source.code, "PROVIDER_FAILURE");
    assert!(command_source(&snapshot, "private", Some("other"), &reply).is_none());
    assert!(command_source(&snapshot, "different", Some("run"), &reply).is_none());
    reply["turn"] = json!(2);
    assert!(command_source(&snapshot, "private", Some("run"), &reply).is_none());
    reply["turn"] = json!(1);
    snapshot["events"][2]["seq"] = json!(3);
    assert!(command_source(&snapshot, "private", Some("run"), &reply).is_none());
}
