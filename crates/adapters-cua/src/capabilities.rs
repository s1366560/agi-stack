//! Project only allowlisted protocol names into model-facing descriptions.
use crate::{DshCuaError, DshCuaRequest, DSH_CUA_METHODS};
use serde_json::{json, Value};

#[derive(Debug, Clone)]
pub(crate) struct Capabilities {
    pub methods: Option<Vec<&'static str>>,
    region: bool,
    subtree: bool,
    system_input: bool,
    pub(crate) launch_if_needed: bool,
    expected_field: bool,
    pub(crate) renderer_accessibility: bool,
    needs_ax: bool,
    needs_screen: bool,
}

impl Capabilities {
    pub fn from_response(value: &Value) -> Result<Self, DshCuaError> {
        if !value.is_object() {
            return Err(DshCuaError::new(
                "INVALID_PROVIDER_RESPONSE",
                "expected capability object",
            ));
        }
        let methods = match value.get("methods") {
            None => None,
            Some(Value::Array(list)) if list.iter().all(Value::is_string) => Some(
                DSH_CUA_METHODS
                    .iter()
                    .copied()
                    .filter(|&name| {
                        let source = if name == "waitForElement" {
                            "getState"
                        } else {
                            name
                        };
                        name == "getCapabilities" || list.iter().any(|s| s == source)
                    })
                    .collect(),
            ),
            _ => {
                return Err(DshCuaError::new(
                    "INVALID_PROVIDER_RESPONSE",
                    "malformed native method list",
                ))
            }
        };
        Ok(Self {
            methods,
            region: value["captureRegion"] == true,
            subtree: value["rootElementId"] == true,
            launch_if_needed: value["launchIfNeeded"] == true,
            renderer_accessibility: value["rendererAccessibility"] == true,
            expected_field: value["expectedField"] == true,
            needs_ax: value["platform"] == "darwin" && value["accessibility"] == false,
            needs_screen: value["platform"] == "darwin" && value["screenRecording"] == false,
            system_input: value["systemInput"] == true,
        })
    }

    pub(crate) fn window_input(&self) -> bool {
        self.methods
            .as_ref()
            .is_some_and(|m| m.contains(&"getInputCapabilities"))
    }

    fn supports(&self, name: &str) -> bool {
        self.methods
            .as_ref()
            .is_none_or(|names| names.contains(&name))
    }

    pub fn check(&self, req: &DshCuaRequest) -> Result<(), DshCuaError> {
        if crate::dsh_protocol::method_requires_app_consent(&req.method) && req.method != "getApp" {
            if self.needs_ax {
                return Err(DshCuaError::new(
                    "CUA_ACCESSIBILITY_REQUIRED",
                    "Allow Accessibility to read or control this application.",
                )
                .rejected());
            }
            if self.needs_screen
                && matches!(
                    req.method.as_str(),
                    "screenshot" | "getText" | "mouseMove" | "toggleMouse" | "drag"
                )
            {
                return Err(DshCuaError::new(
                    "CUA_SCREEN_RECORDING_REQUIRED",
                    "Allow Screen Recording to inspect this window.",
                )
                .rejected());
            }
        }
        // Re-query and cleanup must remain possible even after permission changes.
        if !matches!(
            req.method.as_str(),
            "getCapabilities" | "getHeldInputs" | "releaseHeldInputs"
        ) && (!self.supports(&req.method)
            || req.params.get("expectedField").is_some() && !self.expected_field
            || req.params.get("rootElementId").is_some() && !self.subtree
            || req.params.get("region").is_some() && !self.region
            || matches!(req.method.as_str(), "getText" | "getInputCapabilities")
                && self.methods.is_none())
        {
            return Err(DshCuaError::new(
                "UNSUPPORTED_OPERATION",
                format!(
                    "{} or its options are unsupported. Refresh getCapabilities.",
                    req.method
                ),
            )
            .rejected());
        }
        Ok(())
    }

    fn permission_hint(&self) -> &'static str {
        if self.needs_ax {
            " If window inspection is needed, use getApp and listWindows to pause for Accessibility."
        } else if self.needs_screen {
            " If a window image is needed, use screenshot on the selected window to pause for Screen Recording."
        } else {
            ""
        }
    }

    pub fn project(&self, tools: &mut [Value]) {
        for tool in tools {
            let props = &mut tool["input_schema"]["properties"];
            if let Some(method) = props.get_mut("method") {
                if let Some(methods) = &self.methods {
                    let mut callable = methods.clone();
                    // Reads with a missing OS grant must reach the same
                    // permission checkpoint from raw calls and QuickJS.
                    let blocked: &[&str] = if self.needs_ax {
                        &["listWindows"]
                    } else if self.needs_screen {
                        &["screenshot", "getText"]
                    } else {
                        &[]
                    };
                    for &name in blocked {
                        if !callable.contains(&name) {
                            callable.push(name);
                        }
                    }
                    method["enum"] = json!(callable);
                }
                if let Some(fields) = props["params"]["properties"].as_object_mut() {
                    if !self.expected_field {
                        fields.remove("expectedField");
                    }
                    if !self.launch_if_needed {
                        fields.remove("launchIfNeeded");
                    }
                    if !self.region {
                        fields.remove("region");
                    }
                    if !self.subtree {
                        fields.remove("rootElementId");
                    }
                    if !self.system_input {
                        fields.remove("useSystemInput");
                    }
                }
            }
            if matches!(tool["name"].as_str(), Some("cua" | "cua_run_code")) {
                if let Some(methods) = &self.methods {
                    let lead = if tool["name"] == "cua" {
                        "Choose getApp access 'view' (default) for reads or 'control' for actions. Use exact appHandle and windowId. Each element operation requires the latest snapshotId and elementId."
                    } else if self.supports("getState")
                        && self.supports("listWindows")
                        && self.supports("getApp")
                    {
                        "Fresh QuickJS. Use await cua.getApp(exactId) for reads or await cua.getApp(exactId, {access:'control'}) for actions, then app.getWindows(), win.getSnapshot() and inspect(...). Read back with win.waitForElement(match). Never repeat an uncertain write."
                    } else {
                        "Fresh QuickJS. Inspect await cua.getCapabilities() before selecting an operation. Only use available methods."
                    };
                    let operations = methods.join(", ");
                    tool["description"] = json!(format!(
                        "{lead} Supported operations include {operations}. Refresh with getCapabilities after permission changes.{}", self.permission_hint()
                    ));
                }
            }
        }
    }
}

pub fn api_reference_markdown(system_input_blocked: bool, max_click_hold_ms: u64) -> String {
    reference(system_input_blocked, max_click_hold_ms, None)
}

pub(crate) fn reference(blocked: bool, hold: u64, caps: Option<&Capabilities>) -> String {
    let mut lines = vec![
        "# Computer Use QuickJS API".to_string(),
        "Use top-level await and inspect(...values) or return. Each program starts fresh. No timers. Start with const caps = await cua.getCapabilities(). Refresh after permission changes. Only use supported operations.".into(),
        "Use an exact ID for one authorized running app. Use background controls. Never activate or switch to system input automatically. On macOS select by bundle ID. Linux and Windows process IDs require new consent after restart. Never retry an uncertain write. dispatched only means issued. effect (matched, unchanged, unverified) describes native readback. Verify the requested outcome independently.".into()
    ];
    if let Some(methods) = caps.and_then(|c| c.methods.as_ref()) {
        lines.push(format!(
            "Available operations include {}.",
            methods.join(", ")
        ));
    }
    if let Some(hint) = caps
        .map(Capabilities::permission_hint)
        .filter(|hint| !hint.is_empty())
    {
        lines.push(hint.trim().to_owned());
    }
    if blocked || caps.is_some_and(|c| !c.system_input) {
        lines.push("System input DISABLED. Never escalate automatically.".into());
    } else {
        lines.push("System input requires explicit useSystemInput:true and caps.systemInput. Prefer background actions.".into());
    }
    if caps.is_none_or(Capabilities::window_input) {
        lines.push(format!("Read await win.getInputCapabilities() on the exact window before using virtual input. Check pointer (move, click, doubleClick, buttons, toggle, drag, scroll), keyboard (text, press, hold, modifiers), screenshot, coordinateSpace, overlay and limitations. A method may work on only some windows. Use a fresh full screenshot for one coordinate gesture within 30 seconds; crops are read-only. Use screenshot pixels or relative:true integers 0..999. click holdMs <= {hold}. Unsupported or ignored background events must not trigger automatic retries."));
        lines.push("Key names: A-Z, 0-9, Enter, Tab, Escape, Space, Backspace, Delete, Insert, Home, End, PageUp, PageDown, ArrowLeft/Right/Up/Down, F1-F12, Shift, Control, Alt, Meta. Modifiers: shift, control, alt, meta. Pair down/up in try/finally on the same window. Move before pressing a mouse button. Use typeText for Unicode. No clipboard fallback.".into());
    } else if caps.is_some_and(|c| c.supports("click") && !c.supports("screenshot")) {
        lines.push("Use a single unmodified click on an advertised element only.".into());
    } else if caps.is_none_or(|c| c.supports("click")) {
        lines.push(format!("The click holdMs limit is {hold}. A bundled macOS click is a single unmodified AXPress. For a pixel click, first get a fresh full screenshot on that same window. Its mapping is single-use and expires after 30 seconds. Absolute pixels or relative:true integers 0..999."));
    }
    if caps.is_some_and(|c| c.launch_if_needed) {
        lines.push("When the task requires opening a verified installed app, use await cua.getApp(exactId, {access:'control', launchIfNeeded:true}). Do not retry an unconfirmed launch.".into());
    }
    let help_by_method = [
        ("listApps", "await cua.listApps() or cua.getState() for running apps, only when discovery is needed."),
        ("findApps", "await cua.findApps(query)"),
        ("getApp", "const app = await cua.getApp(exactId) for viewing, or await cua.getApp(exactId, {access:'control'}) for actions. A new app.appHandle does not inherit previous observations."),
        ("listWindows", "const matches = (await app.getWindows()).filter(w => w.title === title). Require matches.length === 1 before using const win = matches[0]. app.listWindows() is an alias. Or await app.getWindow(windowId)."),
        ("getState", "await win.getSnapshot({maxElements?, maxDepth?, showDiff?}) returns snapshotId, tree, elements and truncated. showDiff requests delta.added, updated and removed against the previous comparable read. Incomplete or incomparable reads return full observations."),
        ("getState", "await win.getElements() returns rows with elementId, role, title?, description?, value?, canSetValue, canPress, selected?. await win.getAccessibilityTree() returns text. Each read replaces IDs for that handle. Never compare truncated field prefixes as full values. On macOS long fields are limited to 256 characters."),
        ("getState", "await win.waitForElement({role?,title?,description?,value?,selected?,canPress?,canSetValue?,canSelect?}, {timeoutMs?,maxElements?,maxDepth?}) waits for one exact match. At least one field. Default 2000 ms, max 10000. Returns matched (fresh element), ambiguous, incomplete or timeout. Read only. No repeat of preceding action."),
        ("getText", "await win.getText({region?}) returns local OCR lines with text, confidence, bounds and truncation status. Never actionable. Region is {x,y,width,height} in full screenshot pixels."),
        ("screenshot", "inspect(await win.getScreenshot()) to emit an image. With caps.captureRegion, pass {region:{x,y,width,height}} for a read-only crop. Crops do not authorize clicks."),
        ("setValue", "await win.setValue(elementId, value) directly on writable fields without clicking."),
        ("invoke", "await win.invoke(elementId) for pressable controls."),
        ("click", "await win.click(elementId | [x,y], {mouseButton?, clickCount?, modifiers?, holdMs?, relative?}) with supported options only."),
        ("performAction", "await win.performAction(elementId, name, argument?). Use only advertised actions. On macOS use AXShowMenu for canShowMenu or await win.selectItem(elementId) on a Finder canSelect row and read back selected. Never edit Finder text. On Linux and Windows use AccessKey with an exact accessKeys entry to invoke its action without keystrokes."),
        ("listActions", "await win.listActions(elementId) to discover supported actions."),
        ("getActionSchema", "await win.getActionSchema(action)"),
        ("selectText", "await win.selectText(elementId,text,{prefix?,suffix?,selectionType?})"),
        ("typeText", "await win.typeText(text)"),
        ("paste", "await win.paste(text,{format?})"),
        ("scroll", "await win.scroll({elementId,deltaLinesY:1}) on a scrollbar or {x,y,deltaLinesX,deltaLinesY} if the provider supports pixel scroll."),
        ("drag", "await win.drag([fromX,fromY],[toX,toY],{relative?,mouseButton?,modifiers?})"),
        ("mouseMove", "await win.mouseMove(elementId | [x,y],{relative?})"),
        ("toggleMouse", "await win.toggleMouse(mouseButton,direction) after mouseMove; direction is down or up"),
        ("pressKey", "await win.pressKey(key,modifiers?)"),
        ("sendKeyEvent", "await win.sendKeyEvent(key,direction)"),
        ("show", "await win.show() restores a minimized window. Use only when requested, then recheck window state and focus."),
        ("activate", "await app.activate() only when explicitly requested"),
        ("launchApp", "await app.launch() only when explicitly requested"),
    ];
    for (method, help) in help_by_method {
        if caps.is_none_or(|c| c.supports(method)) {
            lines.push(format!("- {help}"));
        }
    }
    if caps.is_none_or(|c| c.subtree && c.supports("getState")) {
        lines.push("- Use await win.getSnapshot({rootElementId}) for a subtree of a current element, without showDiff.".into());
    }
    lines.push("Use cua_reset to clear session handles and release held inputs. Saved grants are preserved.".into());
    lines.join("\n")
}
