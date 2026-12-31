//! Request-only facts. Never insert provider errors, arguments or previous user text
//! into a system message. Consult the journal even when the surface was compacted.
use crate::agent::session::{
    ContentBlock, DerivedModelMessage, DerivedRole, EpochHeader, SessionEventPayload as Event,
    SessionLog, TurnEndReason,
};
use serde_json::json;

pub(super) const ARGUMENT_BYTES: usize = 4096;

fn identifier(s: &str) -> Option<&str> {
    (!s.is_empty()
        && !s.contains("://")
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-./:".contains(&b)))
    .then_some(s)
}

fn model_code(code: &str) -> &str {
    if super::helpers::model_code(code)
        || matches!(
            code,
            "PARTIAL_RESPONSE" | "QUOTA_EXCEEDED" | "SSRF_DENIED" | "PROVIDER_FAILURE"
        )
    {
        code
    } else {
        "UNCLASSIFIED"
    }
}

fn tool_code(code: &str) -> &str {
    if let Some(code) = crate::agent::tool_pipeline::desktop_diagnostic(code) {
        return code;
    }
    match code {
        "TOOL_TIMEOUT"
        | "TOOL_CANCELLED"
        | "TOOL_CALL_INTERRUPTED"
        | "TOOL_OUTCOME_UNKNOWN"
        | "EXECUTION_FAILED"
        | "TOOL_FAILED"
        | "PERMISSION_DENIED"
        | "APPROVAL_REQUIRED"
        | "CUA_HELPER_UNAVAILABLE"
        | "CUA_APP_CONSENT_REQUIRED"
        | "CUA_ACCESSIBILITY_REQUIRED"
        | "CUA_SCREEN_RECORDING_REQUIRED"
        | "OPENSKY_ACCESSIBILITY_REQUIRED"
        | "OPENSKY_SCREEN_RECORDING_REQUIRED"
        | "OPENSKY_MICROPHONE_REQUIRED"
        | "TOOL_PROVIDER_CHANGED"
        | "RETRIEVAL_LIMIT"
        | "WEB_FETCH_FAILED"
        | "SSRF_DENIED"
        | "SPILL_INVALID_ARGUMENT"
        | "PTC_READ_BATCH_LIMIT"
        | "TOOL_REPLAY_BLOCKED"
        | "SESSION_MANAGEMENT_DENIED"
        | "PTC_TIMEOUT"
        | "PTC_FUEL_EXHAUSTED" => code,
        _ => "UNCLASSIFIED",
    }
}

// Only an explicit leased resume inherits recovery mode. A new user request
// may legitimately ask for the same action again.
pub(super) fn resumed_limit(session: &SessionLog) -> Option<String> {
    let mut events = session.iter_events().rev();
    let (turn, reason) = events.find_map(|event| match event.payload {
        Event::TurnEnd { turn, reason } => Some((turn, reason)),
        _ => None,
    })?;
    match reason {
        TurnEndReason::MaxTokens => Some("OUTPUT_LIMIT".into()),
        TurnEndReason::Error => {
            for event in events {
                match &event.payload {
                    Event::AssistantAttempt {
                        turn: t,
                        failure_code,
                        ..
                    } if *t == turn => {
                        return failure_code.clone().filter(|code| {
                            matches!(code.as_str(), "OUTPUT_LIMIT" | "INCOMPLETE_TOOL_CALL")
                        })
                    }
                    Event::TurnStart { .. }
                    | Event::AssistantMessage {
                        interrupted: false, ..
                    } => break,
                    _ => {}
                }
            }
            None
        }
        _ => None,
    }
}

impl super::ResolvedModelRoute {
    /// Add only the identifiers selected by the broker. Never include target
    /// descriptions, credentials, URLs, routing rationale or user input.
    pub fn annotate_request(&self, messages: &mut Vec<DerivedModelMessage>) {
        if let (Some(provider), Some(model)) = (identifier(&self.provider), identifier(&self.model))
        {
            push_note(messages,format!("Selected execution route for this request: {provider}/{model}. Do not infer identity from earlier replies."));
        }
    }
}

fn previous_failure(session: &SessionLog) -> Option<String> {
    let mut events = session.iter_events().rev();
    let (turn, reason) = events.find_map(|event| match &event.payload {
        Event::TurnEnd { turn, reason } => Some((*turn, *reason)),
        _ => None,
    })?;
    if !matches!(
        reason,
        TurnEndReason::Error | TurnEndReason::MaxTokens | TurnEndReason::MaxSteps
    ) {
        return None;
    }
    let mut failure = None;
    let mut tool_failures = Vec::new();
    let mut last_success = None;
    let mut uncertain = false;
    let mut partial = false;
    let mut retries = 0u32;
    let mut missed = 0u32;
    let mut model_finished = false;
    for event in events {
        match &event.payload {
            Event::TurnStart { .. } | Event::TurnEnd { .. } => break,
            Event::AssistantAttempt {
                turn: t,
                step,
                failure_code: Some(code),
                ..
            } if *t == turn && !model_finished => {
                failure.get_or_insert_with(
                    || json!({"stage":"model","code":model_code(code),"step":step}),
                );
            }
            Event::AssistantMessage {
                turn: t,
                interrupted,
                ..
            } if *t == turn => {
                partial |= *interrupted;
                model_finished |= !*interrupted;
            }
            Event::PluginCustom {
                plugin_id,
                event_type,
                payload,
            } if plugin_id == super::model::RUNTIME
                && payload["turn"] == turn
                && event_type == "model.retry.v1" =>
            {
                retries += 1
            }
            Event::ToolResult {
                turn: t,
                step,
                is_error,
                error,
                ..
            } if *t == turn => {
                if let Some(err) = error {
                    uncertain |= err.outcome_unknown();
                    if err.code == "TOOL_BATCH_SKIPPED" {
                        missed += 1;
                    } else if *is_error && tool_failures.len() < 2 {
                        tool_failures.push(json!({"stage":"tool","code":tool_code(&err.code),"step":step,"seq":event.seq}));
                    }
                } else if !*is_error && last_success.is_none() {
                    last_success = Some(json!({"seq":event.seq,"step":step}));
                }
            }
            _ => {}
        }
    }
    if reason == TurnEndReason::MaxTokens {
        failure = Some(json!({"stage":"model","code":"OUTPUT_LIMIT"}));
    }
    let mut tool_failures = tool_failures.into_iter();
    if failure.is_none() && reason == TurnEndReason::Error {
        failure = tool_failures.next();
    }
    Some(
        json!({
            "earlier_tool_failure":tool_failures.next(),
            "turn":turn, "end":reason, "last_failure":failure, "partial_reply":partial,
            "model_retries":retries, "last_tool_return_without_error":last_success,
            "uncertain_effect":uncertain, "skipped":missed
        })
        .to_string(),
    )
}

pub(super) fn include(
    session: &SessionLog,
    messages: &mut Vec<DerivedModelMessage>,
    header: &EpochHeader,
    recovery: Option<&str>,
) {
    let previous = previous_failure(session);
    let mut note = String::new();
    if let Some(facts) = previous {
        note.push_str(&format!("Previous turn execution evidence: {facts}. Distinguish the terminal failure from earlier probes. A tool return is not proof of delivery. Verify existing effects before resuming. For OUTPUT_LIMIT split remaining work into small independently verified parts; never replay completed writes.\n"));
    }
    if header
        .tool_names
        .iter()
        .any(|name| name == crate::agent::delivery::TOOL)
    {
        note.push_str("Before your final answer, use report_delivery alone to assess the original goal against actual results, including timeouts, nested failures, expected denials and missing deliverables.\n");
    }
    if let Some(code) = recovery {
        note.push_str(&format!("Recovery after {code}. No incomplete calls were dispatched. Use one complete small tool call at a time (at most {ARGUMENT_BYTES} UTF-8 bytes of arguments), verify each part before continuing, or report the remaining work and stop. Do not repeat completed writes.\n"));
    }
    if recovery == Some("OUTPUT_LIMIT") {
        // A final assistant message is a generation prefix on some providers.
        // Keep the draft in history, but do not make the next independent
        // answer start in the middle of an identifier. Preserve tool pairs.
        if messages.last().is_some_and(|m| {
            m.role == DerivedRole::Assistant && m.tool_calls.is_empty()
                && session.event(m.seq).is_some_and(|e|matches!(&e.payload,
                    Event::AssistantMessage { interrupted:true, tool_calls, .. } if tool_calls.is_empty()))
        }) {
            messages.pop();
        }
        note.push_str("The previous reply is an interrupted draft. Your final response is delivered independently. Give a complete, self-contained answer from the beginning in the user's requested format. Include the full first word or identifier even if the draft cut it short. Never assume the reader will prepend the draft.\n");
    }
    // A configured route need not be the one a broker actually selected.
    if let Some(route) = session.fold_request_context() {
        if let (Some(provider), Some(model)) =
            (identifier(&route.provider), identifier(&route.model))
        {
            if provider == header.provider && model == header.model {
                note.push_str(&format!("Last confirmed execution route: {provider}/{model}. Do not infer model identity from earlier replies."));
            }
        }
    }
    push_note(messages, note);
}

pub(super) fn push_note(messages: &mut Vec<DerivedModelMessage>, note: String) {
    if note.is_empty() {
        return;
    }
    // Keep the immutable system prefix byte-identical. All three codecs
    // accept consecutive leading system messages. A request-only message
    // cannot borrow an actual journal sequence (including zero).
    let index = messages
        .iter()
        .take_while(|msg| msg.role == DerivedRole::System)
        .count();
    messages.insert(
        index,
        DerivedModelMessage {
            seq: u64::MAX,
            role: DerivedRole::System,
            content: vec![ContentBlock::Text { text: note }],
            tool_calls: vec![],
            call_id: None,
            is_error: false,
        },
    );
}

#[cfg(test)]
mod tests;
