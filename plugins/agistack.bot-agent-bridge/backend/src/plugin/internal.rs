//! No Agent imports. Only the public, owner-bound command/event protocol crosses here.
mod activity;
mod approvals;
mod failure;
use super::*;

pub(super) const PROVIDER: &str = "agistack.agent-runtime";
const TARGETS: &str = "agent.command.targets";
const OPEN: &str = "agent.command.open_private";
const EVENTS: &str = "agent.session.events";
const SEND: &str = "agent.command.send_message";
pub(super) const STEER: &str = "agent.command.steer_private";
const APPROVE: &str = "agent.command.resolve_approval";
const CANCEL: &str = "agent.command.cancel";
pub const TOPICS: [&str; 7] = [TARGETS, OPEN, EVENTS, SEND, STEER, APPROVE, CANCEL];

pub(super) async fn targets(
    host: &ScopedHostApi,
    p: &PrincipalContext,
    resolve: Option<&str>,
) -> Vec<String> {
    let payload = resolve.map_or_else(|| json!({}), |target| json!({"resolve": target}));
    host.events_request_to(p, PROVIDER, TARGETS, payload)
        .await
        .ok()
        .and_then(|v| serde_json::from_value(v["targets"].clone()).ok())
        .unwrap_or_default()
}

async fn policy(
    host: &ScopedHostApi,
    p: &PrincipalContext,
    op: &str,
    input: Value,
) -> RuntimeResult<Value> {
    if host.has_stream_policy() {
        host.stream_policy(p, op, input).await
    } else {
        crate::policy::process(op, input).map_err(error)
    }
}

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
fn replay_for_run(events: &[Value], run_id: Option<&str>) -> Value {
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

async fn history(host: &ScopedHostApi, p: &PrincipalContext, sid: &str) -> RuntimeResult<Value> {
    host.events_request_to(
        p,
        PROVIDER,
        EVENTS,
        json!({"private":true,"session_id":sid}),
    )
    .await
}

// A newer turn, stale reply or an unrelated private snapshot cannot supply a
// diagnostic for this command. Only copy validated facts, never replayed text.
fn command_source(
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

pub(super) async fn recover(
    host: &ScopedHostApi,
    p: &PrincipalContext,
    sid: &str,
    run_id: Option<&str>,
) -> Value {
    match history(host, p, sid).await {
        Ok(snapshot) if run_id.is_none() || snapshot["session_id"] == sid => replay_for_run(
            snapshot["events"].as_array().map_or(&[], Vec::as_slice),
            run_id,
        ),
        Ok(_) => update("unknown", "Private Agent session mismatch"),
        Err(_) => update("unknown", "Agent history unavailable"),
    }
}

pub(super) async fn drive(
    host: ScopedHostApi,
    principal: PrincipalContext,
    req: Request,
    worker: Worker,
) -> Value {
    let sid = req.key(&principal);
    let mut stop = worker.stop.clone();
    let until = worker.until;
    if *stop.borrow() {
        return update("cancelled", "Cancelled before launch");
    }
    let run = run_turn(&host, &principal, &req, &sid, worker);
    tokio::pin!(run);
    let cancelled = tokio::select! {
        biased;
        _ = stop.changed() => true,
        _ = async {
            match until {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        } => false,
        answer = &mut run => return answer,
    };
    // Let the Agent close its turn and synthesize interrupted tool results.
    let cancellation = host.events_request_to(
        &principal,
        PROVIDER,
        CANCEL,
        json!({"private":true,"session_id":sid}),
    );
    let running = tokio::time::timeout(Duration::from_millis(500), cancellation).await;
    if matches!(running,Ok(Ok(ref v)) if v["cancelled"]==true) {
        if let Ok(answer) = tokio::time::timeout(Duration::from_millis(800), &mut run).await {
            return answer;
        }
    }
    // A set cancellation flag is not a terminal event. Recover the durable
    // turn if it raced our stop, otherwise report a failed delegation.
    if let Ok(answer) = tokio::time::timeout(
        Duration::from_millis(350),
        recover(&host, &principal, &sid, req.run_id.as_deref()),
    )
    .await
    {
        if answer["status"] != "unknown" {
            return answer;
        }
    }
    let detail = if cancelled {
        "The Agent did not confirm cancellation."
    } else {
        "The Agent timed out."
    };
    update("unknown", detail)
}

async fn run_turn(
    host: &ScopedHostApi,
    p: &PrincipalContext,
    req: &Request,
    sid: &str,
    mut worker: Worker,
) -> Value {
    if !targets(host, p, Some(&req.target))
        .await
        .contains(&req.target)
    {
        return update("failed", "Agent or selected preset unavailable");
    }
    let mut open = json!({"session_id":sid});
    if let Some(selection) = &req.workspace_binding {
        open["workspace_binding"] = selection.clone();
    }
    let opened = host.events_request_to(p, PROVIDER, OPEN, open).await;
    if !opened
        .is_ok_and(|reply| req.workspace_binding.is_none() || reply["workspace_bound"] == true)
    {
        return update("failed", "Private Agent session unavailable");
    }
    let snapshot = history(host, p, sid).await;
    let Some(snapshot) = snapshot.ok() else {
        return update("unknown", "Agent history unavailable");
    };
    let Some(events) = snapshot["events"].as_array() else {
        return update("unknown", "Invalid Agent history");
    };
    if req.run_id.is_some() && snapshot["session_id"] != sid {
        return update("unknown", "Private Agent session mismatch");
    }
    if !events.is_empty() {
        return replay_for_run(events, req.run_id.as_deref());
    }
    // The journal must stop claiming "reserved, no effects" before
    // crossing the private event boundary, including on a process crash.
    if let Some(receipts) = &worker.receipts {
        if receipts.session(sid).await.is_err() {
            return update("unknown", "Unable to confirm private Agent reservation");
        }
    }
    if *worker.stop.borrow()
        || worker
            .until
            .is_some_and(|at| at <= tokio::time::Instant::now())
    {
        return update("cancelled", "Stopped before launch");
    }
    let preset = req
        .target
        .strip_prefix("agent:")
        .filter(|p| *p != "default");
    let Ok(command) = policy(
        host,
        p,
        "bridge.prepare",
        json!({"target":req.target,"message":req.message}),
    )
    .await
    else {
        return update("failed", "Agent delegation policy unavailable");
    };
    let Some(message) = command["message"]
        .as_str()
        .filter(|m| !m.trim().is_empty() && m.len() <= MAX_BYTES)
    else {
        return update("failed", "Agent delegation message unavailable");
    };
    if command["preset_id"] != json!(preset) {
        return update("failed", "Agent delegation target mismatch");
    }
    let mut payload = json!({"private":true,"session_id":sid,"message":message,"preset_id":preset,
            "run_id":req.run_id});
    let mut topic = SEND;
    let mut pump = approvals::Pump::new(host, p, sid, &mut worker);
    loop {
        if !pump.authorized() {
            return update("unknown", "Agent delegation unavailable");
        }
        // Modern Harness turns wait inside the send call until an inline
        // approval is resolved. Preserve that future as the sole result.
        let dispatch = host.events_request_to(p, PROVIDER, topic, payload);
        let reply = tokio::select! {
            biased;
            result = dispatch => result,
            error = pump.watch_inline() => {
                let cancel = host.events_request_to(
                    p, PROVIDER, CANCEL, json!({"private":true,"session_id":sid})
                );
                let _ = tokio::time::timeout(Duration::from_millis(500), cancel).await;
                return error;
            }
        };
        let Ok(reply) = reply else {
            return recover(host, p, sid, req.run_id.as_deref()).await;
        };
        let reason = reply["reason"].as_str().unwrap_or("");
        if reason != "awaiting_human" {
            let text = reply["final_text"].as_str().unwrap_or_default();
            let status = policy(
                host,
                p,
                "bridge.finish",
                json!({
                    "reason":reason,"has_text":!text.trim().is_empty()
                }),
            )
            .await
            .unwrap_or(Value::Null);
            let mut answer = failure::Evidence::direct(&reply).finish(
                status.as_str().unwrap_or_default(),
                reason,
                text,
            );
            // A direct command reply has no diagnostic fields. Read the same run
            // once on terminal error; never resend or let enrichment change status.
            if matches!(reason, "error" | "max_tokens") && answer["status"] == "failed" {
                if let Ok(Ok(snapshot)) =
                    tokio::time::timeout(Duration::from_millis(800), history(host, p, sid)).await
                {
                    if let Some(source) =
                        command_source(&snapshot, sid, req.run_id.as_deref(), &reply)
                    {
                        answer["code"] = json!(source.code);
                        answer["retryable"] = json!(false);
                        answer["source_failure"] = json!(source);
                    }
                }
            }
            return answer;
        }
        // A separate pause reason is not an approval, even if an older peer
        // retained a typed request in its session snapshot.
        if !reply["pause_code"].is_null() {
            return agistack_bot_bridge::missing_approval();
        }
        // Older providers instead end the turn and require a second request
        // to resume it. Do not send a new user message for either protocol.
        topic = APPROVE;
        payload = match pump.detached().await {
            Ok(payload) => payload,
            Err(error) => return error,
        };
    }
}

#[cfg(test)]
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
