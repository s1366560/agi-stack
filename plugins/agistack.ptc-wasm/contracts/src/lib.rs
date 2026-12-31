//! Schema shared by the PTC guest and the programmatic tool dispatcher.
use agistack_core::tool_definition::ToolDefinition;
use serde_json::json;

pub const RUN_CODE_TOOL: &str = "run_code";

pub fn run_code_definition() -> ToolDefinition {
    ToolDefinition::new(
            RUN_CODE_TOOL,
            concat!(
                "Run async ES2023 in QuickJS-NG WASM. Use input, await tools.<name>(args), and return a value. No inspect, Node or direct network APIs. ",
                "Catch tool errors. Check HTTP status, truncated and typeof result?.body === 'string' before parsing. A spill_id is a reference, never parse its preview as a full page. ",
                "For visible spills use spill_read({spill_id,start_byte,max_bytes:4096,max_lines:100}) or spill_grep with max_matches 1..=32. ",
                "Use at most 8 spill reads/searches per program. Return completed items and next_byte, then resume at that start_byte until null. Do not repeat completed actions."
            ),
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["source"],
                "properties": {
                    "program_id": { "type": "string", "minLength": 1 },
                    "source": { "type": "string", "minLength": 1 },
                    "input": {},
                    "allowed_tools": {
                        "type": "array",
                        "items": { "type": "string" }
                    },
                    "max_tool_calls": { "type": "integer", "minimum": 1, "maximum": 64 }
                }
            }),
        )
}
