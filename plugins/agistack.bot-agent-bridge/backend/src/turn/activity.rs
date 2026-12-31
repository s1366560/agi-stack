//! Summarize new private Agent session events into owner-visible progress.
//!
//! Only structural facts cross this boundary: the tool name, whether it
//! finished, and a clipped assistant message. Raw tool arguments and tool
//! results are never forwarded. The milestone code is a wake signal for the
//! coordinator; its model decides what the progress means.
use super::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// Longest assistant excerpt forwarded as progress.
const MESSAGE_CHARS: usize = 480;
/// Bound the call-name map if a provider never reports results.
const MAX_OPEN_CALLS: usize = 64;

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Tracker {
    cursor: Option<u64>,
    names: BTreeMap<String, String>,
}

impl Tracker {
    /// Owner-bound long-poll request for events after the cursor.
    pub fn query(&self, sid: &str, wait_ms: u64) -> Value {
        let mut q = json!({"private":true,"session_id":sid,"wait_ms":wait_ms});
        if let Some(seq) = self.cursor {
            q["after_seq"] = json!(seq);
        }
        q
    }

    /// Advance the cursor and return one progress update for the batch,
    /// preferring the latest milestone over ordinary progress.
    pub fn absorb(&mut self, events: &[Value]) -> Option<Value> {
        let mut failed = None;
        let mut milestone = None;
        let mut ordinary = None;
        for event in events {
            if let Some(seq) = event["seq"].as_u64() {
                self.cursor = Some(self.cursor.map_or(seq, |c| c.max(seq)));
            }
            let data = &event["payload"]["data"];
            match event["payload"]["type"].as_str() {
                Some("tool_call") => {
                    let name = clean(data["name"].as_str().unwrap_or_default());
                    if name.is_empty() {
                        continue;
                    }
                    if let Some(id) = data["call_id"].as_str() {
                        if self.names.len() >= MAX_OPEN_CALLS {
                            self.names.pop_first();
                        }
                        self.names
                            .insert(format!("{:x}", Sha256::digest(id)), name.clone());
                    }
                    ordinary = Some(progress_update(&format!("Running {name}"), None));
                }
                Some("tool_result") => {
                    let name = data["call_id"]
                        .as_str()
                        .and_then(|id| self.names.remove(&format!("{:x}", Sha256::digest(id))))
                        .unwrap_or_else(|| "tool".into());
                    if data["is_error"] == true {
                        failed = Some(progress_update(
                            &format!("Failed {name}"),
                            Some(PROGRESS_PEER_TOOL_FAILED),
                        ));
                    } else {
                        milestone = Some(progress_update(
                            &format!("Finished {name}"),
                            Some(PROGRESS_PEER_TOOL_FINISHED),
                        ));
                    }
                }
                Some("assistant_message") if data["interrupted"] != true => {
                    let text = message_text(data);
                    if !text.is_empty() {
                        milestone = Some(progress_update(&text, Some(PROGRESS_PEER_MESSAGE)));
                    }
                }
                _ => {}
            }
        }
        failed.or(milestone).or(ordinary)
    }
}

fn clean(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect::<String>()
        .trim()
        .to_string()
}

fn message_text(data: &Value) -> String {
    let joined = data["content"]
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter(|b| b["kind"] == "text")
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let trimmed = joined.trim();
    let mut out: String = trimmed.chars().take(MESSAGE_CHARS).collect();
    if out.len() < trimmed.len() {
        out.push_str("...");
    }
    out
}

#[cfg(test)]
#[path = "activity_tests.rs"]
mod tests;
