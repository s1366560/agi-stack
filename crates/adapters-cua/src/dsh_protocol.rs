//! DeepSeek Harness-aligned Computer Use operation protocol, validation, and dynamic schemas.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::LazyLock;

use agistack_cua_contracts::{
    TOOL_CUA, TOOL_CUA_GET_API_REFERENCE, TOOL_CUA_RESET, TOOL_CUA_RUN_CODE,
};

pub const DEFAULT_MAX_CLICK_HOLD_MS: u64 = 5_000;

/// Canonical DSH Computer Use operation methods.
pub const DSH_CUA_METHODS: &[&str] = &[
    "getCapabilities",
    "getInputCapabilities",
    "listApps",
    "findApps",
    "getApp",
    "launchApp",
    "activate",
    "listWindows",
    "show",
    "getState",
    "screenshot",
    "getText",
    "waitForElement",
    "listActions",
    "getActionSchema",
    "performAction",
    "invoke",
    "setValue",
    "selectText",
    "mouseMove",
    "toggleMouse",
    "click",
    "scroll",
    "drag",
    "typeText",
    "paste",
    "pressKey",
    "sendKeyEvent",
    "getHeldInputs",
    "releaseHeldInputs",
];

/// Methods that accept `useSystemInput: boolean` when system input is allowed.
pub const SYSTEM_INPUT_METHODS: &[&str] = &[
    "mouseMove",
    "toggleMouse",
    "click",
    "drag",
    "pressKey",
    "sendKeyEvent",
];

/// Methods that mutate desktop state (require elevated risk / consent).
pub fn method_is_mutating(method: &str) -> bool {
    !matches!(
        method,
        "getCapabilities"
            | "listApps"
            | "findApps"
            | "getInputCapabilities"
            | "listWindows"
            | "getState"
            | "screenshot"
            | "getText"
            | "waitForElement"
            | "listActions"
            | "getActionSchema"
            | "getHeldInputs"
    )
}

/// Methods that require an admitted `appHandle` (or `selector` for `getApp`).
pub fn method_requires_app_consent(method: &str) -> bool {
    !matches!(
        method,
        "getCapabilities"
            | "listApps"
            | "findApps"
            | "getActionSchema"
            | "getHeldInputs"
            | "releaseHeldInputs"
    )
}

/// Canonical DSH CUA raw operation request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DshCuaRequest {
    pub method: String,
    #[serde(default = "default_empty_object")]
    pub params: Value,
}

fn default_empty_object() -> Value {
    json!({})
}

/// Validation policy applied before consent or native dispatch.
#[derive(Debug, Clone, Copy)]
pub struct DshValidationPolicy {
    pub system_input_blocked: bool,
    pub max_click_hold_ms: u64,
}

impl Default for DshValidationPolicy {
    fn default() -> Self {
        Self {
            system_input_blocked: true,
            max_click_hold_ms: DEFAULT_MAX_CLICK_HOLD_MS,
        }
    }
}

/// Structured DSH-compatible CUA error with stable `CODE: message` formatting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DshCuaError {
    pub code: &'static str,
    pub message: String,
    /// Only the provider can attest that a requested write was never issued.
    pub(crate) rejected: bool,
}

impl DshCuaError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            rejected: false,
        }
    }

    pub(crate) fn rejected(mut self) -> Self {
        self.rejected = true;
        self
    }
}

impl std::fmt::Display for DshCuaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for DshCuaError {}

/// Sensitive system applications that are always forbidden from automation.
pub fn is_forbidden_app_target(target: &str) -> bool {
    matches!(
        target.trim().to_ascii_lowercase().as_str(),
        "com.apple.keychainaccess"
            | "com.apple.passwords"
            | "com.apple.systempreferences"
            | "keychain access"
            | "passwords"
            | "system settings"
            | "system preferences"
            | "credential manager"
            | "windows security"
    )
}

/// Validate a DSH CUA operation request before consent or provider dispatch.
pub fn validate_dsh_request(
    req: &DshCuaRequest,
    policy: DshValidationPolicy,
) -> Result<(), DshCuaError> {
    if !DSH_CUA_METHODS.contains(&req.method.as_str()) {
        return Err(DshCuaError::new(
            "INVALID_METHOD",
            format!("unknown computer-use method '{}'", req.method),
        ));
    }
    let Some(params) = req.params.as_object() else {
        return Err(DshCuaError::new(
            "INVALID_PARAMS",
            format!("{} params must be a JSON object", req.method),
        ));
    };

    // Both QuickJS and raw callers must meet the public parameter contract.
    // Input policy and the configurable click hold limit are enforced separately.
    static PARAMS: LazyLock<jsonschema::Validator> = LazyLock::new(|| {
        jsonschema::draft202012::new(&parameter_schema(false, u64::MAX))
            .expect("valid built-in Computer Use parameter schema")
    });
    if !PARAMS.is_valid(&req.params) {
        return Err(DshCuaError::new(
            "INVALID_PARAMS",
            format!("{} params violate the Computer Use schema", req.method),
        ));
    }
    validate_method_parameters(req)?;
    crate::window_input::validate(req)?;

    if let Some(use_sys) = params.get("useSystemInput") {
        let Some(flag) = use_sys.as_bool() else {
            return Err(DshCuaError::new(
                "INVALID_PARAMS",
                format!("{} useSystemInput must be a boolean", req.method),
            ));
        };
        if !SYSTEM_INPUT_METHODS.contains(&req.method.as_str()) {
            return Err(DshCuaError::new(
                "INVALID_PARAMS",
                format!("{} does not accept useSystemInput", req.method),
            ));
        }
        if flag && policy.system_input_blocked {
            return Err(DshCuaError::new(
                "SYSTEM_INPUT_BLOCKED",
                "system mouse and keyboard input is disabled by policy",
            ));
        }
    }

    if params.contains_key("installed") || params.contains_key("identity") {
        return Err(DshCuaError::new(
            "INVALID_PARAMS",
            "Application identity is resolved by the local provider",
        ));
    }
    if req.method != "getApp"
        && (params.contains_key("access") || params.contains_key("launchIfNeeded"))
    {
        return Err(DshCuaError::new(
            "INVALID_PARAMS",
            "access and launchIfNeeded are only for getApp",
        ));
    }
    if req.method == "getApp" {
        if params
            .keys()
            .any(|k| !matches!(k.as_str(), "access" | "selector" | "launchIfNeeded"))
        {
            return Err(DshCuaError::new(
                "INVALID_PARAMS",
                "unexpected getApp option",
            ));
        }
        let selector = params
            .get("selector")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if selector.is_empty() {
            return Err(DshCuaError::new(
                "INVALID_PARAMS",
                "getApp requires a non-empty selector string",
            ));
        }
        if req.params["launchIfNeeded"] == true
            && (req.params["access"] != "control" || !crate::valid_application_id(selector))
        {
            return Err(DshCuaError::new(
                "INVALID_PARAMS",
                "launchIfNeeded requires explicit control and an exact application ID",
            ));
        }
        if is_forbidden_app_target(selector) {
            return Err(DshCuaError::new(
                "APP_TARGET_FORBIDDEN",
                format!("target '{selector}' is forbidden for computer use"),
            ));
        }
    }

    if let Some(hold) = params.get("holdMs") {
        if req.method != "click" {
            return Err(DshCuaError::new(
                "INVALID_PARAMS",
                "holdMs is only accepted on click",
            ));
        }
        let Some(ms) = hold.as_u64() else {
            return Err(DshCuaError::new(
                "INVALID_PARAMS",
                "click holdMs must be a nonnegative integer",
            ));
        };
        if ms > policy.max_click_hold_ms {
            return Err(DshCuaError::new(
                "INVALID_PARAMS",
                format!(
                    "click holdMs ({ms}) exceeds maximum allowed ({} ms)",
                    policy.max_click_hold_ms
                ),
            ));
        }
    }

    let relative = params
        .get("relative")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    for key in ["x", "y", "fromX", "fromY", "toX", "toY"] {
        if let Some(v) = params.get(key) {
            let Some(n) = v.as_f64().filter(|n| n.is_finite()) else {
                return Err(DshCuaError::new(
                    "INVALID_PARAMS",
                    format!("{} {key} must be a finite number", req.method),
                ));
            };
            if relative {
                if n.fract() != 0.0 || !(0.0..=999.0).contains(&n) {
                    return Err(DshCuaError::new(
                        "INVALID_PARAMS",
                        format!(
                            "{} {key} must be an integer in 0..=999 when relative is true",
                            req.method
                        ),
                    ));
                }
            } else if n.abs() > 1_000_000.0 {
                return Err(DshCuaError::new(
                    "INVALID_PARAMS",
                    format!("{} {key} is out of bounds", req.method),
                ));
            }
        }
    }

    if req.method == "scroll" {
        let dx = params
            .get("deltaLinesX")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let dy = params
            .get("deltaLinesY")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if dx == 0.0 && dy == 0.0 {
            return Err(DshCuaError::new(
                "INVALID_PARAMS",
                "scroll requires at least one nonzero deltaLinesX or deltaLinesY",
            ));
        }
    }

    if req.method == "click" {
        let button = params
            .get("mouseButton")
            .and_then(Value::as_str)
            .unwrap_or("left");
        let count = params
            .get("clickCount")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        if button != "left" && count != 1 {
            return Err(DshCuaError::new(
                "INVALID_PARAMS",
                "only left double-click is supported",
            ));
        }
    }

    Ok(())
}

fn validate_method_parameters(req: &DshCuaRequest) -> Result<(), DshCuaError> {
    let has = |key: &str| req.params.get(key).is_some();
    let invalid =
        |reason: &str| DshCuaError::new("INVALID_PARAMS", format!("{} {reason}", req.method));
    for key in [
        "appHandle",
        "windowId",
        "snapshotId",
        "rootElementId",
        "elementId",
        "action",
        "key",
    ] {
        if req
            .params
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| s.trim().is_empty())
        {
            return Err(invalid(&format!("{key} must not be blank")));
        }
    }
    if has("expectedField") && !matches!(req.method.as_str(), "invoke" | "setValue") {
        return Err(invalid("unexpected field condition"));
    }
    if (has("match") || has("timeoutMs")) && req.method != "waitForElement" {
        return Err(invalid("cannot use wait options"));
    }
    if ["timeoutMs", "maxElements", "maxDepth"]
        .iter()
        .any(|key| has(key) && !req.params[key].is_u64())
    {
        return Err(invalid("requires whole numeric limits"));
    }
    if req.method == "getText"
        && req.params.as_object().is_some_and(|obj| {
            obj.keys()
                .any(|key| !matches!(key.as_str(), "windowId" | "appHandle" | "region"))
        })
    {
        return Err(invalid("unexpected OCR option"));
    }
    if has("region") && !matches!(req.method.as_str(), "getText" | "screenshot") {
        return Err(invalid("cannot use a capture region"));
    }
    if has("rootElementId")
        && (req.method != "getState"
            || !has("windowId")
            || !has("snapshotId")
            || has("elementId")
            || req.params["showDiff"] == true)
    {
        return Err(invalid(
            "subtree reads require a window, snapshot and rootElementId without showDiff",
        ));
    }
    if req.method == "waitForElement"
        && req.params.as_object().is_some_and(|obj| {
            obj.keys().any(|k| {
                !matches!(
                    k.as_str(),
                    "appHandle" | "windowId" | "match" | "timeoutMs" | "maxDepth" | "maxElements"
                )
            })
        })
    {
        return Err(invalid("unexpected wait option"));
    }
    let required: &[&str] = match req.method.as_str() {
        "getText" | "getInputCapabilities" => &["appHandle", "windowId"],
        "waitForElement" => &["appHandle", "windowId", "match"],
        "screenshot" if has("region") => &["appHandle", "windowId"],
        "scroll" if has("elementId") && (has("x") || has("y") || has("relative")) => {
            return Err(invalid("cannot mix element and coordinate scroll"))
        }
        "invoke" | "listActions" => &["elementId"],
        "getActionSchema" => &["action"],
        "performAction" => &["elementId", "action"],
        "setValue" => &["elementId", "value"],
        "selectText" => &["elementId", "text"],
        "typeText" | "paste" => &["text"],
        "pressKey" => &["key"],
        "sendKeyEvent" => &["key", "direction"],
        "toggleMouse" => &["direction"],
        "drag" => &["fromX", "fromY", "toX", "toY"],
        "click" | "mouseMove" if !has("elementId") => &["x", "y"],
        "click" | "mouseMove" if has("x") || has("y") => {
            return Err(invalid("requires either coordinates or an element ID"))
        }
        "scroll" if has("x") != has("y") => {
            return Err(invalid("requires paired x and y coordinates"))
        }
        _ => &[],
    };
    for field in required {
        if !has(field) {
            return Err(invalid(&format!("requires {field}")));
        }
    }
    Ok(())
}

fn parameter_schema(system_input_blocked: bool, max_click_hold_ms: u64) -> Value {
    let mut param_props = json!({
        "expectedField": {"type":"object", "additionalProperties":false,
            "properties":{"elementId":{"type":"string","minLength":1},"value":{"type":"string"}},
            "required":["elementId","value"],
            "description":"Only for invoke or setValue. Check the original field in the same window and snapshot immediately before the action."},
        "access": {"type":"string", "enum":["view", "control"], "description":"Only for getApp. Defaults to view. Use control for a task that requires actions."},
        "launchIfNeeded": {"type":"boolean", "description":"Only for getApp with access control when launching the app is requested and supported."},
        "selector": { "type": "string", "description": "Only for getApp. Use the exact authorized application ID (macOS bundle ID)." },
        "query": { "type": ["string", "null"] },
        "appHandle": { "type": "string", "description": "Opaque appHandle returned by getApp in this session. Never pass a bundle ID here." },
        "windowId": { "type": "string", "description": "Exact windowId from listWindows for this appHandle. Required for screenshot, coordinate clicks and ALL element operations from a window getState." },
        "snapshotId": { "type": "string", "description": "Copy snapshotId from the latest getState for this appHandle and windowId when using elementId." },
        "elementId": { "type": "string", "description": "Copy the ID inside brackets from the latest getState tree, with its appHandle, windowId and snapshotId." },
        "x": { "type": "number" },
        "y": { "type": "number" },
        "fromX": { "type": "number" },
        "fromY": { "type": "number" },
        "toX": { "type": "number" },
        "toY": { "type": "number" },
        "relative": { "type": "boolean" },
        "mouseButton": { "type": "string", "enum": ["left", "right", "middle"] },
        "clickCount": { "type": "integer", "minimum": 1, "maximum": 3 },
        "holdMs": { "type": "integer", "minimum": 0, "maximum": max_click_hold_ms },
        "deltaLinesX": { "type": "number" },
        "deltaLinesY": { "type": "number" },
        "text": { "type": "string" },
        "value": { "type": "string" },
        "format": { "type": "string", "enum": ["text", "md", "html"] },
        "key": { "type": "string" },
        "modifiers": { "type": "array", "items": { "type": "string" } },
        "direction": { "type": "string", "enum": ["down", "up"] },
        "action": { "type": "string", "description": "Use an action advertised for this element. On macOS use AXSelect for a selectable Finder item or AXShowMenu for canShowMenu. AccessKey requires an exact advertised shortcut." },
        "argument": {},
        "maxElements": { "type": "integer", "minimum": 1 },
        "maxDepth": { "type": "integer", "minimum": 1 },
        "includeMenus": { "type": "boolean" },
        "details": { "type": "boolean" },
        "showDiff": { "type": "boolean" },
        "prefix": { "type": "string" },
        "suffix": { "type": "string" },
        "selectionType": { "type": "string", "enum": ["select", "before", "after"] }
    });
    let observations = json!({
        "match": {"type":"object","minProperties":1,"additionalProperties":false,
            "description":"Exact equality on all supplied attributes of one window element.",
            "properties":{
                "role":{"type":"string","minLength":1},"title":{"type":"string"},"description":{"type":"string"},
                "value":{"type":["string","number","boolean"]},"selected":{"type":"boolean"},
                "canPress":{"type":"boolean"},"canSelect":{"type":"boolean"},"canSetValue":{"type":"boolean"}
            }
        },
        "timeoutMs":{"type":"integer","minimum":1,"maximum":10000,"default":2000},
        "rootElementId":{"type":"string","minLength":1,"description":"Subtree of the latest window getState, requires its snapshotId."},
        "region":{"type":"object","required":["x","y","width","height"],"additionalProperties":false,
            "properties":{
                "x":{"type":"integer","minimum":0,"maximum":8191},"y":{"type":"integer","minimum":0,"maximum":8191},
                "width":{"type":"integer","minimum":1,"maximum":8192},"height":{"type":"integer","minimum":1,"maximum":8192}
            }
        },
    });
    if let (Some(params), Value::Object(fields)) = (param_props.as_object_mut(), observations) {
        params.extend(fields);
    }
    if !system_input_blocked {
        param_props["useSystemInput"] = json!({
            "type": "boolean",
            "description": "Request system mouse/keyboard input (Level 1) when background/app input is insufficient."
        });
    }
    json!({"type":"object", "properties":param_props, "additionalProperties": true})
}

/// Build the JSON Schema for the unified `cua` raw operation tool.
pub fn cua_raw_tool_schema(system_input_blocked: bool) -> Value {
    raw_tool_schema(DshValidationPolicy {
        system_input_blocked,
        ..Default::default()
    })
}

fn raw_tool_schema(policy: DshValidationPolicy) -> Value {
    json!({
        "type": "object",
        "properties": {
            "method": {
                "type": "string",
                "enum": DSH_CUA_METHODS,
                "description": "Computer Use operation method name."
            },
            "params": parameter_schema(policy.system_input_blocked, policy.max_click_hold_ms)
        },
        "required": ["method"],
        "additionalProperties": false
    })
}

/// Build the 4 canonical DSH tool catalog entries for `agistack.cua`.
pub fn dsh_catalog_entries(plugin_id: &str, system_input_blocked: bool) -> Vec<Value> {
    catalog_entries(
        plugin_id,
        DshValidationPolicy {
            system_input_blocked,
            ..Default::default()
        },
    )
}

pub(crate) fn catalog_entries(plugin_id: &str, policy: DshValidationPolicy) -> Vec<Value> {
    vec![
        json!({
            "plugin_id": plugin_id,
            "name": TOOL_CUA_RUN_CODE,
            "description": "Fresh QuickJS with no timers. Check await cua.getCapabilities() first. For a test with no specified app, report capabilities and stop without probing other apps. Use background controls. Query win.getInputCapabilities() when advertised before virtual input. Never activate or escalate automatically. Use await cua.getApp(exactId) for viewing or await cua.getApp(exactId,{access:'control'}) for actions. Add launchIfNeeded:true only for a requested launch when supported. Let the desktop owner respond to the inline consent card. Preserve existing content and require one matching window in await app.getWindows(), then await win.getSnapshot(). Use fresh element IDs with win.setValue or win.invoke. Verify via win.waitForElement(match) without replaying input. On macOS use win.selectItem for selectable Finder rows. If supported, read local OCR with win.getText() or inspect(await win.getScreenshot()). Await every operation.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "code": {
                        "type": "string",
                        "description": "Async QuickJS using cua and inspect(...). No timers or setTimeout. Use fresh element IDs from this program. Check available methods with cua.getCapabilities()."
                    },
                    "screenshotHistory":{
                        "type":"object","additionalProperties":false,"minProperties":1,
                        "description":"After success, omit or restore earlier CUA screenshot attachmentIds in later model requests. Up to 64 distinct IDs total. Use code 'return null' for a history-only change.",
                        "properties":{
                            "release":{"type":"array","minItems":1,"maxItems":64,"uniqueItems":true,"items":{"type":"string","minLength":1,"maxLength":512}},
                            "restore":{"type":"array","minItems":1,"maxItems":64,"uniqueItems":true,"items":{"type":"string","minLength":1,"maxLength":512}}
                        }
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 100,
                        "maximum": 120000,
                        "description": "Optional execution timeout in milliseconds."
                    }
                },
                "required": ["code"],
                "additionalProperties": false
            },
            "read_only": false,
            "mutating": true,
            "elevated": true,
        }),
        json!({
            "plugin_id": plugin_id,
            "name": TOOL_CUA,
            "description": "One low-level desktop operation. Use background controls. Query win.getInputCapabilities() when advertised before virtual input. Never activate or escalate automatically. First getApp with params.selector and access (view by default, control for actions), then listWindows with the returned appHandle. Use those exact appHandle and windowId values for screenshot or getState. Never guess IDs. Every window element operation needs appHandle, windowId, snapshotId and elementId together. For editable fields use setValue with those four IDs and value directly. For multiple operations prefer cua_run_code. Check getCapabilities for supported methods.",
            "input_schema": raw_tool_schema(policy),
            "read_only": false,
            "mutating": true,
            "elevated": true,
        }),
        json!({
            "plugin_id": plugin_id,
            "name": TOOL_CUA_RESET,
            "description": "Reset the current session's retained Computer Use handles and release any held keys or mouse buttons without revoking saved application grants.",
            "input_schema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            },
            "read_only": false,
            "mutating": false,
            "elevated": false,
        }),
        json!({
            "plugin_id": plugin_id,
            "name": TOOL_CUA_GET_API_REFERENCE,
            "description": "Read the concise Computer Use `cua` object API reference and interaction-level guidance for `cua_run_code`.",
            "input_schema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            },
            "read_only": true,
            "mutating": false,
            "elevated": false,
        }),
    ]
}

pub use crate::capabilities::api_reference_markdown;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_background_limits_are_visible_before_an_agent_attempts_input() {
        let tools = dsh_catalog_entries("agistack.cua", true);
        let js = tools
            .iter()
            .find(|t| t["name"] == TOOL_CUA_RUN_CODE)
            .unwrap();
        let raw = tools.iter().find(|t| t["name"] == TOOL_CUA).unwrap();
        assert!(raw["description"]
            .as_str()
            .unwrap()
            .contains("getInputCapabilities"));
        let help = api_reference_markdown(true, 1000);
        for doc in [js["description"].as_str().unwrap(), help.as_str()] {
            assert!(doc.contains("macOS"));
            assert!(doc.contains("getInputCapabilities"));
            assert!(doc.contains("setValue") && doc.contains("selectItem"));
        }
    }

    #[test]
    fn blocks_system_input_when_policy_disables_it() {
        let req = DshCuaRequest {
            method: "click".into(),
            params: json!({ "appHandle": "h1", "windowId": "w1", "x": 10, "y": 20, "useSystemInput": true }),
        };
        let err = validate_dsh_request(&req, DshValidationPolicy::default()).unwrap_err();
        assert_eq!(err.code, "SYSTEM_INPUT_BLOCKED");

        let allowed = DshValidationPolicy {
            system_input_blocked: false,
            ..Default::default()
        };
        assert!(validate_dsh_request(&req, allowed).is_ok());
    }

    #[test]
    fn rejects_forbidden_targets_and_relative_out_of_range() {
        let forbidden = DshCuaRequest {
            method: "getApp".into(),
            params: json!({ "selector": "Keychain Access" }),
        };
        assert_eq!(
            validate_dsh_request(&forbidden, DshValidationPolicy::default())
                .unwrap_err()
                .code,
            "APP_TARGET_FORBIDDEN"
        );

        let bad_rel = DshCuaRequest {
            method: "click".into(),
            params: json!({ "x": 1000, "y": 50, "relative": true }),
        };
        assert_eq!(
            validate_dsh_request(&bad_rel, DshValidationPolicy::default())
                .unwrap_err()
                .code,
            "INVALID_PARAMS"
        );

        let bad_hold = DshCuaRequest {
            method: "click".into(),
            params: json!({ "x": 10, "y": 20, "holdMs": 9_999 }),
        };
        assert_eq!(
            validate_dsh_request(&bad_hold, DshValidationPolicy::default())
                .unwrap_err()
                .code,
            "INVALID_PARAMS"
        );
    }

    #[test]
    fn cua_catalog_declares_access_as_an_optional_string_enum() {
        // Kimi validates every tool before inference, including unused ones.
        for blocked in [true, false] {
            let catalog = dsh_catalog_entries("agistack.cua", blocked);
            let raw = catalog
                .iter()
                .find(|tool| tool["name"] == TOOL_CUA)
                .unwrap();
            let schema = &raw["input_schema"];
            let access = &schema["properties"]["params"]["properties"]["access"];
            assert_eq!(access["type"], "string");
            assert_eq!(access["enum"], json!(["view", "control"]));

            let validator = jsonschema::draft202012::new(schema).unwrap();
            let mut request = json!({"method":"getApp", "params":{"selector":"org.example.App"}});
            assert!(validator.is_valid(&request));
            for value in [json!("view"), json!("control")] {
                request["params"]["access"] = value;
                assert!(validator.is_valid(&request));
            }
            for value in [json!("admin"), json!(true), Value::Null] {
                request["params"]["access"] = value;
                assert!(!validator.is_valid(&request));
            }
        }
    }

    #[test]
    fn raw_schema_explains_the_origin_of_opaque_references() {
        let schema = cua_raw_tool_schema(true);
        let params = &schema["properties"]["params"]["properties"];
        for (field, source) in [
            ("appHandle", "getApp"),
            ("windowId", "listWindows"),
            ("snapshotId", "getState"),
            ("elementId", "getState"),
        ] {
            assert!(
                params[field]["description"]
                    .as_str()
                    .is_some_and(|s| s.contains(source)),
                "{field} should identify its source method {source}"
            );
        }
    }

    #[test]
    fn schema_hides_system_input_when_blocked() {
        let blocked = cua_raw_tool_schema(true);
        assert!(blocked["properties"]["params"]["properties"]
            .get("useSystemInput")
            .is_none());
        let allowed = cua_raw_tool_schema(false);
        assert!(allowed["properties"]["params"]["properties"]
            .get("useSystemInput")
            .is_some());
    }
}
