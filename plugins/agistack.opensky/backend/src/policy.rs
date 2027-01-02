//! Versioned policy implementation for the desktop assistant guest.
pub use agistack_opensky_contracts::driver_policy::{
    badges, bind_workflow_placeholders, classify_risk, commands, escape_hidden_chars,
    higher_risk_cost, layout_numbered_badges, normalize_shortcut, parse_protocol_command, risk,
    structural_risk_floor, validate_desktop_batch, workflows, BrowserCommand, ControlRect,
    LearningCommand, LocalCommand, NumberedBadge, PolicyError, RiskContext, RiskCost, RiskVerdict,
    StructuralRiskFloor, ValidatedBatch, MAX_BATCH_SIZE, MAX_NUMBERED_BADGES,
};
use agistack_opensky_contracts::{DesktopActionDto, OpenskyWorkflowStepDto};
use serde_json::{json, Value};
mod compiler;
mod steps;
mod workflow;
pub use compiler::compile_workflow_step;
mod catalog;
#[cfg(test)]
mod tests;
pub use catalog::catalog;
mod text;
mod voice;

/// Import-free guest policy dispatcher for the current desktop generation.
pub fn dispatch(operation: &str, input: Value) -> Option<Value> {
    match operation {
        "opensky.presentation" => Some(catalog::presentation()),
        "opensky.text" => text::session(input),
        "opensky.voice" => Some(voice::session(input["locale"].as_str()?)),
        "opensky.validate_batch" => {
            let batch: Vec<DesktopActionDto> = serde_json::from_value(input).ok()?;
            match validate_desktop_batch(&batch) {
                Ok(validated) => {
                    serde_json::to_value(json!({ "ok": true, "batch": validated })).ok()
                }
                Err(err) => serde_json::to_value(json!({ "ok": false, "error": err })).ok(),
            }
        }
        "opensky.parse_command" => {
            let text = input.get("text")?.as_str()?;
            serde_json::to_value(parse_protocol_command(text)).ok()
        }
        "opensky.schedule_step" => {
            let index = input["index"].as_u64()?;
            if index >= input["total"].as_u64()? {
                return None;
            }
            let action = input["action"].as_str()?;
            let wait_ms = match action {
                "wait" => input["duration_ms"].as_u64().unwrap_or(400),
                "wait_for" => input["duration_ms"].as_u64().unwrap_or(5_000),
                _ => 0,
            }
            .min(15_000);
            serde_json::to_value(agistack_opensky_contracts::resource::StepSchedule {
                index: index.try_into().ok()?,
                input: matches!(
                    action,
                    "click" | "press" | "type" | "scroll" | "expect" | "wait_for"
                ),
                screen: matches!(action, "click" | "scroll"),
                wait_ms,
                poll_ms: 40,
            })
            .ok()
        }
        "opensky.structural_risk" | "opensky.classify_risk" => {
            let action: DesktopActionDto =
                serde_json::from_value(input.get("action")?.clone()).ok()?;
            let ctx: RiskContext = input
                .get("context")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .ok()?
                .unwrap_or_default();
            if operation == "opensky.structural_risk" {
                serde_json::to_value(structural_risk_floor(&action, &ctx)).ok()
            } else {
                serde_json::to_value(classify_risk(&action, &ctx)).ok()
            }
        }
        "opensky.workflow_edit" => {
            serde_json::to_value(workflow::edit(serde_json::from_value(input).ok()?)).ok()
        }
        "opensky.workflow_order" | "opensky.workflow_select" => {
            let items: Vec<agistack_opensky_contracts::resource::WorkflowRef> =
                serde_json::from_value(input.get("items")?.clone()).ok()?;
            if operation == "opensky.workflow_order" {
                serde_json::to_value(workflow::order(&items)).ok()
            } else {
                serde_json::to_value(workflow::select(input["target"].as_str()?, &items)).ok()
            }
        }
        "opensky.lesson_steps" => {
            serde_json::to_value(workflow::lesson_steps(serde_json::from_value(input).ok()?)).ok()
        }
        "opensky.lesson" => serde_json::to_value(workflow::lesson(input["name"].as_str()?)).ok(),
        "opensky.compile_workflow_step" => {
            let line = input.get("line")?.as_str()?;
            let allow_states = input
                .get("allow_states")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            match compile_workflow_step(line, allow_states) {
                Ok(step) => serde_json::to_value(json!({ "ok": true, "step": step })).ok(),
                Err(err) => serde_json::to_value(json!({ "ok": false, "error": err })).ok(),
            }
        }
        "opensky.bind_workflow" => {
            let steps: Vec<OpenskyWorkflowStepDto> =
                serde_json::from_value(input.get("steps")?.clone()).ok()?;
            let vars = serde_json::from_value(input.get("variables")?.clone()).ok()?;
            match bind_workflow_placeholders(&steps, &vars) {
                Ok(bound) => serde_json::to_value(json!({ "ok": true, "steps": bound })).ok(),
                Err(err) => serde_json::to_value(json!({ "ok": false, "error": err })).ok(),
            }
        }
        "opensky.layout_badges" => {
            let controls: Vec<ControlRect> =
                serde_json::from_value(input.get("controls")?.clone()).ok()?;
            let max_count = input
                .get("max_count")
                .and_then(Value::as_u64)
                .map(|n| n.min(MAX_NUMBERED_BADGES as u64) as usize)
                .unwrap_or(MAX_NUMBERED_BADGES);
            serde_json::to_value(layout_numbered_badges(&controls, max_count)).ok()
        }
        _ => None,
    }
}
