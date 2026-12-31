//! ES2023 `cua` object-API facade and `inspect(...)` prelude for QuickJS-NG `cua_run_code`.

use agistack_core::agent::{PtcOutcome, PtcQuota, PtcRequest};
use agistack_core::CoreError;
use agistack_cua_contracts::TOOL_CUA;
use serde_json::{json, Value};

use crate::{CuaHeldInput, DshCuaEngine, DshCuaError, DshCuaRequest, DSH_CUA_METHODS};

/// Model history is owned by the Desktop host. Keep this option out of the
/// standalone MCP contract, where there is no model context to project.
pub fn build_desktop_request(
    program_id: String,
    mut args: Value,
) -> Result<PtcRequest, DshCuaError> {
    if let Some(history) = args
        .as_object_mut()
        .and_then(|o| o.remove("screenshotHistory"))
    {
        let invalid = || {
            DshCuaError::new("INVALID_PARAMS","screenshotHistory requires release and/or restore arrays with at most 64 distinct attachment IDs")
        };
        let fields = history
            .as_object()
            .filter(|o| !o.is_empty())
            .ok_or_else(invalid)?;
        let mut seen = std::collections::BTreeSet::new();
        for (key, ids) in fields {
            if !matches!(key.as_str(), "release" | "restore") {
                return Err(invalid());
            }
            for id in ids
                .as_array()
                .filter(|v| !v.is_empty())
                .ok_or_else(invalid)?
            {
                let id = id
                    .as_str()
                    .filter(|id| !id.trim().is_empty() && id.chars().count() <= 512)
                    .ok_or_else(invalid)?;
                if !seen.insert(id) || seen.len() > 64 {
                    return Err(invalid());
                }
            }
        }
    }
    build_cua_request(program_id, &args)
}

/// Apply the same input schema at the MCP and plugin execution boundaries.
pub fn build_cua_request(program_id: String, args: &Value) -> Result<PtcRequest, DshCuaError> {
    let invalid = |message: &str| DshCuaError::new("INVALID_PARAMS", message);
    let code = args
        .get("code")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| invalid("cua_run_code requires non-empty 'code'"))?;
    if args.as_object().is_some_and(|obj| {
        obj.keys()
            .any(|k| !matches!(k.as_str(), "code" | "timeout_ms"))
    }) {
        return Err(invalid("cua_run_code accepts only 'code' and 'timeout_ms'"));
    }
    let mut quota = PtcQuota::default();
    if let Some(timeout) = args.get("timeout_ms") {
        quota.max_wall_ms = timeout
            .as_u64()
            .filter(|ms| (100..=120_000).contains(ms))
            .ok_or_else(|| invalid("timeout_ms must be an integer from 100 through 120000"))?;
    }
    Ok(PtcRequest {
        program_id,
        source: wrap_cua_program(code),
        input: Value::Null,
        allowed_tools: vec![TOOL_CUA.to_owned()],
        quota,
    })
}

/// Only values selected by `inspect` or `return` belong in the caller's transcript.
/// Keep audit metadata without duplicating AX trees, screenshots or typed text.
pub fn cua_run_output(outcome: PtcOutcome, held: Vec<CuaHeldInput>) -> Value {
    let mut records = outcome.tool_records;
    let mut output = outcome.output;
    // PTC truncation replaces JSON with a partial string. It cannot be
    // attached as an image, and the preview can contain raw screenshot bytes.
    if outcome.output_truncated
        && records.iter().any(|record| {
            record.tool == TOOL_CUA
                && !record.is_error
                && matches!(
                    record.arguments["method"].as_str(),
                    Some("screenshot" | "getText")
                )
        })
    {
        if let Some(fields) = output.as_object_mut() {
            fields.remove("preview");
            fields.insert(
                "message".into(),
                json!("Output limit reached. Inspect one screenshot at a time."),
            );
        }
    }
    let mut failure_codes = Vec::new();
    for record in &mut records {
        if record.tool == TOOL_CUA && record.is_error {
            if let Some(code) = record.output["code"].as_str().filter(|code| {
                crate::provider_registry::public_failure(code)
                    && !failure_codes.iter().any(|saved| saved == code)
            }) {
                failure_codes.push(code.to_owned());
            }
        }
        let method = record
            .arguments
            .get("method")
            .and_then(Value::as_str)
            .filter(|method| DSH_CUA_METHODS.contains(method));
        record.result_preview = method.unwrap_or(TOOL_CUA).to_owned();
        record.arguments = json!({ "method": method });
        record.output = Value::Null;
    }
    let failed = records.iter().filter(|record| record.is_error).count();
    let mut result = json!({
        "execution": {
            "status": if failed == 0 { "completed" } else { "partial_failure" },
            "total": records.len(),
            "failed": failed,
            "succeeded": records.len() - failed,
        },
        "output": output,
        "output_truncated": outcome.output_truncated,
        "tool_records": records,
        "held_inputs": held,
    });
    if !failure_codes.is_empty() {
        result["execution"]["failure_codes"] = json!(failure_codes);
    }
    result
}

/// A failed program cannot complete its paired key-up or mouse-up operations.
pub async fn cua_run_failure(engine: &DshCuaEngine, session_id: &str, error: CoreError) -> String {
    if !engine.sessions.needs_input_cleanup(session_id) {
        return error.to_string();
    }
    let release = DshCuaRequest {
        method: "releaseHeldInputs".into(),
        params: json!({}),
    };
    match engine.execute(session_id, &release).await {
        Ok(_) => error.to_string(),
        Err(cleanup) => {
            format!("{error}. Failed to release held inputs: {cleanup}. Retry cua_reset.")
        }
    }
}

/// JavaScript prelude defining `createCuaApi`, `globalThis.cua`, and `globalThis.inspect`
/// inside `WasmtimePtcRuntime` (mirroring DSH `packages/computer-use/cua/src/api.ts`).
pub const CUA_JS_PRELUDE: &str = r#"
const __cuaInspected = [];
function inspect(...values) {
  for (const value of values) {
    __cuaInspected.push(value);
  }
  return values.length === 1 ? values[0] : values;
}

function __cuaCreateApi(dispatch) {
  const observed = new Map();

  function currentSnapshot({ appHandle, windowId }) {
    const current = observed.get(appHandle);
    if (!current || current.windowId !== windowId) {
      throw new Error("Read await win.getElements() or getAccessibilityTree() on this surface first. Use the returned elementId within this same program.");
    }
    return current.snapshotId;
  }

  function coordinateParams(appHandle, windowId) {
    const current = observed.get(appHandle);
    if (current && current.windowId === windowId) {
      return { snapshotId: current.snapshotId };
    }
    return {};
  }

  function point(value) {
    if (!Array.isArray(value) || value.length !== 2 || !Number.isFinite(value[0]) || !Number.isFinite(value[1])) {
      throw new Error("INVALID_PARAMS: expected a finite [x, y] coordinate pair");
    }
    return { x: value[0], y: value[1] };
  }

  function checkedModifiers(value = []) {
    if (!Array.isArray(value) || !value.every(m => typeof m === "string" && m.trim())) {
      throw new Error("INVALID_PARAMS: modifiers must be an array of non-empty strings");
    }
    return [...value];
  }

  function checkedOptions(value = {}, fields) {
    if (!value || typeof value !== "object" || Array.isArray(value) ||
        Object.keys(value).some(key => !fields.includes(key))) {
      throw new Error("INVALID_PARAMS: expected an options object with only " + fields.join(", "));
    }
    return value;
  }

  function createSurface(target, capabilities, paramsFor, requireAx, requireKb) {
    function checkMethod(method) {
      const native = method === "waitForElement" ? "getState" : method;
      // These reads must reach the host permission checkpoint even
      // when the OS omits them from the helper's list of granted methods.
      if (capabilities.platform === "darwin" &&
          ((method === "listWindows" && capabilities.accessibility === false) ||
           (["getText", "screenshot"].includes(method) && capabilities.screenRecording === false))) return;
      if (Array.isArray(capabilities.methods) && !capabilities.methods.includes(native)) {
        throw new Error("UNSUPPORTED_OPERATION: " + method + " is not supported. Refresh cua.getCapabilities().");
      }
    }
    const scopedCall = (method, params) => {
      checkMethod(method);
      return dispatch({ method, params: paramsFor(params || {}) });
    };
    const systemInputOpt = (method, useSystemInput) => {
      if (useSystemInput === undefined || useSystemInput === false) return {};
      if (useSystemInput !== true) {
        throw new Error("INVALID_PARAMS: " + method + " useSystemInput must be a boolean");
      }
      if (capabilities.systemInput !== true) {
        throw new Error("SYSTEM_INPUT_BLOCKED: " + method + " useSystemInput is unavailable");
      }
      return { useSystemInput };
    };
    const elementParams = () => ({ snapshotId: currentSnapshot(target) });
    const contentGuard = (options) => {
      const opts = checkedOptions(options, ["expectedField"]);
      if (opts.expectedField === undefined) return {};
      if (capabilities.expectedField !== true || !target.windowId) {
        throw new Error("UNSUPPORTED_OPERATION: cannot guard content in this window");
      }
      const field = checkedOptions(opts.expectedField, ["elementId", "value"]);
      if (typeof field.elementId !== "string" || !field.elementId.trim() ||
          typeof field.value !== "string") {
        throw new Error("INVALID_PARAMS: expected a current elementId and complete field value");
      }
      return { expectedField: { elementId: field.elementId, value: field.value } };
    };

    const observe = async (options, details) => {
      requireAx();
      const req = { ...checkedOptions(options, ["maxElements", "maxDepth", "includeMenus", "details", "showDiff", "rootElementId"]) };
      if (req.rootElementId !== undefined) req.snapshotId = currentSnapshot(target);
      observed.delete(target.appHandle);
      const state = await scopedCall("getState", details ? { ...req, details: true } : req);
      observed.set(target.appHandle, {
        snapshotId: state.snapshotId,
        windowId: target.windowId,
      });
      return state;
    };
    const surface = {
      async show() {
        return await scopedCall("show", {});
      },
      async getSnapshot(options) {
        return await observe(options, true);
      },
      async getAccessibilityTree(options) {
        const state = await observe(options, false);
        return state.delta ? JSON.stringify(state.delta) : state.tree;
      },
      async getElements(options) {
        const state = await observe(options, true);
        if (state.delta) return [...state.delta.added, ...state.delta.updated];
        if (!Array.isArray(state.elements)) {
          throw new Error("Structured elements unavailable. Use getAccessibilityTree() for text.");
        }
        const rows = state.elements.slice();
        Object.defineProperties(rows, {
          truncated: { value: state.truncated !== false },
          observationStatus: { value: state.observationStatus },
        });
        return rows;
      },
      async listActions(elementId) {
        requireAx();
        return await scopedCall("listActions", { ...elementParams(), elementId });
      },
      async getActionSchema(action) {
        checkMethod("getActionSchema");
        return await dispatch({ method: "getActionSchema", params: { action } });
      },
      async performAction(elementId, name, argument) {
        requireAx();
        const params = { ...elementParams(), elementId, action: name };
        if (argument !== undefined) params.argument = argument;
        return await scopedCall("performAction", params);
      },
      async selectItem(elementId) {
        requireAx();
        return await scopedCall("performAction", { ...elementParams(), elementId, action: "AXSelect" });
      },
      async invoke(elementId, options) {
        requireAx();
        return await scopedCall("invoke", { ...elementParams(), elementId, ...contentGuard(options) });
      },
      async setValue(elementId, value, options) {
        requireAx();
        return await scopedCall("setValue", { ...elementParams(), elementId, value, ...contentGuard(options) });
      },
      async selectText(elementId, text, options) {
        requireAx();
        const opts = checkedOptions(options, ["prefix", "suffix", "selectionType"]);
        return await scopedCall("selectText", { ...elementParams(), elementId, text, ...opts });
      },
      async typeText(text) {
        requireKb();
        return await scopedCall("typeText", { text });
      },
      async paste(text, options) {
        requireKb();
        return await scopedCall("paste", { text, ...checkedOptions(options, ["format"]) });
      },
      async pressKey(key, modifiers, options) {
        requireKb();
        return await scopedCall("pressKey", {
          key,
          modifiers: checkedModifiers(modifiers),
          ...systemInputOpt("pressKey", checkedOptions(options, ["useSystemInput"]).useSystemInput),
        });
      },
      async sendKeyEvent(key, direction, options) {
        requireKb();
        return await scopedCall("sendKeyEvent", {
          key,
          direction,
          ...systemInputOpt("sendKeyEvent", checkedOptions(options, ["useSystemInput"]).useSystemInput),
        });
      },
    };
    return { surface, scopedCall, elementParams, systemInputOpt };
  }

  function createWindow(appHandle, windowId, capabilities) {
    const base = createSurface(
      { appHandle, windowId },
      capabilities,
      (p) => ({ ...p, appHandle, windowId }),
      () => {},
      () => {
        if (!Array.isArray(capabilities.keyboard) || !capabilities.keyboard.includes("window")) {
          throw new Error("Window-scoped keyboard input is not supported on current platform.");
        }
      },
    );
    return {
      ...base.surface,
      windowId,
      async getInputCapabilities() {
        return await base.scopedCall("getInputCapabilities", {});
      },
      async waitForElement(match, options) {
        const opts = checkedOptions(options, ["timeoutMs","maxElements","maxDepth"]);
        observed.delete(appHandle);
        const result = await base.scopedCall("waitForElement", { ...opts, match });
        if (result.status === "matched") observed.set(appHandle, { windowId, snapshotId: result.snapshotId });
        return result;
      },
      async getScreenshot(options) {
        return await base.scopedCall("screenshot", checkedOptions(options, ["region"]));
      },
      async getText(options) {
        return await base.scopedCall("getText", checkedOptions(options, ["region"]));
      },
      async mouseMove(targetPoint, options) {
        const opts = checkedOptions(options, ["relative", "useSystemInput"]);
        const extra = {
          ...(opts.relative !== undefined ? { relative: opts.relative } : {}),
          ...base.systemInputOpt("mouseMove", opts.useSystemInput),
        };
        if (typeof targetPoint === "string") {
          return await base.scopedCall("mouseMove", {
            ...base.elementParams(),
            elementId: targetPoint,
            ...extra,
          });
        }
        return await base.scopedCall("mouseMove", {
          ...coordinateParams(appHandle, windowId),
          ...point(targetPoint),
          ...extra,
        });
      },
      async toggleMouse(mouseButton, direction, options) {
        return await base.scopedCall("toggleMouse", {
          mouseButton,
          direction,
          ...base.systemInputOpt("toggleMouse", checkedOptions(options, ["useSystemInput"]).useSystemInput),
        });
      },
      async click(targetPoint, options) {
        const opts = checkedOptions(options, ["mouseButton", "clickCount", "modifiers", "holdMs", "relative", "useSystemInput"]);
        const { mouseButton = "left", clickCount = 1 } = opts;
        if (mouseButton !== "left" && clickCount !== 1) {
          throw new Error("Only left double-click is supported");
        }
        const common = {
          ...(opts.modifiers !== undefined ? { modifiers: checkedModifiers(opts.modifiers) } : {}),
          ...(opts.holdMs !== undefined ? { holdMs: opts.holdMs } : {}),
          ...(opts.relative !== undefined ? { relative: opts.relative } : {}),
          ...base.systemInputOpt("click", opts.useSystemInput),
        };
        if (typeof targetPoint === "string") {
          return await base.scopedCall("click", {
            ...base.elementParams(),
            elementId: targetPoint,
            ...(mouseButton !== "left" ? { mouseButton } : {}),
            ...(clickCount !== 1 ? { clickCount } : {}),
            ...common,
          });
        }
        return await base.scopedCall("click", {
          ...coordinateParams(appHandle, windowId),
          ...point(targetPoint),
          mouseButton,
          clickCount,
          ...common,
        });
      },
      async scroll(options) {
        const opts = checkedOptions(options, ["elementId", "x", "y", "deltaLinesX", "deltaLinesY", "relative"]);
        const { deltaLinesX = 0, deltaLinesY = 0 } = opts;
        if (!Number.isFinite(deltaLinesX) || !Number.isFinite(deltaLinesY)) {
          throw new Error("INVALID_PARAMS: scroll deltas must be finite numbers");
        }
        if (deltaLinesX === 0 && deltaLinesY === 0) {
          throw new Error("At least one scroll delta must be nonzero");
        }
        return await base.scopedCall("scroll", {
          ...(opts.elementId === undefined ? coordinateParams(appHandle, windowId) : { ...base.elementParams(), elementId: opts.elementId }),
          x: opts.x,
          y: opts.y,
          deltaLinesX,
          deltaLinesY,
          ...(opts.relative !== undefined ? { relative: opts.relative } : {}),
        });
      },
      async drag(from, to, options) {
        const opts = checkedOptions(options, ["relative", "mouseButton", "modifiers", "useSystemInput"]);
        const start = point(from);
        const end = point(to);
        return await base.scopedCall("drag", {
          ...coordinateParams(appHandle, windowId),
          fromX: start.x,
          fromY: start.y,
          toX: end.x,
          toY: end.y,
          ...(opts.relative !== undefined ? { relative: opts.relative } : {}),
          ...(opts.mouseButton !== undefined ? { mouseButton: opts.mouseButton } : {}),
          ...(opts.modifiers !== undefined ? { modifiers: checkedModifiers(opts.modifiers) } : {}),
          ...base.systemInputOpt("drag", opts.useSystemInput),
        });
      },
    };
  }

  function createApp(appHandle, capabilities) {
    const base = createSurface(
      { appHandle },
      capabilities,
      (p) => ({ ...p, appHandle }),
      () => {
        if (!capabilities.appLevelAccessibility) {
          throw new Error("Application-level accessibility is not supported on current platform; observe a window instead.");
        }
      },
      () => {
        if (!Array.isArray(capabilities.keyboard) || !capabilities.keyboard.includes("app")) {
          throw new Error("App-scoped keyboard input is not supported on current platform.");
        }
      },
    );
    // Both names resolve the same scoped window list. Methods are local to
    // the current script and do not change inspect()/JSON metadata.
    const getWindows = async () => {
      const rows = await base.scopedCall("listWindows", {});
      if (!Array.isArray(rows)) throw new Error("Invalid listWindows response");
      return rows.map(row => {
        if (!row || typeof row.windowId !== "string" || !row.windowId) {
          throw new Error("Missing windowId in listWindows response");
        }
        const win = createWindow(appHandle, row.windowId, capabilities);
        for (const [name, method] of Object.entries(win)) {
          if (typeof method === "function") Object.defineProperty(row, name, { value: method, enumerable: false });
        }
        return row;
      });
    };
    return {
      ...base.surface,
      appHandle,
      async launch() {
        return await base.scopedCall("launchApp", {});
      },
      async activate() {
        return await base.scopedCall("activate", {});
      },
      getWindows,
      listWindows: getWindows,
      async getWindow(windowId) {
        if (typeof windowId !== "string" || windowId.length === 0) {
          throw new Error("getWindow windowId must be a non-empty string");
        }
        return createWindow(appHandle, windowId, capabilities);
      },
    };
  }

  const api = {
    async getCapabilities() {
      return await dispatch({ method: "getCapabilities", params: {} });
    },
    async listApps() {
      const rows = await dispatch({ method: "listApps", params: {} });
      return (Array.isArray(rows) ? rows : []).map((row) => {
        const selector = row.id || row.bundleId || (row.isRunning && row.pid !== undefined ? String(row.pid) : row.name);
        return { ...row, id: selector, displayName: row.displayName || row.name };
      });
    },
    async findApps(query) {
      return await dispatch({ method: "findApps", params: { query: query === undefined ? null : query } });
    },
    async getState() {
      return { apps: await api.listApps(), browsers: [] };
    },
    async getApp(selector, options) {
      if (typeof selector !== "string" || selector.trim().length === 0) {
        throw new Error("getApp selector must be a non-empty string");
      }
      const opts = checkedOptions(options, ["access", "launchIfNeeded"]);
      if (opts.access !== undefined && !["view", "control"].includes(opts.access) ||
          opts.launchIfNeeded !== undefined && typeof opts.launchIfNeeded !== "boolean" ||
          opts.launchIfNeeded && opts.access !== "control") {
        throw new Error("INVALID_PARAMS: choose view or control; launchIfNeeded requires explicit control");
      }
      if (opts.launchIfNeeded && (await api.getCapabilities()).launchIfNeeded !== true) {
        throw new Error("UNSUPPORTED_OPERATION: verified background launch unavailable");
      }
      const res = await dispatch({ method: "getApp", params: { selector, ...opts } });
      const caps = await api.getCapabilities();
      const app = createApp(res.appHandle, caps);
      if (opts.launchIfNeeded) app.launched = res.launched;
      return app;
    },
  };
  return api;
}

const cua = __cuaCreateApi((req) => tools.cua(req));
globalThis.cua = cua;
globalThis.inspect = inspect;
"#;

/// Wrap user `cua_run_code` statements with the preinstalled `cua` object API and `inspect(...)`.
pub fn wrap_cua_program(user_code: &str) -> String {
    format!(
        "{CUA_JS_PRELUDE}\nconst __userResult = await (async () => {{\n{user_code}\n}})();\nreturn {{ inspected: __cuaInspected, result: __userResult === undefined ? null : __userResult }};\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn caught_failures_keep_only_unique_trusted_codes_without_arguments_or_messages() {
        use agistack_core::agent::PtcToolCallRecord;
        let entry = |tool: &str, code: &str, is_error| PtcToolCallRecord {
            call_id: "fixture".into(),
            tool: tool.into(),
            arguments: json!({"method":"invoke","value":"private"}),
            output: json!({"code":code,"error":"private"}),
            is_error,
            result_preview: "private".into(),
        };
        let records = vec![
            entry(TOOL_CUA, "STALE_ELEMENT", true),
            entry(TOOL_CUA, "STALE_ELEMENT", true),
            entry(TOOL_CUA, "UNTRUSTED_PRIVATE_DATA", true),
            entry(TOOL_CUA, "APP_NOT_RUNNING", false),
            entry("another_tool", "APP_TARGET_FORBIDDEN", true),
            entry(TOOL_CUA, "SCREENSHOT_REQUIRED", true),
        ];
        let result = cua_run_output(
            PtcOutcome {
                output: json!(true),
                output_truncated: false,
                tool_calls_used: records.len(),
                fuel_used: 1,
                tool_records: records,
                spill_id: None,
            },
            vec![],
        );
        assert_eq!(
            result["execution"]["failure_codes"],
            json!(["STALE_ELEMENT", "SCREENSHOT_REQUIRED"])
        );
        assert_eq!(result["execution"]["failed"], 5);
        assert!(!result.to_string().to_lowercase().contains("private"));
    }
    #[test]
    fn history_controls_are_desktop_only_and_never_become_script_source() {
        let good = json!({"code":"return null","screenshotHistory":{"release":["fixture-id"],"restore":["other"]}});
        assert!(build_cua_request("mcp".into(), &good).is_err());
        let program = build_desktop_request("desktop".into(), good).unwrap();
        assert!(!program.source.contains("fixture-id"));
        for bad in [
            json!({}),
            json!({"release":[]}),
            json!({"release":[""]}),
            json!({"release":[false]}),
            json!({"release":["a","a"]}),
            json!({"release":["a"],"restore":["a"]}),
            json!({"retain":["a"]}),
            json!({"release":(0..65).map(|n|n.to_string()).collect::<Vec<_>>()}),
        ] {
            let args = json!({"code":"return null","screenshotHistory":bad});
            assert_eq!(
                build_desktop_request("desktop".into(), args)
                    .unwrap_err()
                    .code,
                "INVALID_PARAMS"
            );
        }
    }
}
