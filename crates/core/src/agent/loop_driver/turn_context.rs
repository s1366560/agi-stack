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

pub(super) struct DesktopResume {
    receipt_seq: u64,
    note: String,
}

/// A desktop successor is admitted only after the runtime rechecks the
/// original target. Match its exact checkpoint, never a historical error
/// or text from a tool. The note describes the check without granting access.
pub(super) fn desktop_resume_note(session: &SessionLog, turn: u32) -> Option<DesktopResume> {
    let mut events = session.iter_events().rev();
    let binding = events.next()?;
    let Event::PluginCustom {
        plugin_id,
        event_type,
        payload,
    } = &binding.payload
    else {
        return None;
    };
    let parent = &payload["parent"];
    if plugin_id != super::model::RUNTIME
        || event_type != "operation.bound.v1"
        || payload["turn"] != turn
        || parent["tail"] != binding.seq
    {
        return None;
    }
    let Event::TurnEnd {
        turn: prior,
        reason: TurnEndReason::Error,
    } = events.next()?.payload
    else {
        return None;
    };
    if prior >= turn || parent["turn"] != prior {
        return None;
    }
    for event in events {
        match &event.payload {
            Event::TurnStart { .. } | Event::TurnEnd { .. } | Event::UserMessage { .. } => break,
            Event::ToolResult {
                turn: t,
                step,
                is_error: true,
                error: Some(err),
                meta: Some(meta),
                ..
            } if *t == prior
                && err.desktop_permission()
                && parent["step"] == step.checked_add(1)?
                && meta["desktop_permission"]["target"].is_object() =>
            {
                let permission = &meta["desktop_permission"];
                let scope = match (err.code.as_str(), permission["target"]["access"].as_str()) {
                    ("CUA_APP_CONSENT_REQUIRED", Some("view")) => "view only",
                    ("CUA_APP_CONSENT_REQUIRED", Some("control")) => "view and control",
                    _ => "the requested permission",
                };
                let action = if permission["progress"] == false {
                    "The blocked call made no progress. Reacquire the original target through the tool, verify its current state and carry out the blocked step."
                } else {
                    "The blocked call may have made progress. Inspect current state first and perform only the remaining work."
                };
                let note = format!(
                    "Desktop permission rechecked. Access confirmed for {scope} on the original target. This resolves the previous {} block. Continue the original task now. {action} Tool checks still apply. Never repeat completed or uncertain effects. Report the fresh result or any new blocker.\n",
                    err.code
                );
                return Some(DesktopResume {
                    receipt_seq: event.seq,
                    note,
                });
            }
            _ => {}
        }
    }
    None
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

// Compare only two consecutive single-call steps with matching receipts. A
// new user message, a batch, a failed call or a gap invalidates the comparison.
// Fingerprints contain arguments and must never be added to the request.
fn returned_call<'a>(
    session: &SessionLog,
    turn: u32,
    proposal: &'a DerivedModelMessage,
    result: &DerivedModelMessage,
) -> Option<(u32, &'a crate::agent::session::ToolCallSpec)> {
    let [call] = proposal.tool_calls.as_slice() else {
        return None;
    };
    let Event::ToolResult {
        turn: t,
        step,
        call_id,
        is_error: false,
        error: None,
        ..
    } = &session.event(result.seq)?.payload
    else {
        return None;
    };
    (*t == turn
        && proposal.role == DerivedRole::Assistant
        && result.role == DerivedRole::Tool
        && !result.is_error
        && call.call_id == *call_id
        && result.call_id.as_ref() == Some(call_id))
    .then_some((*step, call))
}

fn receipt_note(session: &SessionLog, messages: &[DerivedModelMessage], turn: u32) -> &'static str {
    let [.., proposal, result] = messages else {
        return "";
    };
    if result.role != DerivedRole::Tool {
        return "";
    }
    if let Some(Event::ToolResult {
        turn: t,
        error: Some(err),
        ..
    }) = session.event(result.seq).map(|e| &e.payload)
    {
        if *t == turn && err.outcome_unknown() {
            return "Last tool outcome is uncertain. Check existing effects before retrying. If you cannot verify them, report the uncertainty.\n";
        }
    }
    let Some((step, last)) = returned_call(session, turn, proposal, result) else {
        return "";
    };
    if let [.., prev, receipt, _, _] = messages {
        if let Some((prior, call)) = returned_call(session, turn, prev, receipt) {
            if prior.checked_add(1) == Some(step)
                && call.name == last.name
                && super::canonical_call_fingerprint(&call.name, &call.raw_arguments)
                    == super::canonical_call_fingerprint(&last.name, &last.raw_arguments)
            {
                return "Two consecutive steps returned receipts for the same tool and arguments. Use those results. Check for duplicate effects before any further change. Repeat only if new evidence warrants it.\n";
            }
        }
    }
    "Check the actual result, including exit status. If this is only a submission receipt, stop and wait for the outcome. Do not submit it again or claim completion.\n"
}

pub(super) fn include(
    session: &SessionLog,
    messages: &mut Vec<DerivedModelMessage>,
    header: &EpochHeader,
    recovery: Option<&str>,
    desktop_resume: Option<&DesktopResume>,
    turn: u32,
    limits: impl Iterator<Item = (&'static str, u64, u64)>,
) {
    let previous = previous_failure(session);
    let mut note = String::new();
    let delivery_visible = header
        .tool_names
        .iter()
        .any(|name| name == crate::agent::delivery::TOOL);
    let recorded =
        delivery_visible && crate::agent::delivery::latest_report(session, turn).is_some();
    if recorded {
        note.push_str("Delivery assessment recorded. Use its evidence in the final answer.\n");
    } else if !header.tool_names.is_empty() {
        note.push_str("Use native calls for actions. When limited to one action, send only one call, even for independent queries. Keep large edits in small complete parts. When a request or time budget is given, reserve a final response. At 25% left, prioritize the deliverable and a focused check. At 10% left, stop exploring and finish with verified results and any remaining gaps.\n");
        note.push_str(receipt_note(session, messages, turn));
    }
    for (unit, left, total) in limits {
        note.push_str(&format!(
            "Turn budget: {left}/{total} {unit} left before this response.\n"
        ));
    }
    if let Some(facts) = previous {
        note.push_str(&format!("Previous turn execution evidence: {facts}. Distinguish the terminal failure from earlier probes. A tool return is not proof of delivery. Verify existing effects before resuming. For OUTPUT_LIMIT split remaining work into small independently verified parts; never replay completed writes.\n"));
    }
    if let Some(resume) = desktop_resume {
        note.push_str(&resume.note);
        // In a long history the last receipt can otherwise look like a
        // current denial. Keep its error and call ID intact in the projection.
        if let Some(receipt) = messages
            .iter_mut()
            .rev()
            .find(|m| m.seq == resume.receipt_seq && m.role == DerivedRole::Tool && m.is_error)
        {
            receipt.content.push(ContentBlock::Text {
                text: format!("\n[Runtime update after this result] {}", resume.note),
            });
        }
    }
    if delivery_visible && !recorded {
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
