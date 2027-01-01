//! Model tool declaration and guide shipped with the desktop package.
use agistack_opensky_contracts::{OPENSKY_PLUGIN_ID, TOOL_DESKTOP};
use serde_json::{json, Value};

pub(super) fn presentation() -> Value {
    json!({
        "tray": "Opensky Desktop Assistant",
        "idle_tray": "Opensky Desktop Assistant (Idle)",
        "voice_active": "Live voice session active.",
        "voice_ready": "Ready for live voice with {provider}/{model}.",
        "setup_message": "No Realtime multimodal model is configured. Configure Gemini Live or OpenAI Realtime in Settings -> Models -> Realtime Multimodal Model.",
        "setup_hint": "Open Settings -> Models -> Realtime Multimodal Model and select Gemini Live or OpenAI Realtime with a saved Vault API key.",
        "skill": skill(),
    })
}

fn skill() -> Value {
    json!({
        "name": "opensky-desktop",
        "description": "Control the local desktop safely via the Opensky `desktop` tool with risk-classified Host consent and drift protection.",
        "when_to_use": "Use when assisting with native desktop applications, UI inspection, or replayable desktop workflows.",
        "body": format!("# Opensky Desktop Guide\n\nUse the `desktop` tool with validated closed-set batches (1..=16 steps), mandatory `effect`, and 0..=1000 normalized coordinates. Respect user consent denials and never retry after focus or pixel drift. {}", super::text::CONTROL_PREFERENCE),
        "allowed_tools": [TOOL_DESKTOP],
    })
}

pub fn catalog(mut payload: Value) -> Value {
    let mut tools = payload["tools"].as_array().cloned().unwrap_or_default();
    if !tools.iter().any(|t| t["name"] == TOOL_DESKTOP) {
        tools.push(desktop_tool_catalog_entry());
    }
    payload["tools"] = json!(tools);
    payload
}

fn desktop_tool_catalog_entry() -> Value {
    json!({
        "name": TOOL_DESKTOP,
        "plugin_id": OPENSKY_PLUGIN_ID,
        "description": "Execute a validated closed-set batch of desktop actions (click, double_click, right_click, middle_click, move, drag, scroll, type, press, wait, screenshot, label, zoom, click_control) behind risk classification, Host consent, and post-approval drift verification.",
        "read_only": false,
        "mutating": true,
        "elevated": true,
        "host_consent_surface": true,
        "input_schema": {
            "type": "object",
            "required": ["actions"],
            "properties": {
                "actions": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 16,
                    "items": {
                        "type": "object",
                        "required": ["action", "effect"],
                        "properties": {
                            "action": { "type": "string" },
                            "effect": { "type": "string" },
                            "x": { "type": "number", "minimum": 0, "maximum": 1000 },
                            "y": { "type": "number", "minimum": 0, "maximum": 1000 },
                            "to_x": { "type": "number", "minimum": 0, "maximum": 1000 },
                            "to_y": { "type": "number", "minimum": 0, "maximum": 1000 },
                            "w": { "type": "number", "minimum": 0, "maximum": 1000 },
                            "h": { "type": "number", "minimum": 0, "maximum": 1000 },
                            "dx": { "type": "integer", "minimum": -3000, "maximum": 3000 },
                            "dy": { "type": "integer", "minimum": -3000, "maximum": 3000 },
                            "text": { "type": "string" },
                            "control_ref": { "type": "string" },
                            "duration_ms": { "type": "integer", "minimum": 0, "maximum": 15000 }
                        }
                    }
                },
                "display_id": { "type": "string" },
                "window_only": { "type": "boolean" }
            }
        }
    })
}
