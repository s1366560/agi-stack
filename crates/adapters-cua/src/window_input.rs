//! Background keyboard vocabulary and window capabilities shared by raw and QuickJS callers.
use crate::{DshCuaError, DshCuaRequest};
use serde::Deserialize;
use serde_json::Value;

fn invalid(reason: &str) -> DshCuaError {
    DshCuaError::new("INVALID_PARAMS", reason)
}

fn modifier(value: &str) -> Option<&'static str> {
    match value.to_ascii_lowercase().as_str() {
        "control" | "ctrl" => Some("control"),
        "shift" => Some("shift"),
        "alt" | "option" => Some("alt"),
        "meta" | "command" | "cmd" | "win" | "super" => Some("meta"),
        _ => None,
    }
}

fn key(name: &str) -> Option<String> {
    let value = name.to_ascii_lowercase();
    if value.len() == 1 && value.as_bytes()[0].is_ascii_alphanumeric() {
        return Some(value);
    }
    if let Some(m) = modifier(&value) {
        return Some(
            match m {
                "control" => "Control",
                "shift" => "Shift",
                "alt" => "Alt",
                _ => "Meta",
            }
            .to_string(),
        );
    }
    let canonical = match value.as_str() {
        "return" => "Enter",
        "esc" => "Escape",
        "left" => "ArrowLeft",
        "right" => "ArrowRight",
        "up" => "ArrowUp",
        "down" => "ArrowDown",
        _ => [
            "Enter",
            "Tab",
            "Space",
            "Backspace",
            "Escape",
            "Delete",
            "ArrowUp",
            "ArrowDown",
            "ArrowLeft",
            "ArrowRight",
            "Home",
            "End",
            "PageUp",
            "PageDown",
            "Insert",
            "F1",
            "F2",
            "F3",
            "F4",
            "F5",
            "F6",
            "F7",
            "F8",
            "F9",
            "F10",
            "F11",
            "F12",
        ]
        .into_iter()
        .find(|s| s.eq_ignore_ascii_case(name))?,
    };
    Some(canonical.into())
}

pub(crate) fn validate(req: &DshCuaRequest) -> Result<(), DshCuaError> {
    let method = req.method.as_str();
    let p = &req.params;
    if method == "getInputCapabilities" && p.as_object().is_none_or(|o| o.len() != 2) {
        return Err(invalid(
            "getInputCapabilities accepts only appHandle and windowId",
        ));
    }
    if method == "drag" && p.get("elementId").is_some() {
        return Err(invalid("drag requires two screenshot points"));
    }
    if matches!(method, "sendKeyEvent" | "pressKey") && p["key"].as_str().and_then(key).is_none() {
        return Err(invalid("unsupported key name; use typeText for text"));
    }
    if let Some(modifiers) = p["modifiers"].as_array() {
        if !matches!(method, "click" | "drag" | "pressKey") {
            return Err(invalid("modifiers require click, drag or pressKey"));
        }
        let mut seen = std::collections::BTreeSet::new();
        for m in modifiers {
            let name = m
                .as_str()
                .and_then(modifier)
                .ok_or_else(|| invalid("unknown modifier"))?;
            if !seen.insert(name) || p["key"].as_str().and_then(modifier) == Some(name) {
                return Err(invalid("duplicate modifier"));
            }
        }
    }
    Ok(())
}

/// Canonical names keep held input identity stable across separate programs.
pub(crate) fn canonical(req: &DshCuaRequest) -> Option<DshCuaRequest> {
    if req.params.get("modifiers").is_none() && req.params.get("key").is_none() {
        return None;
    }
    let mut native = req.clone();
    if let Some(name) = req.params["key"].as_str().and_then(key) {
        native.params["key"] = Value::String(name);
    }
    if let Some(items) = native
        .params
        .get_mut("modifiers")
        .and_then(Value::as_array_mut)
    {
        for item in items {
            if let Some(m) = item.as_str().and_then(modifier) {
                *item = Value::String(m.into());
            }
        }
    }
    Some(native)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WindowCapabilities {
    pointer: Pointer,
    keyboard: Keyboard,
    screenshot: bool,
    overlay: bool,
    coordinate_space: String,
    limitations: Vec<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pointer {
    #[serde(rename = "move")]
    movement: bool,
    click: bool,
    drag: bool,
    scroll: bool,
    toggle: bool,
    buttons: Vec<String>,
    double_click: bool,
}
#[derive(Deserialize)]
struct Keyboard {
    text: bool,
    press: bool,
    hold: bool,
    modifiers: Vec<String>,
}

pub(crate) fn check_window(value: &Value, methods: Option<&[&str]>) -> Result<(), DshCuaError> {
    let malformed = || {
        DshCuaError::new(
            "INVALID_PROVIDER_RESPONSE",
            "invalid window input capabilities",
        )
    };
    let w: WindowCapabilities = serde_json::from_value(value.clone()).map_err(|_| malformed())?;
    let p = w.pointer;
    let k = w.keyboard;
    let flags = [
        ("mouseMove", p.movement),
        ("click", p.click),
        ("drag", p.drag),
        ("scroll", p.scroll),
        ("toggleMouse", p.toggle),
        ("pressKey", k.press),
        ("typeText", k.text),
        ("sendKeyEvent", k.hold),
        ("screenshot", w.screenshot),
    ];
    if flags
        .iter()
        .any(|(name, yes)| *yes && methods.is_none_or(|list| !list.contains(name)))
        || p.buttons
            .iter()
            .any(|b| !matches!(b.as_str(), "left" | "right" | "middle"))
        || k.modifiers.iter().any(|m| modifier(m).is_none())
        || p.double_click && (!p.click || !p.buttons.iter().any(|b| b == "left"))
        || !matches!(w.coordinate_space.as_str(), "screenshot" | "none")
        || w.coordinate_space == "screenshot" && !w.screenshot
        || w.overlay && !(p.movement || p.click || p.drag || p.scroll || p.toggle)
        || w.limitations.len() > 32
        || w.limitations.iter().any(|l| l.len() > 1024)
    {
        return Err(malformed());
    }
    Ok(())
}
