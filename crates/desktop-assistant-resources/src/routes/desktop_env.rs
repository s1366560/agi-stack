//! Desktop environment routes for `/displays`, `/window-lock`, `/recordings`,
//! and `/permissions/*` under `/api/v1/p/agistack.opensky/*`.

use std::sync::Arc;

use agistack_opensky_contracts::OpenskyDisplayDto;
use agistack_plugin_sdk::native::{
    route_handler, PluginHttpRequest, PluginHttpResponse, RuntimeResult, ScopedHostApi,
};
use agistack_runtime::DesktopInspectRequest;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::time::{timeout, Duration};

use crate::guard::display::resolve_display;
use crate::guard::verify::{query_displays, query_foreground_identity};
use crate::plugin::OpenskyState;

use super::{err_resp, require_perm, PERM_MANAGE, PERM_USE};

#[derive(Debug, Deserialize)]
struct SelectDisplayBody {
    display_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct WindowLockBody {
    #[serde(default)]
    lock: Option<bool>,
    #[serde(default)]
    locked: Option<bool>,
    #[serde(default)]
    release: Option<bool>,
    #[serde(default)]
    window_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RecordingActionBody {
    #[serde(default = "default_start")]
    action: String,
    #[serde(default)]
    duration_seconds: Option<u8>,
    #[serde(default)]
    display_id: Option<String>,
    #[serde(default)]
    window_id: Option<String>,
    #[serde(default)]
    recording_id: Option<String>,
}

fn default_start() -> String {
    "start".into()
}

#[derive(Debug, Default, Deserialize)]
struct PermissionActionBody {
    #[serde(default)]
    permission: Option<String>,
}

pub(super) fn register_desktop_env_routes(
    host: &ScopedHostApi,
    state: Arc<OpenskyState>,
) -> RuntimeResult<()> {
    register_display_routes(host, Arc::clone(&state))?;
    register_window_lock_routes(host, Arc::clone(&state))?;
    register_recording_routes(host, Arc::clone(&state))?;
    register_permission_routes(host, state)?;
    Ok(())
}

fn register_display_routes(host: &ScopedHostApi, state: Arc<OpenskyState>) -> RuntimeResult<()> {
    {
        let st = Arc::clone(&state);
        let api = host.clone();
        host.routes_register(
            "GET",
            "/displays",
            route_handler(move |req: PluginHttpRequest| {
                let st = Arc::clone(&st);
                let api = api.clone();
                async move {
                    match query_displays(&api, &req.principal).await {
                        Ok(displays) => {
                            let selected =
                                resolve_display(&displays, st.selected_display_id().as_deref())
                                    .map(|display| display.id.clone());
                            let dtos: Vec<OpenskyDisplayDto> = displays
                                .into_iter()
                                .map(|d| OpenskyDisplayDto {
                                    is_selected: selected.as_deref() == Some(d.id.as_str()),
                                    id: d.id,
                                    name: d.name,
                                    x: d.x,
                                    y: d.y,
                                    width: d.width,
                                    height: d.height,
                                    scale_factor: d.scale_factor,
                                    rotation: 0,
                                    is_primary: d.primary,
                                })
                                .collect();
                            PluginHttpResponse::ok_json(&dtos)
                        }
                        Err(e) => err_resp(503, "DISPLAYS_UNAVAILABLE", &e.to_string()),
                    }
                }
            }),
        )?;
    }

    {
        let st = Arc::clone(&state);
        let api = host.clone();
        host.routes_register(
            "POST",
            "/displays",
            route_handler(move |req: PluginHttpRequest| {
                let st = Arc::clone(&st);
                let api = api.clone();
                async move {
                    if let Some(resp) = require_perm(&api, &req.principal, PERM_MANAGE) {
                        return resp;
                    }
                    let body: SelectDisplayBody = match req.json_body() {
                        Ok(v) => v,
                        Err(e) => return err_resp(400, "INVALID_BODY", &e),
                    };
                    let displays = match query_displays(&api, &req.principal).await {
                        Ok(d) => d,
                        Err(e) => return err_resp(503, "DISPLAYS_UNAVAILABLE", &e.to_string()),
                    };
                    if resolve_display(&displays, body.display_id.as_deref()).is_none() {
                        return err_resp(
                            404,
                            "DISPLAY_NOT_FOUND",
                            "Target display is unavailable. Reconnect it or select another display.",
                        );
                    }
                    st.set_selected_display_id(body.display_id.clone());
                    st.broadcast_status_for_tenant(&req.principal.tenant_id);
                    PluginHttpResponse::ok_json(&json!({
                        "selected_display_id": body.display_id,
                    }))
                }
            }),
        )?;
    }

    Ok(())
}

fn register_window_lock_routes(
    host: &ScopedHostApi,
    state: Arc<OpenskyState>,
) -> RuntimeResult<()> {
    {
        let st = Arc::clone(&state);
        host.routes_register(
            "GET",
            "/window-lock",
            route_handler(move |req: PluginHttpRequest| {
                let st = Arc::clone(&st);
                async move {
                    let status = st.status_snapshot_for_tenant(&req.principal.tenant_id);
                    PluginHttpResponse::ok_json(&json!({
                        "window_locked": status.window_locked,
                        "window_id": st.locked_window_id(),
                        "title": status.locked_window_title,
                    }))
                }
            }),
        )?;
    }

    {
        let st = Arc::clone(&state);
        let api = host.clone();
        host.routes_register(
            "POST",
            "/window-lock",
            route_handler(move |req: PluginHttpRequest| {
                let st = Arc::clone(&st);
                let api = api.clone();
                async move {
                    let body: WindowLockBody = match req.json_body_or_default() {
                        Ok(v) => v,
                        Err(e) => return err_resp(400, "INVALID_BODY", &e),
                    };
                    let release = body.release.unwrap_or(false)
                        || body.lock == Some(false)
                        || body.locked == Some(false);
                    if release {
                        match api
                            .desktop_inspect_call(
                                &req.principal,
                                DesktopInspectRequest::WindowLock {
                                    window_id: None,
                                    release: true,
                                },
                            )
                            .await
                        {
                            Ok(r) if r.ok => {
                                st.set_window_lock(None, None);
                                st.broadcast_status_for_tenant(&req.principal.tenant_id);
                                crate::hud::publish_hud_state(&st, &req.principal).await;
                                return PluginHttpResponse::ok_json(&json!({
                                    "window_locked": false,
                                    "window_id": Value::Null,
                                    "title": Value::Null,
                                }));
                            }
                            Ok(r) => {
                                return err_resp(
                                    500,
                                    "WINDOW_LOCK_FAILED",
                                    r.error.as_deref().unwrap_or("window unlock failed"),
                                );
                            }
                            Err(e) => {
                                return err_resp(503, "WINDOW_LOCK_ERROR", &e.to_string());
                            }
                        }
                    }

                    let (target_id, title) = if let Some(wid) = body.window_id {
                        (wid, None)
                    } else {
                        match query_foreground_identity(&api, &req.principal).await {
                            Ok(fg) => (fg.window_id, Some(fg.title)),
                            Err(e) => {
                                return err_resp(503, "FOREGROUND_UNAVAILABLE", &e.to_string())
                            }
                        }
                    };

                    match api
                        .desktop_inspect_call(
                            &req.principal,
                            DesktopInspectRequest::WindowLock {
                                window_id: Some(target_id.clone()),
                                release: false,
                            },
                        )
                        .await
                    {
                        Ok(r) if r.ok => {
                            st.set_window_lock(Some(target_id.clone()), title.clone());
                            st.broadcast_status_for_tenant(&req.principal.tenant_id);
                            crate::hud::publish_hud_state(&st, &req.principal).await;
                            PluginHttpResponse::ok_json(&json!({
                                "window_locked": true,
                                "window_id": target_id,
                                "title": title,
                            }))
                        }
                        Ok(r) => err_resp(
                            500,
                            "WINDOW_LOCK_FAILED",
                            r.error.as_deref().unwrap_or("window lock failed"),
                        ),
                        Err(e) => err_resp(503, "WINDOW_LOCK_ERROR", &e.to_string()),
                    }
                }
            }),
        )?;
    }

    Ok(())
}

fn register_recording_routes(host: &ScopedHostApi, state: Arc<OpenskyState>) -> RuntimeResult<()> {
    {
        let st = Arc::clone(&state);
        let api = host.clone();
        host.routes_register(
            "GET",
            "/recordings",
            route_handler(move |req: PluginHttpRequest| {
                let st = Arc::clone(&st);
                let api = api.clone();
                async move {
                    if let Some(resp) = require_perm(&api, &req.principal, PERM_USE) {
                        return resp;
                    }
                    let entries =
                        crate::recordings::list_managed_recordings(&st, &req.principal).await;
                    PluginHttpResponse::ok_json(&entries)
                }
            }),
        )?;
    }

    {
        let st = Arc::clone(&state);
        let api = host.clone();
        host.routes_register(
            "POST",
            "/recordings",
            route_handler(move |req: PluginHttpRequest| {
                let st = Arc::clone(&st);
                let api = api.clone();
                async move {
                    if let Some(resp) = require_perm(&api, &req.principal, PERM_USE) {
                        return resp;
                    }
                    let body: RecordingActionBody = match req.json_body() {
                        Ok(v) => v,
                        Err(e) => return err_resp(400, "INVALID_BODY", &e),
                    };
                    match body.action.trim().to_ascii_lowercase().as_str() {
                        "stop" => {
                            match crate::recordings::stop_managed_recording(
                                &st,
                                &req.principal,
                                body.recording_id,
                            )
                            .await
                            {
                                Ok((rec_id, output_path, data)) => {
                                    let mime_type = data
                                        .get("mime_type")
                                        .and_then(Value::as_str)
                                        .or_else(|| {
                                            output_path.as_deref().and_then(
                                                crate::recordings::recording_mime_type_for_path,
                                            )
                                        })
                                        .unwrap_or("video/mp4");
                                    PluginHttpResponse::ok_json(&json!({
                                        "stopped": true,
                                        "recording_id": rec_id,
                                        "mime_type": mime_type,
                                        "output_path": output_path,
                                        "data": data,
                                    }))
                                }
                                Err((404, msg)) => err_resp(404, "NO_ACTIVE_RECORDING", &msg),
                                Err((409, msg)) => {
                                    err_resp(409, "RECORDING_STOP_IN_PROGRESS", &msg)
                                }
                                Err((status, msg)) => {
                                    err_resp(status, "RECORDING_STOP_FAILED", &msg)
                                }
                            }
                        }
                        "start" => {
                            let secs = body.duration_seconds.unwrap_or(5);
                            match crate::recordings::start_managed_recording(
                                &st,
                                &req.principal,
                                secs,
                                body.display_id,
                                body.window_id,
                            )
                            .await
                            {
                                Ok(dto) => PluginHttpResponse::ok_json(&dto),
                                Err((status, msg)) => {
                                    let code = if msg.contains("recording_encoder_unavailable") {
                                        "recording_encoder_unavailable"
                                    } else {
                                        "RECORDING_UNAVAILABLE"
                                    };
                                    err_resp(status, code, &msg)
                                }
                            }
                        }
                        other => err_resp(
                            400,
                            "INVALID_ACTION",
                            &format!(
                                "unsupported recording action '{other}' (expected 'start' or 'stop')"
                            ),
                        ),
                    }
                }
            }),
        )?;
    }

    Ok(())
}

fn canonical_permission_field(obj: Option<&Value>, key: &str) -> Value {
    match obj.and_then(|v| v.get(key)) {
        Some(Value::Bool(b)) => Value::Bool(*b),
        Some(Value::String(s)) if !s.trim().is_empty() => {
            let trimmed = s.trim();
            if trimmed.eq_ignore_ascii_case("not_determined") {
                Value::String("not-determined".into())
            } else {
                Value::String(trimmed.to_ascii_lowercase())
            }
        }
        _ => Value::String("unknown".into()),
    }
}

fn normalize_bridge_permissions_payload(raw: Option<&Value>) -> Value {
    let Some(obj) = raw.and_then(Value::as_object) else {
        return Value::Null;
    };
    let has_canonical = obj.contains_key("accessibility")
        || obj.contains_key("screen")
        || obj.contains_key("microphone");
    if !has_canonical {
        return Value::Null;
    }
    let val = Value::Object(obj.clone());
    let accessibility = match obj.get("accessibility") {
        Some(Value::Null) | None => Value::Null,
        other => canonical_permission_field(other.map(|_| &val), "accessibility"),
    };
    let mut out = serde_json::Map::new();
    if let Some(p) = obj.get("platform").and_then(Value::as_str) {
        out.insert("platform".into(), Value::String(p.to_string()));
    }
    out.insert("accessibility".into(), accessibility);
    out.insert(
        "screen".into(),
        canonical_permission_field(Some(&val), "screen"),
    );
    out.insert(
        "microphone".into(),
        canonical_permission_field(Some(&val), "microphone"),
    );
    Value::Object(out)
}

fn build_permissions_snapshot(diag_data: &Value) -> Value {
    let driver_raw = diag_data.get("driver").and_then(|d| d.get("permissions"));
    let platform = diag_data
        .get("driver")
        .and_then(|d| d.get("platform"))
        .cloned()
        .unwrap_or_else(|| json!(std::env::consts::OS));
    let bridge_connected = diag_data
        .get("surface_bridge_connected")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let canonical_driver = json!({
        "accessibility": canonical_permission_field(driver_raw, "accessibility"),
        "screen": canonical_permission_field(driver_raw, "screen"),
        "microphone": canonical_permission_field(driver_raw, "microphone"),
    });
    let bridge_permissions = if bridge_connected {
        normalize_bridge_permissions_payload(diag_data.get("bridge_permissions"))
    } else {
        Value::Null
    };
    json!({
        "platform": platform,
        "driver_kind": diag_data["driver"]["driver_kind"],
        "permission_owner": "agistack-host",
        "surface_bridge_connected": bridge_connected,
        "permissions": canonical_driver,
        "bridge_permissions": bridge_permissions,
        "driver_helpers": driver_raw.cloned().unwrap_or(Value::Null),
    })
}

fn register_permission_routes(host: &ScopedHostApi, state: Arc<OpenskyState>) -> RuntimeResult<()> {
    if state.has_sharing_controls() {
        let st = Arc::clone(&state);
        host.routes_register(
            "POST",
            "/sharing",
            route_handler(move |req: PluginHttpRequest| {
                let st = Arc::clone(&st);
                async move {
                    let Some(enabled) = req
                        .json_body::<Value>()
                        .ok()
                        .and_then(|v| v["enabled"].as_bool())
                    else {
                        return err_resp(400, "INVALID_BODY", "enabled must be a boolean");
                    };
                    if enabled {
                        if let Some(resp) = require_perm(st.host(), &req.principal, PERM_MANAGE) {
                            return resp;
                        }
                    }
                    match st.set_sharing(&req.principal, enabled).await {
                        Ok(()) => PluginHttpResponse::ok_json(
                            &st.status_snapshot_for_tenant(&req.principal.tenant_id),
                        ),
                        Err(e) => err_resp(503, "SHARING_UPDATE_FAILED", &e),
                    }
                }
            }),
        )?;
    }
    {
        let api = host.clone();
        let st = Arc::clone(&state);
        host.routes_register(
            "GET",
            "/permissions",
            route_handler(move |req: PluginHttpRequest| {
                let api = api.clone();
                let st = Arc::clone(&st);
                async move {
                    let native = match st.refresh_permissions(&req.principal).await {
                        Ok(status) => status,
                        Err(e) => return err_resp(503, "PERMISSIONS_UNAVAILABLE", &e),
                    };
                    match timeout(
                        Duration::from_secs(1),
                        api.desktop_inspect_call(
                            &req.principal,
                            DesktopInspectRequest::Diagnostics,
                        ),
                    )
                    .await
                    {
                        Ok(Ok(r)) if r.ok => {
                            let mut snapshot = build_permissions_snapshot(&native);
                            let diagnostics = build_permissions_snapshot(&r.data);
                            snapshot["driver_helpers"] = diagnostics["driver_helpers"].clone();
                            snapshot["bridge_permissions"] =
                                diagnostics["bridge_permissions"].clone();
                            PluginHttpResponse::ok_json(&snapshot)
                        }
                        _ => PluginHttpResponse::ok_json(&build_permissions_snapshot(&native)),
                    }
                }
            }),
        )?;
    }

    {
        let api = host.clone();
        host.routes_register(
            "POST",
            "/permissions",
            route_handler(move |req: PluginHttpRequest| {
                let api = api.clone();
                let st = Arc::clone(&state);
                async move {
                    if let Some(resp) = require_perm(&api, &req.principal, PERM_MANAGE) {
                        return resp;
                    }
                    let body: PermissionActionBody = match req.json_body_or_default() {
                        Ok(v) => v,
                        Err(e) => return err_resp(400, "INVALID_BODY", &e),
                    };
                    let target = body.permission.as_deref().unwrap_or_default();
                    if !matches!(target, "accessibility" | "screen" | "microphone") {
                        return err_resp(
                            400,
                            "INVALID_PERMISSION",
                            "permission must be 'accessibility', 'screen', or 'microphone'",
                        );
                    }
                    let request = api.desktop_inspect_call(
                        &req.principal,
                        DesktopInspectRequest::RequestPermission {
                            permission: target.into(),
                        },
                    );
                    let deadline = if target == "microphone" { 3 } else { 45 };
                    let Ok(result) = timeout(Duration::from_secs(deadline), request).await else {
                        return err_resp(
                            503,
                            "PERMISSIONS_UNAVAILABLE",
                            "Permission request timed out. Check system settings.",
                        );
                    };
                    match result {
                        Ok(r) if r.ok => {
                            let data = match st.refresh_permissions(&req.principal).await {
                                Ok(data) => data,
                                Err(e) => return err_resp(503, "PERMISSIONS_UNAVAILABLE", &e),
                            };
                            let mut snapshot = build_permissions_snapshot(&data);
                            snapshot["requested"] = json!(target);
                            snapshot["prompt_initiated"] = r.data["requested"].clone();
                            PluginHttpResponse::ok_json(&snapshot)
                        }
                        Ok(r) => err_resp(
                            503,
                            "PERMISSIONS_UNAVAILABLE",
                            r.error.as_deref().unwrap_or("permission request failed"),
                        ),
                        Err(e) => err_resp(503, "PERMISSIONS_UNAVAILABLE", &e.to_string()),
                    }
                }
            }),
        )?;
    }

    {
        let api = host.clone();
        host.routes_register(
            "POST",
            "/permissions/open-settings",
            route_handler(move |req: PluginHttpRequest| {
                let api = api.clone();
                async move {
                    if let Some(resp) = require_perm(&api, &req.principal, PERM_MANAGE) {
                        return resp;
                    }
                    let body: PermissionActionBody = match req.json_body_or_default() {
                        Ok(v) => v,
                        Err(e) => return err_resp(400, "INVALID_BODY", &e),
                    };
                    let target = body.permission.as_deref().unwrap_or_default();
                    if !matches!(
                        target,
                        "accessibility" | "screen" | "microphone" | "automation"
                    ) {
                        return err_resp(
                            400,
                            "INVALID_PERMISSION",
                            "permission must be 'accessibility', 'screen', 'microphone', or 'automation'",
                        );
                    }
                    let guidance = format!(
                        "Open OS Privacy Settings to grant '{target}' access for AGI Stack."
                    );
                    let opened = match api
                        .desktop_inspect_call(
                            &req.principal,
                            DesktopInspectRequest::OpenPermissionSettings {
                                permission: target.to_string(),
                            },
                        )
                        .await
                    {
                        Ok(r) if r.ok => r
                            .data
                            .get("opened")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        Ok(_) => false,
                        Err(agistack_runtime::RuntimeError::PermissionDenied { reason, .. }) => {
                            return err_resp(403, "PERMISSION_DENIED", &reason);
                        }
                        Err(_) => false,
                    };
                    PluginHttpResponse::ok_json(&json!({
                        "opened": opened,
                        "permission": target,
                        "guidance": guidance,
                    }))
                }
            }),
        )?;
    }

    Ok(())
}
