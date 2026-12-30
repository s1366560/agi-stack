use serde_json::{json, Value};
// Only durable local evidence may make a failed internal turn retryable.
// A tool error settles its call but never proves non-execution.
pub(super) fn record_turn_effects(
    reply: &mut Value,
    turn: u32,
    events: &[agistack_core::agent::session::SessionEventEnvelope],
) {
    use agistack_core::agent::session::SessionEventPayload as Event;
    let mut calls = std::collections::BTreeSet::new();
    let mut dispatched = false;
    let mut timeout = false;
    let mut started = false;
    for event in events {
        match &event.payload {
            Event::TurnStart { turn: t } if *t == turn => started = true,
            Event::ToolCall {
                turn: t,
                step,
                call_id,
                ..
            } if *t == turn => {
                dispatched = true;
                if !calls.insert((step, call_id)) {
                    return;
                }
            }
            Event::ToolResult {
                turn: t,
                step,
                call_id,
                ..
            } if *t == turn => {
                if !calls.remove(&(step, call_id)) {
                    return;
                }
            }
            Event::AssistantAttempt {
                turn: t,
                failure_code,
                stream,
                ..
            } if *t == turn => {
                timeout =
                    stream.is_empty() && failure_code.as_deref() == Some("FIRST_TOKEN_TIMEOUT");
            }
            Event::AssistantMessage { turn: t, .. } if *t == turn => dispatched = true,
            Event::TurnEnd { turn: t, .. } if *t == turn && started => {
                reply["effect_unconfirmed"] = json!(!calls.is_empty());
                reply["retry_without_effect"] =
                    json!(!dispatched && timeout && reply["reason"] == "error");
                return;
            }
            _ => (),
        }
    }
}

/// Only the owner-checked scheduler may request this projection. Do not
/// return model output, tools, or details of unrelated turns.
pub(super) fn occurrence_receipt(
    sid: &str,
    id: &str,
    events: &[agistack_core::agent::session::SessionEventEnvelope],
) -> Option<Value> {
    use agistack_core::agent::session::SessionEventPayload as Event;
    let mut current = None;
    let mut target = None;
    let mut terminal = None;
    for event in events {
        match &event.payload {
            Event::TurnStart { turn } => current = Some(*turn),
            Event::UserMessage { message_id, .. } if message_id == id => {
                if target.is_some() {
                    return None;
                }
                target = Some(current?);
            }
            Event::TurnEnd { turn, reason } => {
                if target == Some(*turn) {
                    if terminal.is_some() || current != target {
                        return None;
                    }
                    terminal = Some(*reason);
                }
                current = None;
            }
            _ => (),
        }
    }
    let turn = target?;
    let mut reply = json!({"session_id":sid,"turn":turn,"reason":agistack_contracts::format_turn_end_reason(terminal?)});
    record_turn_effects(&mut reply, turn, events);
    (reply["effect_unconfirmed"] == false).then_some(reply)
}

/// Only a machine code crosses a delegation boundary, never model evidence.
pub(super) async fn pause_code(
    rt: &agistack_harness::HarnessRuntime,
    sid: &str,
    turn: u32,
    reply: &mut Value,
) {
    use agistack_core::agent::session::SessionEventPayload as Event;
    if let Ok(events) = rt.load_events_range(sid, 0, None).await {
        for e in events.iter().rev() {
            if let Event::PluginCustom {
                plugin_id,
                event_type,
                payload,
            } = &e.payload
            {
                if plugin_id == "agistack.agent-runtime"
                    && event_type == "supervisor.review.v1"
                    && payload["turn"] == turn
                {
                    match payload["decision"].as_str() {
                        Some("paused") => reply["pause_code"] = json!("LOOP_PAUSED"),
                        Some("unavailable") => {
                            reply["pause_code"] = json!("SUPERVISOR_UNAVAILABLE")
                        }
                        _ => (),
                    }
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agistack_core::agent::session::{
        SessionEventEnvelope, SessionEventPayload as Event, ToolEffect, ToolErrorInfo,
        TurnEndReason,
    };

    #[test]
    fn scheduled_turn_settles_tool_errors_but_never_replays_a_dispatched_call() {
        let project = |result_step| {
            let events: Vec<_> = [
                Event::TurnStart { turn: 1 },
                Event::ToolCall {
                    turn: 1,
                    step: 1,
                    call_id: "call".into(),
                    name: "write".into(),
                    raw_arguments: "{}".into(),
                },
                Event::ToolResult {
                    turn: 1,
                    step: result_step,
                    call_id: "call".into(),
                    is_error: true,
                    content: vec![],
                    error: Some(ToolErrorInfo {
                        effect: Some(ToolEffect::Unknown),
                        name: "write".into(),
                        code: "TOOL_TIMEOUT".into(),
                        reason: None,
                    }),
                    meta: None,
                },
                Event::TurnEnd {
                    turn: 1,
                    reason: TurnEndReason::Error,
                },
            ]
            .into_iter()
            .enumerate()
            .map(|(seq, payload)| SessionEventEnvelope {
                seq: seq as u64,
                timestamp_ms: 0,
                ignorable: false,
                surface_op: None,
                source_event_seqs: vec![],
                generation_digest: String::new(),
                payload,
            })
            .collect();
            let mut reply = json!({"reason":"error"});
            record_turn_effects(&mut reply, 1, &events);
            reply
        };
        let settled = project(1);
        assert_eq!(settled["effect_unconfirmed"], false);
        assert_eq!(settled["retry_without_effect"], false);
        let mismatched = project(2);
        assert_ne!(mismatched["effect_unconfirmed"], false);
        assert_ne!(mismatched["retry_without_effect"], true);
    }
}
