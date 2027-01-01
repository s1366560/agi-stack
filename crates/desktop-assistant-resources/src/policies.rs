//! Decisions belong to the policy module of the admitted activation. Driver
//! checks still bind executable commands to user intent and enforce consent.
use crate::plugin::OpenskyState;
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

// Prepare a generation's UI copy and skill before publishing any callbacks.
#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Presentation {
    pub tray: String,
    pub idle_tray: String,
    pub voice_ready: String,
    pub voice_active: String,
    pub setup_message: String,
    pub setup_hint: String,
    pub skill: Value,
}

impl Presentation {
    pub fn parse(value: Value) -> agistack_runtime::RuntimeResult<Self> {
        let invalid =
            || agistack_runtime::RuntimeError::Other("invalid desktop presentation".into());
        if value.to_string().len() > 32 * 1024 {
            return Err(invalid());
        }
        let result: Self = serde_json::from_value(value).map_err(|_| invalid())?;
        let skill = &result.skill;
        if skill["name"] != "opensky-desktop"
            || skill["allowed_tools"] != json!([agistack_opensky_contracts::TOOL_DESKTOP])
            || skill.as_object().is_none_or(|object| object.len() != 5)
            || !["description", "when_to_use", "body"]
                .iter()
                .all(|key| skill[*key].as_str().is_some_and(|s| !s.trim().is_empty()))
        {
            return Err(invalid());
        }
        Ok(result)
    }
}

// The optional in-host adapter supplies its package policy at activation.
// A signed v3 activation must always call the admitted generation.
pub(crate) async fn session<T: DeserializeOwned>(
    state: &OpenskyState,
    principal: &PrincipalContext,
    operation: &str,
    input: Value,
) -> Result<T, String> {
    #[cfg(any(feature = "legacy", test))]
    if state.host().manifest().delivery.is_none() {
        let value = state
            .legacy_policy
            .and_then(|policy| policy(operation, input))
            .ok_or_else(|| format!("missing legacy policy for {operation}"))?;
        return serde_json::from_value(value)
            .map_err(|_| format!("invalid response for {operation}"));
    }
    decide(state.host(), principal, operation, input).await
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TextPolicy {
    pub instruction: String,
    pub allowed_tools: [String; 1],
}

impl TextPolicy {
    fn validate(self) -> Result<Self, String> {
        if self.instruction.trim().is_empty()
            || self.instruction.len() > 64 * 1024
            || self.allowed_tools[0] != agistack_opensky_contracts::TOOL_DESKTOP
        {
            return Err("invalid desktop text interface".into());
        }
        Ok(self)
    }
}

pub(crate) async fn text(
    state: &OpenskyState,
    caller: &PrincipalContext,
    context: Value,
) -> Result<TextPolicy, String> {
    let policy: TextPolicy = session(state, caller, "opensky.text", context).await?;
    policy.validate()
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct VoicePolicy {
    pub instruction: String,
    pub tool: Value,
}

impl VoicePolicy {
    fn validate(self) -> Result<Self, String> {
        // The guest describes the model interface. It cannot add executable tools,
        // change the action limits, or bypass host consent and input validation.
        let params = &self.tool["parameters"];
        let actions = &params["properties"]["actions"];
        if self.instruction.trim().is_empty()
            || self.instruction.len() > 16 * 1024
            || self.tool["name"] != agistack_opensky_contracts::TOOL_DESKTOP
            || self.tool.to_string().len() > 32 * 1024
            || params["type"] != "object"
            || actions["type"] != "array"
            || !actions["maxItems"]
                .as_u64()
                .is_some_and(|n| (1..=crate::policy::MAX_BATCH_SIZE as u64).contains(&n))
        {
            return Err("invalid voice interface".into());
        }
        Ok(self)
    }
}

pub(crate) async fn voice(
    state: &OpenskyState,
    caller: &PrincipalContext,
    locale: &str,
) -> Result<VoicePolicy, String> {
    let policy: VoicePolicy =
        session(state, caller, "opensky.voice", json!({"locale":locale})).await?;
    policy.validate()
}

pub(crate) async fn command(
    state: &OpenskyState,
    principal: &PrincipalContext,
    text: &str,
) -> Result<Option<LocalCommand>, String> {
    // Emergency stop must work even if the guest policy engine has failed.
    if text.trim() == "/stop" {
        return Ok(Some(LocalCommand::Stop));
    }
    let selected: Option<LocalCommand> = session(
        state,
        principal,
        "opensky.parse_command",
        json!({"text":text}),
    )
    .await?;
    authorize_directive(text, selected)
}

fn authorize_directive(
    text: &str,
    selected: Option<LocalCommand>,
) -> Result<Option<LocalCommand>, String> {
    // The driver must never execute an action or argument the user didn't submit.
    if selected != parse_protocol_command(text) {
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
    fn presentation_cannot_register_another_skill_or_grant_tools() {
        let original = json!({
            "tray":"ready", "idle_tray":"idle", "voice_ready":"ready", "voice_active":"active",
            "setup_hint":"configure", "setup_message":"missing",
            "skill": {
                "name":"opensky-desktop", "description":"uses the desktop", "when_to_use":"on request",
                "body":"package instructions", "allowed_tools":["desktop"]
            }
        });
        assert!(Presentation::parse(original.clone()).is_ok());
        for (key, replacement) in [
            ("name", json!("someone-else")),
            ("allowed_tools", json!(["desktop", "other"])),
            ("invocation", json!("automatic")),
        ] {
            let mut invalid = original.clone();
            invalid["skill"][key] = replacement;
            assert!(Presentation::parse(invalid).is_err());
        }
    }

    #[test]
    fn text_policy_cannot_broaden_the_allowed_tools_or_set_other_agent_fields() {
        let parse = |value| {
            serde_json::from_value::<TextPolicy>(value)
                .ok()
                .and_then(|policy| policy.validate().ok())
        };
        let valid = json!({"instruction":"new wording", "allowed_tools":["desktop"]});
        assert!(parse(valid.clone()).is_some());
        for tools in [json!([]), json!(["other"]), json!(["desktop", "other"])] {
            let mut invalid = valid.clone();
            invalid["allowed_tools"] = tools;
            assert!(parse(invalid).is_none());
        }
        let mut extra = valid.clone();
        extra["session_id"] = json!("override");
        assert!(parse(extra).is_none());
        for instruction in [" ".to_string(), "x".repeat(64 * 1024 + 1)] {
            let mut invalid = valid.clone();
            invalid["instruction"] = json!(instruction);
            assert!(parse(invalid).is_none());
        }
    }

    #[test]
    fn package_cannot_replace_the_submitted_directive() {
        let click = Some(LocalCommand::Click);
        assert!(authorize_directive("/click", click.clone()).is_ok());
        assert!(authorize_directive("please click", click.clone()).is_err());
        assert!(authorize_directive("/scroll 5", click).is_err());
        assert!(authorize_directive("/scroll 5", Some(LocalCommand::Scroll { dy: 6 })).is_err());
    }

    #[test]
    fn voice_interfaces_can_change_text_but_cannot_change_the_driver() {
        let policy = || VoicePolicy {
            instruction: "A different locale or wording".into(),
            tool: json!({
                "name": agistack_opensky_contracts::TOOL_DESKTOP,
                "parameters": {"type": "object", "properties": {
                    "actions": {"type": "array", "maxItems": 16}
                }}
            }),
        };
        assert!(policy().validate().is_ok());
        let mut other = policy();
        other.tool["name"] = json!("different");
        assert!(other.validate().is_err());
        let mut oversized = policy();
        oversized.tool["parameters"]["properties"]["actions"]["maxItems"] = json!(17);
        assert!(oversized.validate().is_err());
    }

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
