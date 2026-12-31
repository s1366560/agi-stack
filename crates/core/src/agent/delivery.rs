//! The model judges goal completion. The runtime only checks the report's
//! structure, evidence references and provenance, independently of TurnEnd.
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{
    tool_pipeline::ToolRiskMetadata, ContentBlock, SessionEventPayload as Event, SessionLog,
    SessionSeq, TurnEndReason,
};
use crate::{
    ports::{CoreError, CoreResult, ToolHost},
    tool_definition::ToolDefinition,
};

pub const TOOL: &str = "report_delivery";
const OWNER: &str = "agistack.agent-runtime";
const PROVIDER: &str = "agistack.agent-runtime:report_delivery";
const MAX_REFERENCES: usize = 8;
const MAX_RESULTS: usize = 24;
const MAX_REMAINING: usize = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Delivered,
    Partial,
    Blocked,
    Unverified,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Delivery {
    pub outcome: Outcome,
    pub evidence: Vec<SessionSeq>,
    pub remaining: String,
}

pub struct DeliveryTool {
    results: Vec<(SessionSeq, u32, String)>,
}

impl DeliveryTool {
    /// Freeze a bounded roster at discovery. Tool arguments, response bodies
    /// and user-supplied call IDs are never copied into the tool description.
    pub fn for_turn(session: &SessionLog, turn: u32) -> Self {
        let mut pending = Vec::new();
        let mut results = Vec::new();
        for event in session.iter_events().rev() {
            match &event.payload {
                Event::TurnStart { .. } => break,
                Event::ToolResult {
                    turn: t,
                    step,
                    call_id,
                    is_error,
                    error,
                    ..
                } if *t == turn => {
                    // A long tail of over-budget requests cannot displace
                    // the actual source results from the evidence roster.
                    if error
                        .as_ref()
                        .is_some_and(|err| err.code == "RETRIEVAL_LIMIT")
                    {
                        continue;
                    }
                    if pending.len() + results.len() < MAX_RESULTS {
                        pending.push((event.seq, *step, call_id.as_str(), *is_error));
                    }
                }
                Event::ToolCall {
                    turn: t,
                    step,
                    call_id,
                    name,
                    ..
                } if *t == turn => {
                    if let Some(index) = pending
                        .iter()
                        .position(|(_, s, id, _)| s == step && *id == call_id)
                    {
                        let (seq, step, _, error) = pending.swap_remove(index);
                        if name != TOOL {
                            let label = if name.len() <= 128
                                && name
                                    .bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || b"_.:-/".contains(&b))
                            {
                                name.as_str()
                            } else {
                                "tool"
                            };
                            results.push((seq, step, label.to_owned()));
                        } else if !error && results.is_empty() && pending.is_empty() {
                            // The next model step should give the user their answer.
                            break;
                        }
                    }
                    if results.len() == MAX_RESULTS {
                        break;
                    }
                }
                _ => {}
            }
        }
        Self { results }
    }

    fn validate(&self, report: &Delivery) -> bool {
        !report.evidence.is_empty()
            && report.evidence.len() <= MAX_REFERENCES
            && report.evidence.iter().enumerate().all(|(index, seq)| {
                self.results.iter().any(|(id, _, _)| id == seq)
                    && !report.evidence[..index].contains(seq)
            })
            && report.remaining.chars().count() <= MAX_REMAINING
            && (report.outcome == Outcome::Delivered) == report.remaining.trim().is_empty()
    }
}

#[async_trait]
impl ToolHost for DeliveryTool {
    fn list_tools(&self) -> Vec<String> {
        if self.results.is_empty() {
            vec![]
        } else {
            vec![TOOL.into()]
        }
    }

    fn tool_definition(&self, name: &str) -> Option<ToolDefinition> {
        if !self.can_dispatch(name) {
            return None;
        }
        let seqs: Vec<_> = self.results.iter().map(|(id, _, _)| id).collect();
        let description = format!(
            "Before the final answer, call once, alone, to judge the user's original goal. \
             Check actual results including exit codes, timeouts, nested failures, required \
             artifacts, counts and verification. An expected denial can satisfy a test. \
             Report delivered only with evidence for all requirements, partial for useful \
             incomplete results, blocked for an unmet prerequisite, unverified if uncertain. \
             Cite result IDs from [ID, step, tool]: {}. Give remaining steps in the user's \
             language without secrets, or an empty string for delivered. Then answer the user.",
            json!(self.results),
        );
        Some(ToolDefinition::new(
            TOOL,
            description,
            json!({
                "type":"object","additionalProperties":false,
                "properties":{
                    "outcome":{"type":"string","enum":["delivered","partial","blocked","unverified"]},
                    "evidence":{"type":"array","minItems":1,"maxItems":MAX_REFERENCES,
                        "items":{"type":"integer","enum":seqs}},
                    "remaining":{"type":"string","maxLength":MAX_REMAINING}
                },
                "required":["outcome","evidence","remaining"]
            }),
        ))
    }

    fn can_dispatch(&self, name: &str) -> bool {
        !self.results.is_empty() && name == TOOL
    }

    fn dispatch_provider(&self, _: &str) -> String {
        PROVIDER.into()
    }

    fn tool_risk(&self, name: &str) -> ToolRiskMetadata {
        if self.can_dispatch(name) {
            ToolRiskMetadata::read_only()
        } else {
            ToolRiskMetadata::fail_closed()
        }
    }

    fn guarantees_read_only(&self, name: &str) -> bool {
        self.can_dispatch(name)
    }

    async fn call(&self, name: &str, input_json: &str) -> CoreResult<String> {
        let report = serde_json::from_str::<Delivery>(input_json)
            .ok()
            .filter(|report| self.can_dispatch(name) && self.validate(report))
            .ok_or_else(|| CoreError::ToolRejected(
                "Invalid delivery: cite distinct listed IDs, give remaining steps unless delivered".into()
            ))?;
        Ok(json!(report).to_string())
    }
}

// Only a successful, standalone call routed to this provider after the
// latest user input and work can attest a verdict. No prose parsing.
pub(super) fn latest_report(session: &SessionLog, turn: u32) -> Option<Delivery> {
    let mut result = None;
    let mut dispatched = false;
    let mut matched_call = false;
    for event in session.iter_events().rev() {
        match &event.payload {
            Event::UserMessage { .. } | Event::TurnStart { .. } | Event::TurnEnd { .. } => break,
            Event::ToolResult {
                turn: t,
                step,
                call_id,
                is_error,
                content,
                ..
            } => {
                if *t != turn || *is_error || result.is_some() {
                    return None;
                }
                let [ContentBlock::Text { text }] = content.as_slice() else {
                    return None;
                };
                result = Some((*step, call_id.as_str(), text));
            }
            Event::PluginCustom {
                plugin_id,
                event_type,
                payload,
            } if plugin_id == OWNER && event_type == "tool.dispatch.v1" => {
                let (step, id, _) = result?;
                if payload["turn"] != turn
                    || payload["step"] != step
                    || payload["call_id"] != id
                    || payload["tool"] != TOOL
                    || payload["provider"] != PROVIDER
                {
                    return None;
                }
                dispatched = true;
            }
            Event::ToolCall {
                turn: t,
                step,
                name,
                call_id,
                ..
            } => {
                let (s, id, _) = result?;
                if matched_call || *t != turn || *step != s || name != TOOL || call_id != id {
                    return None;
                }
                matched_call = true;
            }
            Event::StepStart { .. } if result.is_some() => break,
            _ => {}
        }
    }
    if !dispatched || !matched_call {
        return None;
    }
    serde_json::from_str(result?.2).ok()
}

pub fn finalize(
    session: &mut SessionLog,
    turn: u32,
    reason: TurnEndReason,
    now_ms: u64,
    digest: &str,
) -> CoreResult<Option<Delivery>> {
    if reason != TurnEndReason::Completed {
        return Ok(None);
    }
    let (report, event_type, payload) = if let Some(report) = latest_report(session, turn) {
        let payload = json!({"turn":turn,"delivery":report});
        (report, "delivery.v1", payload)
    } else {
        let used_tools = session.iter_events().rev()
            .take_while(|e| !matches!(e.payload, Event::TurnStart {..}))
            .any(|e| matches!(e.payload, Event::ToolCall {turn:t,..} | Event::ToolResult {turn:t,..} if t == turn));
        if !used_tools {
            return Ok(None);
        }
        // Unreported is a protocol fact. Never journal a synthetic model
        // judgment or evidence. The private status has no cited results.
        let missing = Delivery {
            outcome: Outcome::Unverified,
            evidence: vec![],
            remaining: String::new(),
        };
        (missing, "delivery.unreported.v1", json!({"turn":turn}))
    };
    session.append(
        Event::PluginCustom {
            plugin_id: OWNER.into(),
            event_type: event_type.into(),
            payload,
        },
        now_ms,
        None,
        report.evidence.clone(),
        digest,
        true,
    )?;
    Ok(Some(report))
}

#[cfg(test)]
mod tests;
