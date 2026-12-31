//! Per-turn reservations are shared by direct, parallel, and programmatic requests.
//! Keep full tool receipts in the journal. Bound only their repeated prompt cost.
mod projection;

use super::{model::RUNTIME, turn_context};
use crate::agent::session::{
    DerivedModelMessage, EpochHeader, SessionEventPayload as Event, SessionLog, SessionSeq,
};
use crate::agent::tool_pipeline::{
    ToolExecutionPipeline, ToolExecutionView, ToolGuard, ToolGuardDenial,
};
use crate::ports::{Clock, CoreResult};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const MAX_FETCHES: usize = 24;
const MAX_BYTES: u64 = 2 * 1024 * 1024;
const MAX_TOKENS: u64 = 180_000;
const MAX_WALL_MS: u64 = 180_000;
const WEB: &str = "web_fetch";
const CLOSED: &str = "retrieval.budget.v1";
const PROGRESS: &str = "retrieval.progress.v1";
const WRAP: &str = "Retrieval limit reached. End collection. Use only verified sources, identify missing evidence and incomplete or blocked responses, and deliver partial findings if allowed by the user. Never invent sources. Report delivery status if available, then give your final answer.";

#[derive(Default)]
struct Reservations {
    count: usize,
    bytes: u64,
    tokens: u64,
    now: u64,
    first_fetch: Option<u64>,
    closed: Option<&'static str>,
    announced: bool,
    published: usize,
}

impl Reservations {
    fn update(&mut self, now: u64, tokens: u64) {
        self.now = self.now.max(now);
        self.tokens = self.tokens.max(tokens);
        let Some(first) = self.first_fetch else {
            return;
        };
        if self.closed.is_some() {
            return;
        }
        self.closed = if self.count >= MAX_FETCHES {
            Some("calls")
        } else if self.bytes >= MAX_BYTES {
            Some("bytes")
        } else if self.tokens >= MAX_TOKENS {
            Some("tokens")
        } else if self.now.saturating_sub(first) >= MAX_WALL_MS {
            Some("time")
        } else {
            None
        };
    }

    fn reserve(&mut self, bytes: u64, now: u64) -> bool {
        self.first_fetch.get_or_insert(now);
        self.update(now, self.tokens);
        if self.closed.is_some() {
            return false;
        }
        if self.bytes + bytes > MAX_BYTES {
            self.closed = Some("bytes");
            return false;
        }
        self.count += 1;
        self.bytes += bytes;
        true
    }
}

/// Shared only by one admitted turn and its nested PTC callback pipelines.
#[derive(Default)]
pub struct WebFetchBudget {
    state: Mutex<Reservations>,
    clock: Option<Arc<dyn Clock>>,
}

impl WebFetchBudget {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock: Some(clock),
            ..Self::default()
        }
    }

    pub fn guard_pipeline(self: &Arc<Self>, base: &ToolExecutionPipeline) -> ToolExecutionPipeline {
        let mut guarded = base.clone();
        guarded.add_guard(self.clone());
        guarded
    }

    pub(super) fn update(&self, now: u64, tokens: u64) {
        self.state
            .lock()
            .expect("retrieval budget")
            .update(now, tokens);
    }

    pub(super) fn prepare(
        &self,
        session: &mut SessionLog,
        turn: u32,
        step: u32,
        now: u64,
        digest: &str,
    ) -> CoreResult<bool> {
        let mut state = self.state.lock().expect("retrieval budget");
        let tokens = state.tokens;
        state.update(now, tokens);
        let closing = state.closed.is_some();
        if !state.announced && (closing || state.count > state.published) {
            let payload = json!({
                "turn":turn, "step":step, "reason":state.closed,
                "fetches":state.count, "reserved_bytes":state.bytes, "tokens":tokens,
                "elapsed_ms":state.now.saturating_sub(state.first_fetch.unwrap_or(now)),
                "limits":{"fetches": MAX_FETCHES,"bytes":MAX_BYTES,"tokens":MAX_TOKENS,"elapsed_ms":MAX_WALL_MS}
            });
            session.append(
                Event::PluginCustom {
                    plugin_id: RUNTIME.into(),
                    event_type: if closing { CLOSED } else { PROGRESS }.into(),
                    payload,
                },
                now,
                None,
                source_receipts(session),
                digest,
                true,
            )?;
            state.announced = closing;
            state.published = state.count;
        }
        Ok(closing)
    }
}

/// Link to the timestamped receipts instead of duplicating user URLs and
/// untrusted web text in diagnostics. A returned 403 is evidence of a gap.
fn source_receipts(session: &SessionLog) -> Vec<SessionSeq> {
    let mut results = BTreeMap::new();
    let mut receipts = Vec::new();
    for event in session.iter_events().rev() {
        match &event.payload {
            Event::TurnStart { .. } => break,
            Event::ToolResult {
                step,
                call_id,
                is_error: false,
                ..
            } => {
                results.insert((*step, call_id), event.seq);
            }
            Event::ToolCall {
                step,
                call_id,
                name,
                ..
            } if name == WEB => {
                if let Some(seq) = results.remove(&(*step, call_id)) {
                    receipts.push(seq);
                }
            }
            Event::ToolPtcDispatch {
                name,
                is_error: false,
                ..
            } if name == WEB => receipts.push(event.seq),
            _ => {}
        }
        if receipts.len() == MAX_FETCHES {
            break;
        }
    }
    receipts.sort_unstable();
    receipts
}

impl ToolGuard for WebFetchBudget {
    fn check(&self, exec: &ToolExecutionView) -> Option<ToolGuardDenial> {
        if exec.name != WEB {
            return None;
        }
        // Charge the requested body cap, even for failed reads; match the
        // built-in web_fetch contract. No refund race across concurrent reads.
        let bytes = exec.arguments["max_bytes"]
            .as_u64()
            .unwrap_or(64 * 1024)
            .clamp(1024, 256 * 1024);
        let mut state = self.state.lock().expect("retrieval budget");
        let now = self
            .clock
            .as_ref()
            .map_or(state.now, |c| c.now_ms().max(0) as u64);
        (!state.reserve(bytes, now)).then(|| ToolGuardDenial {
            code: "RETRIEVAL_LIMIT".into(),
            reason: "Retrieval limit reached. No request sent.".into(),
        })
    }
}

/// Prompt-only projection. References stay paired with their original tool
/// calls; never replace tool messages with instructions from a remote page.
pub(super) fn compact(
    session: &SessionLog,
    turn: u32,
    messages: &mut Vec<DerivedModelMessage>,
    header: &EpochHeader,
) {
    projection::apply(messages);
    let mut count = 0;
    let mut reserved = 0;
    for event in session.iter_events().rev() {
        match &event.payload {
            Event::TurnStart { .. } => break,
            Event::PluginCustom {
                plugin_id,
                event_type,
                payload,
            } if plugin_id == RUNTIME && payload["turn"] == turn => {
                if event_type == CLOSED {
                    turn_context::push_note(messages, WRAP.into());
                    return;
                }
                if event_type == PROGRESS {
                    count = payload["fetches"].as_u64().unwrap_or_default();
                    reserved = payload["reserved_bytes"].as_u64().unwrap_or_default();
                    break;
                }
            }
            _ => {}
        }
    }

    if header.tool_names.iter().any(|name| name == WEB) {
        turn_context::push_note(messages, format!(
            "Retrieval limits: {MAX_FETCHES} web_fetch requests including nested calls, {MAX_BYTES} total requested bytes, {MAX_WALL_MS} ms from first fetch, {MAX_TOKENS} reported tokens this turn. Used {count} requests, {reserved} bytes reserved. Check HTTP status and truncation. Use small batches, cite verified sources, and identify gaps."
        ));
    }
}

#[cfg(test)]
mod tests;
