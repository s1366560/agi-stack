//! A model can drop an already-read screenshot from subsequent requests and
//! later show it again. Only an existing, still-visible tool ImageRef can be
//! affected. This projection cannot resolve a blob or undo a durable offload.
use std::collections::BTreeMap;

use serde_json::{json, Value};

use super::session::{ContentBlock, SessionEventEnvelope, SessionEventPayload, SurfaceOp};
use super::tool_pipeline::{ToolCallContext, ToolExecutionView, ToolPipelineOutcome};

const MARKER: &str = "screenshot_history";

/// Bind the decision to the actual successful dispatch, independently of tool
/// output, tool-call IDs (which can be reused), and any later catalog changes.
pub(super) fn record(
    ctx: &ToolCallContext<'_>,
    view: &ToolExecutionView,
    result: &mut ToolPipelineOutcome,
) {
    if result.is_error || result.error.is_some() {
        return;
    }
    let change = view.arguments.get("screenshotHistory").filter(|_| {
        ctx.step
            .get(&view.name)
            .and_then(|tool| tool.input_schema.as_ref())
            .is_some_and(|schema| schema["properties"]["screenshotHistory"].is_object())
    });
    if change.is_none()
        && !result
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ImageRef { .. }))
    {
        return;
    }
    let Some(provider) = ctx.host.screenshot_history_provider(&view.name) else {
        return;
    };
    if let Some(Value::Object(meta)) = result.meta.as_mut() {
        meta.insert(
            MARKER.into(),
            json!({"provider": provider, "session": ctx.session_id, "change": change}),
        );
    }
}

// A spill can replace a result at a later sequence, but retains the original
// model turn and step. Use those to determine when an image was first shown.
type Position = (u32, u32);

fn marker(event: &SessionEventEnvelope) -> Option<(&Value, Position)> {
    let SessionEventPayload::ToolResult {
        turn,
        step,
        is_error: false,
        error: None,
        meta: Some(meta),
        ..
    } = &event.payload
    else {
        return None;
    };
    Some((meta.get(MARKER)?, (*turn, *step)))
}

/// Include the session in the scope because forks share a prefix of events.
/// A child must inherit its parent's omissions without gaining a restore handle.
type Scope = (String, String);
fn scope(value: &Value) -> Option<Scope> {
    Some((
        value["provider"].as_str()?.into(),
        value["session"].as_str()?.into(),
    ))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ScreenshotHistory {
    released: BTreeMap<Scope, BTreeMap<String, Position>>,
}

impl ScreenshotHistory {
    pub(super) fn update(&mut self, event: &SessionEventEnvelope) -> bool {
        // Replacing output with a spill preview must never replay an old decision.
        if !matches!(event.surface_op, Some(SurfaceOp::Append)) {
            return false;
        }
        let Some((value, position)) = marker(event) else {
            return false;
        };
        let Some(change) = value["change"].as_object() else {
            return false;
        };
        let Some(key) = scope(value) else {
            return false;
        };
        let ids = |name: &str| {
            change
                .get(name)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
        };
        let released = self.released.entry(key).or_default();
        let mut changed = false;
        for id in ids("release") {
            released.insert(id.to_owned(), position);
            changed = true;
        }
        for id in ids("restore") {
            changed |= released.remove(id).is_some();
        }
        changed
    }

    pub(super) fn omits(&self, event: &SessionEventEnvelope, media_id: &str) -> bool {
        let Some((value, source)) = marker(event) else {
            return false;
        };
        let Some(key) = scope(value) else {
            return false;
        };
        // Identical pixels may get the same content-addressed ID. Keep every
        // fresh capture through its first model step, including parallel calls.
        self.released
            .get(&key)
            .and_then(|ids| ids.get(media_id))
            .is_some_and(|at| source < *at)
    }
}

#[cfg(test)]
mod tests;
