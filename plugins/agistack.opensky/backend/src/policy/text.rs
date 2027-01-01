//! Floating bar model policy. Screen pixels and driver handles never enter this guest.
use agistack_opensky_contracts::TOOL_DESKTOP;
use serde::Deserialize;
use serde_json::{json, Value};

pub(super) const CONTROL_PREFERENCE: &str =
    "Prefer single-use `click_control` refs when available; never reuse an expired ref.";

#[derive(Deserialize)]
struct Context {
    locale: String,
    title: Option<String>,
    app: Option<String>,
    controls: Vec<Control>,
}

#[derive(Deserialize)]
struct Control {
    control_ref: String,
    role: String,
    name: String,
}

pub(super) fn session(input: Value) -> Option<Value> {
    let context: Context = serde_json::from_value(input).ok()?;
    let safe_locale = context.locale;
    let safe_title = context.title.as_deref().unwrap_or("Unknown Window");
    let safe_app = context.app.as_deref().unwrap_or("unknown");
    let mut prompt = format!(
        "You are Opensky Desktop Assistant (locale: {safe_locale}).\n\
         Operate the user's desktop strictly through the `{TOOL_DESKTOP}` tool.\n\
         Rules:\n\
         1. Emit only validated closed-set actions (click, double_click, right_click, middle_click, move, drag, scroll, type, press, wait, screenshot, label, zoom, click_control), max 16 per batch.\n\
         2. Every action MUST include a non-empty `effect` string and coordinates normalized to 0..=1000.\n\
         3. {CONTROL_PREFERENCE}\n\
         4. Limit `zoom` close-ups to at most 3 crops per turn.\n\
         5. Never retry automatically after user denial, emergency stop, or focus/pixel drift.\n\
         Current foreground window: \"{safe_title}\" (app: {safe_app})."
    );

    if !context.controls.is_empty() {
        prompt.push_str("\nVisible sanitized controls (single-use refs):");
        for c in context.controls {
            prompt.push_str(&format!(
                "\n- {} [{}] \"{}\"",
                c.control_ref, c.role, c.name
            ));
        }
    }
    Some(json!({
        "instruction": prompt,
        "allowed_tools": [TOOL_DESKTOP],
    }))
}
