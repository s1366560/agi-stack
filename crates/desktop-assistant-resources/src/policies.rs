//! Decisions belong to the policy module of the admitted activation. Driver
//! checks still bind executable commands to user intent and enforce consent.
use crate::policy::{
    layout_numbered_badges, parse_protocol_command, ControlRect, LocalCommand, NumberedBadge,
    ValidatedBatch, MAX_NUMBERED_BADGES,
};
use agistack_opensky_contracts::{
    resource::StepSchedule, DesktopActionDto, OpenskyWorkflowStepDto,
};
use agistack_runtime::{PrincipalContext, ScopedHostApi};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

pub(crate) async fn decide<T: DeserializeOwned>(
    host: &ScopedHostApi,
    principal: &PrincipalContext,
    operation: &str,
    input: Value,
) -> Result<T, String> {
    let value = host
        .resource_policy(principal, operation, input)
        .await
        .map_err(|e| e.to_string())?;
    serde_json::from_value(value).map_err(|_| format!("invalid response for {operation}"))
}

pub(crate) async fn command(
    host: &ScopedHostApi,
    principal: &PrincipalContext,
    text: &str,
) -> Result<Option<LocalCommand>, String> {
    let authorized = parse_protocol_command(text);
    // Emergency stop must work even if the guest policy engine has failed.
    if host.manifest().delivery.is_none() || authorized == Some(LocalCommand::Stop) {
        return Ok(authorized);
    }
    let selected: Option<LocalCommand> = decide(
        host,
        principal,
        "opensky.parse_command",
        json!({"text":text}),
    )
    .await?;
    if selected != authorized {
        return Err("command differs from the submitted directive".into());
    }
    Ok(selected)
}

pub(crate) async fn badges(
    host: &ScopedHostApi,
    principal: &PrincipalContext,
    rects: &[ControlRect],
) -> Result<Vec<NumberedBadge>, String> {
    if host.manifest().delivery.is_none() {
        return Ok(layout_numbered_badges(rects, MAX_NUMBERED_BADGES));
    }
    let result: Vec<NumberedBadge> = decide(
        host,
        principal,
        "opensky.layout_badges",
        json!({"controls":rects,"max_count":MAX_NUMBERED_BADGES}),
    )
    .await?;
    verify_badges(rects, &result)?;
    Ok(result)
}

fn verify_badges(rects: &[ControlRect], result: &[NumberedBadge]) -> Result<(), String> {
    if result.len() > MAX_NUMBERED_BADGES {
        return Err("too many numbered controls".into());
    }
    let mut seen = std::collections::HashSet::new();
    for (idx, b) in result.iter().enumerate() {
        let Some(r) = rects.iter().find(|r| r.control_ref == b.control_ref) else {
            return Err("unknown control reference".into());
        };
        if !seen.insert(&b.control_ref)
            || b.number != idx as u32 + 1
            || r.label != b.label
            || r.role != b.role
            || ![b.x, b.y, b.width, b.height, b.target_x, b.target_y]
                .into_iter()
                .all(f64::is_finite)
            || b.width <= 0.0
            || b.height <= 0.0
            || (b.target_x - (r.x + r.width / 2.0)).abs() > 0.001
            || (b.target_y - (r.y + r.height / 2.0)).abs() > 0.001
        {
            return Err("invalid numbered control".into());
        }
    }
    Ok(())
}

pub(crate) async fn validate_batch(
    host: &ScopedHostApi,
    principal: &PrincipalContext,
    actions: &[DesktopActionDto],
) -> Result<ValidatedBatch, String> {
    let canonical = crate::policy::validate_desktop_batch(actions).map_err(|e| e.to_string())?;
    if host.manifest().delivery.is_none() {
        return Ok(canonical);
    }
    let mut reply: Value =
        decide(host, principal, "opensky.validate_batch", json!(actions)).await?;
    if reply["ok"] != true {
        return Err("desktop batch rejected by policy".into());
    }
    let batch: ValidatedBatch =
        serde_json::from_value(reply["batch"].take()).map_err(|_| "invalid desktop batch")?;
    if batch != canonical {
        return Err("desktop batch differs from submitted actions".into());
    }
    Ok(batch)
}

pub(crate) async fn schedule(
    host: &ScopedHostApi,
    principal: &PrincipalContext,
    index: usize,
    total: usize,
    step: &OpenskyWorkflowStepDto,
) -> Result<StepSchedule, String> {
    let input = matches!(
        step.action.as_str(),
        "click" | "press" | "type" | "scroll" | "expect" | "wait_for"
    );
    let screen = matches!(step.action.as_str(), "click" | "scroll");
    if host.manifest().delivery.is_none() {
        let default = if step.action == "wait_for" { 5000 } else { 400 };
        return Ok(StepSchedule {
            index,
            input,
            screen,
            wait_ms: step.duration_ms.unwrap_or(default).min(15_000),
            poll_ms: 40,
        });
    }
    let mut plan: StepSchedule = decide(
        host,
        principal,
        "opensky.schedule_step",
        json!({
            "index":index,"total":total,"action":step.action,"duration_ms":step.duration_ms
        }),
    )
    .await?;
    if plan.index != index || plan.wait_ms > 15_000 || !(10..=1_000).contains(&plan.poll_ms) {
        return Err("invalid workflow schedule".into());
    }
    plan.input |= input;
    plan.screen |= screen;
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_cannot_retarget_or_rename_a_control() {
        let rects = [ControlRect {
            control_ref: "control".into(),
            label: "Save".into(),
            role: "button".into(),
            x: 10.,
            y: 30.,
            width: 24.,
            height: 50.,
        }];
        let mut result = layout_numbered_badges(&rects, MAX_NUMBERED_BADGES);
        assert_eq!(result.len(), 1);
        verify_badges(&rects, &result).unwrap();
        result[0].target_x += 20.;
        assert!(verify_badges(&rects, &result).is_err());
        result[0].target_x -= 20.;
        result[0].label = "Cancel".into();
        assert!(verify_badges(&rects, &result).is_err());
    }
}
