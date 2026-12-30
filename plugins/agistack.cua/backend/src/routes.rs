//! HTTP route handlers for `/api/v1/p/agistack.cua/*`.
use agistack_contracts::recovery::{EffectStatus, FailureDomain, FailureInfo};
use std::sync::Arc;

#[path = "catalog.rs"]
mod catalog;

use agistack_adapters_cua::{
    is_forbidden_app_target, CuaAppDescriptor, CuaConsentChoice, DshCuaEngine,
};
use agistack_agent_runtime_contracts::validate_session_id;
use agistack_cua_contracts::{
    CuaApplicationDecision, CuaApplicationDecisionRequest, CuaApplicationIdRequest,
    CuaPermissionActionRequest, CuaPermissionStatus, CuaSystemPermissionStateDto,
    SetSystemInputBlockedRequest,
};
use agistack_plugin_sdk::native::{
    route_handler, PluginHttpRequest, PluginHttpResponse, RuntimeResult, ScopedHostApi,
};
use serde_json::{json, Value};

fn err_resp(status: u16, code: &str, message: &str) -> PluginHttpResponse {
    PluginHttpResponse::json(status, &json!({ "error": code, "message": message }))
}

fn refusal(status: u16, code: &str) -> PluginHttpResponse {
    let mut failure = FailureInfo::new(FailureDomain::Permission, code);
    failure.effect = EffectStatus::None;
    PluginHttpResponse::json(status, &json!({"error":code,"failure":failure}))
}

fn valid_id(id: &str) -> bool {
    id.len() <= 255
        && id.contains('.')
        && id.split('.').all(|part| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

async fn save_decision(
    host: &ScopedHostApi,
    engine: &DshCuaEngine,
    request: &PluginHttpRequest,
) -> PluginHttpResponse {
    if host
        .check_principal_permission(&request.principal, "agistack.cua:manage")
        .is_err()
    {
        return err_resp(
            403,
            "FORBIDDEN",
            "Desktop Computer Use management access required",
        );
    }
    let CuaApplicationDecisionRequest {
        id,
        decision,
        from_catalog,
    } = match request.json_body() {
        Ok(parsed) => parsed,
        Err(error) => return err_resp(400, "INVALID_BODY", &error),
    };
    if is_forbidden_app_target(&id) {
        return refusal(403, "APP_TARGET_FORBIDDEN");
    }
    if !valid_id(&id) {
        return refusal(400, "INVALID_APP_ID");
    }
    let from_catalog = from_catalog.unwrap_or_default();
    let app_name = if from_catalog {
        let rows = match catalog::applications(host, engine, request).await {
            Ok(rows) => rows,
            Err(error) => return error,
        };
        let Some(selected) = rows.into_iter().find(|candidate| candidate.id == id) else {
            return refusal(409, "APP_NOT_AVAILABLE");
        };
        if !catalog::authorized(host, request) {
            return refusal(403, "DESKTOP_OWNER_REQUIRED");
        }
        selected.app_name
    } else {
        id.clone()
    };
    let app = CuaAppDescriptor {
        app_name,
        icon_target: from_catalog.then(|| id.clone()),
        id,
        executable_path: None,
        attributes: Default::default(),
    };
    let choice = match decision {
        CuaApplicationDecision::AlwaysAllow => CuaConsentChoice::AlwaysAllow,
        CuaApplicationDecision::AlwaysDeny => CuaConsentChoice::AlwaysDeny,
    };
    if let Err(error) = engine
        .permissions
        .record_decision("desktop-settings", &app, choice)
    {
        return err_resp(500, "PERMISSION_STORE_ERROR", &error);
    }
    if choice == CuaConsentChoice::AlwaysDeny {
        if let Err(error) = engine.retire_app(&app.id).await {
            return err_resp(500, error.code, &error.message);
        }
    }
    PluginHttpResponse::ok_json(&engine.applications())
}

pub(crate) fn register_routes(
    host: &ScopedHostApi,
    engine: Arc<DshCuaEngine>,
) -> RuntimeResult<()> {
    let desktop = host.runtime_profile() == "desktop";
    super::control::register(host, engine.clone())?;
    catalog::register(host, engine.clone())?;
    {
        let eng = Arc::clone(&engine);
        let access = host.clone();
        host.routes_register(
            "GET",
            "/status",
            route_handler(move |req| {
                let eng = Arc::clone(&eng);
                let host = access.clone();
                async move {
                    let mut status = eng.status().await;
                    if let Some(sid) = req.query.get("session_id") {
                        if desktop
                            && req.principal.auth_method == "local_ipc"
                            && host
                                .check_principal_permission(&req.principal, "agistack.cua:manage")
                                .is_ok()
                            && validate_session_id(sid).is_ok()
                        {
                            status.input = eng.sessions.input_state(sid);
                        }
                    }
                    PluginHttpResponse::ok_json(&status).with_header("Cache-Control", "no-store")
                }
            }),
        )?;
    }
    {
        let eng = Arc::clone(&engine);
        host.routes_register(
            "GET",
            "/access/system",
            route_handler(move |_| {
                let eng = Arc::clone(&eng);
                async move {
                    if !desktop {
                        return PluginHttpResponse::ok_json(&CuaSystemPermissionStateDto {
                            platform: "unsupported".into(),
                            accessibility: CuaPermissionStatus::Unknown,
                            screen_recording: CuaPermissionStatus::Unknown,
                            desktop_locked: None,
                            capture_available: None,
                            elevated: None,
                            helper_available: false,
                            supports_system_input: Some(false),
                            helper_error: None,
                            recovery_guidance: Some("Open Computer Use in the desktop app.".into()),
                            responsible_process: None,
                        });
                    }
                    match eng.system_status().await {
                        Ok(state) => PluginHttpResponse::ok_json(&state),
                        Err(err) => err_resp(503, err.code, &err.message),
                    }
                }
            }),
        )?;
    }
    {
        let eng = Arc::clone(&engine);
        host.routes_register(
            "GET",
            "/access/applications",
            route_handler(move |_| {
                let eng = Arc::clone(&eng);
                async move { PluginHttpResponse::ok_json(&eng.applications()) }
            }),
        )?;
    }
    {
        let eng = Arc::clone(&engine);
        let access = host.clone();
        host.routes_register(
            "GET",
            "/access/icons",
            route_handler(move |req| {
                let eng = Arc::clone(&eng);
                let access = access.clone();
                async move {
                    if !catalog::authorized(&access, &req) {
                        return PluginHttpResponse::ok_json(&json!({}));
                    }
                    PluginHttpResponse::ok_json(&eng.application_icons().await)
                        .with_header("Cache-Control", "no-store")
                }
            }),
        )?;
    }
    {
        let eng = Arc::clone(&engine);
        host.routes_register(
            "GET",
            "/access/system-input",
            route_handler(move |_| {
                let eng = Arc::clone(&eng);
                async move {
                    let mut config = eng.system_input_config();
                    config.supported &= desktop;
                    PluginHttpResponse::ok_json(&config)
                }
            }),
        )?;
    }
    if !desktop {
        // Keep the management view readable without exposing local effects.
        for route in host
            .manifest()
            .routes
            .iter()
            .filter(|r| r.method == "POST" && r.path != "/automation")
        {
            host.routes_register(
                "POST",
                &route.path,
                route_handler(|_| async {
                    err_resp(
                        403,
                        "DESKTOP_REQUIRED",
                        "Computer Use requires the desktop app",
                    )
                }),
            )?;
        }
        return Ok(());
    }
    {
        let eng = Arc::clone(&engine);
        host.routes_register(
            "POST",
            "/access/system-input",
            route_handler(move |req| {
                let eng = Arc::clone(&eng);
                async move {
                    let parsed: SetSystemInputBlockedRequest =
                        match serde_json::from_slice(&req.body) {
                            Ok(v) => v,
                            Err(e) => {
                                return err_resp(400, "INVALID_BODY", &e.to_string());
                            }
                        };
                    match eng.set_system_input_blocked(parsed.blocked) {
                        Ok(cfg) => PluginHttpResponse::ok_json(&cfg),
                        Err(err) => err_resp(409, err.code, &err.message),
                    }
                }
            }),
        )?;
    }
    {
        let eng = Arc::clone(&engine);
        let api = host.clone();
        host.routes_register(
            "POST",
            "/access/request-permission",
            route_handler(move |req| {
                let eng = Arc::clone(&eng);
                let host = api.clone();
                async move {
                    if req.principal.auth_method != "local_ipc"
                        || host
                            .check_principal_permission(&req.principal, "agistack.cua:manage")
                            .is_err()
                    {
                        return refusal(403, "DESKTOP_OWNER_REQUIRED");
                    }
                    let parsed: CuaPermissionActionRequest = match serde_json::from_slice(&req.body)
                    {
                        Ok(v) => v,
                        Err(e) => {
                            return err_resp(400, "INVALID_BODY", &e.to_string());
                        }
                    };
                    let locale = parsed.locale.as_deref().unwrap_or("en");
                    match eng.request_permission(parsed.permission, locale).await {
                        Ok(state) => PluginHttpResponse::ok_json(&state),
                        Err(err) => err_resp(500, err.code, &err.message),
                    }
                }
            }),
        )?;
    }
    {
        let eng = Arc::clone(&engine);
        let api = host.clone();
        host.routes_register(
            "POST",
            "/access/open-settings",
            route_handler(move |req| {
                let eng = Arc::clone(&eng);
                let host = api.clone();
                async move {
                    if req.principal.auth_method != "local_ipc"
                        || host
                            .check_principal_permission(&req.principal, "agistack.cua:manage")
                            .is_err()
                    {
                        return refusal(403, "DESKTOP_OWNER_REQUIRED");
                    }
                    let parsed: CuaPermissionActionRequest = match serde_json::from_slice(&req.body)
                    {
                        Ok(v) => v,
                        Err(e) => {
                            return err_resp(400, "INVALID_BODY", &e.to_string());
                        }
                    };
                    let locale = parsed.locale.as_deref().unwrap_or("en");
                    match eng.open_settings(parsed.permission, locale).await {
                        Ok(()) => PluginHttpResponse::ok_json(&json!({ "opened": true })),
                        Err(err) => err_resp(500, err.code, &err.message),
                    }
                }
            }),
        )?;
    }
    {
        let access = host.clone();
        let eng = Arc::clone(&engine);
        host.routes_register(
            "POST",
            "/access/decision",
            route_handler(move |req| {
                let eng = Arc::clone(&eng);
                let access = access.clone();
                async move { save_decision(&access, &eng, &req).await }
            }),
        )?;
    }
    {
        let eng = Arc::clone(&engine);
        host.routes_register(
            "POST",
            "/access/revoke",
            route_handler(move |req| {
                let eng = Arc::clone(&eng);
                async move {
                    let parsed: CuaApplicationIdRequest = match serde_json::from_slice(&req.body) {
                        Ok(v) => v,
                        Err(e) => {
                            return err_resp(400, "INVALID_BODY", &e.to_string());
                        }
                    };
                    let revoked = match eng.permissions.revoke(&parsed.id) {
                        Ok(removed) => removed,
                        Err(err) => return err_resp(500, "PERMISSION_STORE_ERROR", &err),
                    };
                    if let Err(error) = eng.retire_app(&parsed.id).await {
                        return err_resp(500, error.code, &error.message);
                    }
                    PluginHttpResponse::ok_json(&json!({"revoked":revoked,"id":parsed.id}))
                }
            }),
        )?;
    }
    {
        let eng = Arc::clone(&engine);
        host.routes_register(
            "POST",
            "/access/retry-approval",
            route_handler(move |req| {
                let eng = Arc::clone(&eng);
                async move {
                    let parsed: CuaApplicationIdRequest = match serde_json::from_slice(&req.body) {
                        Ok(v) => v,
                        Err(e) => {
                            return err_resp(400, "INVALID_BODY", &e.to_string());
                        }
                    };
                    match eng.retry_approval(&parsed.id) {
                        Ok(cleared) => PluginHttpResponse::ok_json(
                            &json!({ "cleared": cleared, "id": parsed.id }),
                        ),
                        Err(err) => err_resp(500, err.code, &err.message),
                    }
                }
            }),
        )?;
    }
    {
        let eng = Arc::clone(&engine);
        host.routes_register(
            "POST",
            "/reset",
            route_handler(move |req| {
                let eng = Arc::clone(&eng);
                async move {
                    let body = match req.json_value() {
                        Ok(Value::Object(fields)) => fields,
                        _ => return err_resp(400, "INVALID_BODY", "Expected an object"),
                    };
                    let session_id = if body.is_empty() {
                        "default"
                    } else {
                        match body.get("session_id").and_then(Value::as_str) {
                            Some(id) if body.len() == 1 && validate_session_id(id).is_ok() => id,
                            _ => {
                                return err_resp(400, "INVALID_BODY", "Expected a valid session_id")
                            }
                        }
                    };
                    match eng.reset_session(session_id).await {
                        Ok(res) => PluginHttpResponse::ok_json(&res),
                        Err(err) => err_resp(500, err.code, &err.message),
                    }
                }
            }),
        )?;
    }
    Ok(())
}
