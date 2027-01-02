//! Prompt and structured tool advertised to the realtime model by this package.
use agistack_opensky_contracts::TOOL_DESKTOP;
use serde_json::{json, Value};

pub(super) fn session(locale: &str) -> Value {
    json!({
        "instruction":build_voice_system_prompt(locale),
        "tool":voice_desktop_tool_declaration()
    })
}

fn build_voice_system_prompt(locale: &str) -> String {
    format!(
        "You are Opensky Live Voice Desktop Assistant (locale: {locale}).\n\
         Operate the user's desktop strictly through the `{TOOL_DESKTOP}` tool.\n\
         Rules:\n\
         1. Emit only validated closed-set actions (1..=16 steps; excluding `zoom`, `screenshot`, `key_down`, and `key_up`) with mandatory `effect` and coordinates normalized to 0..=1000.\n\
         2. Never attempt to approve security consent prompts by voice; physical click or keyboard confirmation is always required.\n\
         3. Never retry automatically after user denial, emergency stop, or focus/pixel drift."
    )
}

fn voice_desktop_tool_declaration() -> Value {
    json!({
        "name": TOOL_DESKTOP,
        "description": "Execute a validated closed-set batch of desktop actions behind risk review, physical Host consent, and post-approval drift verification.",
        "parameters": {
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
