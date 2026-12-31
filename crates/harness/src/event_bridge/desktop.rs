//! Decode permission stops only from the registered desktop tool owners.
use agistack_core::ports::{CoreError, CoreResult};
use agistack_runtime::RuntimeError;
use serde_json::Value;

pub(super) fn decode(
    tool: &str,
    plugin: &str,
    permission_id: Option<uuid::Uuid>,
    result: Result<Value, RuntimeError>,
) -> CoreResult<Value> {
    let resp = result.map_err(|e| match e {
        RuntimeError::ToolRejected(ref rejection)
            if tool == "desktop" && plugin == "agistack.opensky" =>
        {
            let code = match rejection.to_string().as_str() {
                "DESKTOP_PERMISSION_REQUIRED:accessibility" => "OPENSKY_ACCESSIBILITY_REQUIRED",
                "DESKTOP_PERMISSION_REQUIRED:screen_recording" => {
                    "OPENSKY_SCREEN_RECORDING_REQUIRED"
                }
                "DESKTOP_PERMISSION_REQUIRED:microphone" => "OPENSKY_MICROPHONE_REQUIRED",
                _ => return CoreError::ToolRejected(e.to_string()),
            };
            CoreError::DesktopPermission {
                code,
                target: serde_json::json!({"permission_id":permission_id.map(|id|id.to_string())}),
                progress: false,
            }
        }
        RuntimeError::ToolRejected(_) => CoreError::ToolRejected(e.to_string()),
        _ => CoreError::Tool(e.to_string()),
    })?;
    if matches!(tool, "cua" | "cua_run_code") && plugin == "agistack.cua" {
        if let Some(pause) = resp.get("desktop_permission") {
            let code = match pause["code"].as_str() {
                Some("CUA_APP_CONSENT_REQUIRED") => "CUA_APP_CONSENT_REQUIRED",
                Some("CUA_ACCESSIBILITY_REQUIRED") => "CUA_ACCESSIBILITY_REQUIRED",
                Some("CUA_SCREEN_RECORDING_REQUIRED") => "CUA_SCREEN_RECORDING_REQUIRED",
                _ => {
                    return Err(CoreError::Tool(
                        "Invalid desktop permission response".into(),
                    ))
                }
            };
            return Err(CoreError::DesktopPermission {
                code,
                target: pause["target"].clone(),
                progress: pause["progress"] != false,
            });
        }
    }
    Ok(resp)
}

pub(super) fn bind(tool: &str, plugin: &str, payload: &mut Value) -> Option<uuid::Uuid> {
    let permission_id =
        (tool == "desktop" && plugin == "agistack.opensky").then(uuid::Uuid::new_v4);
    if let Some(id) = permission_id {
        payload["permission_id"] = Value::String(id.to_string());
    }
    permission_id
}
