//! Only shorten provider-facing copies, never journaled responses or evidence.
use super::{MAX_FETCHES, WEB};
use crate::agent::session::{ContentBlock, DerivedModelMessage};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

const SAMPLE: usize = 1536;

fn excerpt(text: &mut String, limit: usize) {
    if text.len() > limit {
        text.truncate(text.floor_char_boundary(limit));
        text.push_str("… [excerpt]");
    }
}

fn compact_fetch(text: &mut String, limit: usize) {
    if text.len() <= limit {
        return;
    }
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        if let Some(body) = value["body"].as_str() {
            // Keep status and truncation independent of body length and JSON
            // escaping. The paired tool call already holds the exact URL.
            let mut sample = body[..body.floor_char_boundary(limit)].to_owned();
            while json!(sample).to_string().len() > limit + 2 {
                sample.truncate(sample.floor_char_boundary(sample.len() / 2));
            }
            *text = json!({
                "status":value["status"].as_u64(),
                "truncated":value["truncated"].as_bool(),
                "excerpt":sample
            })
            .to_string();
            return;
        }
    }
    excerpt(text, limit);
}

fn compact_preview(preview: &mut String, limit: usize) {
    if preview.len() > limit {
        // The spill preview carries the HTTP envelope at either end. Preserve
        // both ends and leave the spill ID intact for targeted reads.
        let head = &preview[..preview.floor_char_boundary(limit / 2)];
        let tail = &preview[preview.ceil_char_boundary(preview.len() - limit / 2)..];
        *preview = format!("{head}… [excerpt] …{tail}");
    }
}

// PTC returns both the script's own output and duplicated raw records.
// Preserve the generated answer and cursors. Only shorten nested web page
// copies and spill reads whose IDs came from an actual web_fetch result.
fn compact_program(text: &mut String, web_spills: &BTreeSet<String>) {
    if text.len() <= SAMPLE {
        return;
    }
    let Ok(mut reply) = serde_json::from_str::<Value>(text) else {
        return;
    };
    let Some(records) = reply.get_mut("tool_records").and_then(Value::as_array_mut) else {
        return;
    };
    let mut changed = false;
    for record in records {
        let key = match record["tool"].as_str() {
            Some(WEB) => "body",
            Some("spill_read")
                if record["arguments"]["spill_id"]
                    .as_str()
                    .is_some_and(|id| web_spills.contains(id)) =>
            {
                "text"
            }
            _ => continue,
        };
        let Some(output) = record.get_mut("output").and_then(Value::as_object_mut) else {
            continue;
        };
        if let Some(Value::String(body)) = output.get_mut(key) {
            if body.len() > SAMPLE {
                excerpt(body, SAMPLE);
                output.insert("excerpted".into(), Value::Bool(true));
                changed = true;
            }
        }
    }
    if changed {
        *text = reply.to_string();
    }
}

pub(super) fn apply(messages: &mut [DerivedModelMessage]) {
    let mut calls = BTreeMap::new();
    let mut web_spills = BTreeSet::new();
    let mut programs = Vec::new();
    let mut indices = Vec::new();
    let mut size = 0usize;
    for (index, msg) in messages.iter().enumerate() {
        if !msg.tool_calls.is_empty() {
            calls.clear();
            for call in &msg.tool_calls {
                if matches!(call.name.as_str(), WEB | "run_code") {
                    calls.insert(&call.call_id, call.name.as_str());
                }
            }
        }
        if msg.is_error {
            continue;
        }
        match msg.call_id.as_ref().and_then(|id| calls.get(id)).copied() {
            Some("run_code") => programs.push(index),
            Some(WEB) => {
                for block in &msg.content {
                    match block {
                        ContentBlock::Text { text } => size = size.saturating_add(text.len()),
                        ContentBlock::SpillPreview {
                            preview, spill_id, ..
                        } => {
                            size = size.saturating_add(preview.len());
                            web_spills.insert(spill_id.clone());
                        }
                        _ => {}
                    }
                }
                indices.push(index);
            }
            _ => {}
        }
    }
    for index in programs {
        for block in &mut messages[index].content {
            if let ContentBlock::Text { text } = block {
                compact_program(text, &web_spills);
            }
        }
    }
    if size > 48 * 1024 {
        for (n, index) in indices.into_iter().rev().enumerate() {
            let limit = if n < MAX_FETCHES { SAMPLE } else { 128 };
            for block in &mut messages[index].content {
                match block {
                    ContentBlock::Text { text } => compact_fetch(text, limit),
                    ContentBlock::SpillPreview { preview, .. } => compact_preview(preview, limit),
                    _ => {}
                }
            }
        }
    }
}
