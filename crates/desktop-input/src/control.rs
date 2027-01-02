//! Whole-device control belongs to the local desktop owner. Session tools
//! cannot mint this permission or choose a device by supplying an ID.
use super::*;
use agistack_automation_control::{AutomationRequest, Refusal};
use agistack_plugin_sdk::native::{route_handler, PluginHttpResponse as Response};

pub(super) fn register(host: &ScopedHostApi, engine: Arc<DshCuaEngine>) -> RuntimeResult<()> {
    super::review::register(host, engine.clone())?;
    if host.runtime_profile() == "desktop"
        && host
            .manifest()
            .events
            .handles
            .iter()
            .any(|h| h.topic == "cua.permission.check")
    {
        let eng = engine.clone();
        let api = host.clone();
        host.events_handle(
            "cua.permission.check",
            Arc::new(move |env| {
                let eng = eng.clone();
                let api = api.clone();
                Box::pin(async move {
                    if env.source_plugin != AGENT_RUNTIME_PLUGIN_ID
                        || env.caller_auth_method != "local_ipc"
                        || api
                            .check_principal_permission(&env.to_principal(), "agistack.cua:manage")
                            .is_err()
                    {
                        return Ok(json!({"ready":false}));
                    }
                    use agistack_cua_contracts::CuaPermissionStatus::Granted;
                    let sys = eng
                        .system_status()
                        .await
                        .map_err(|e| RuntimeError::Other(e.to_string()))?;
                    let payload = &env.payload;
                    let sid = payload["session_id"].as_str().unwrap_or_default();
                    let confirm = payload["confirm"] == true;
                    let active = || {
                        api.is_current()
                            && eng.device.native_ticket().is_some()
                            && !eng.device.interactive_paused()
                    };
                    if !active()
                        || !sys.helper_available
                        || sys.desktop_locked == Some(true)
                        || validate_session_id(sid).is_err()
                    {
                        return Ok(json!({"ready":false}));
                    }
                    let target = &payload["target"];
                    let ready = match payload["permission"].as_str() {
                        Some("application") => check_application(&eng, sid, target, confirm).await,
                        Some("screen_recording" | "accessibility") => {
                            sys.accessibility == Granted
                                && (payload["permission"] != "screen_recording"
                                    || sys.screen_recording == Granted)
                                && if confirm {
                                    eng.recheck_target(sid, target).await
                                } else {
                                    DshCuaEngine::has_permission_target(target)
                                }
                        }
                        _ => false,
                    };
                    Ok(json!({"ready":ready && active()}))
                })
            }),
        )?;
    }
    for route in host
        .manifest()
        .routes
        .iter()
        .filter(|r| r.path == "/automation")
    {
        let api = host.clone();
        let eng = engine.clone();
        let write = route.method == "POST";
        host.routes_register(
            &route.method,
            &route.path,
            route_handler(move |req| {
                let host = api.clone();
                let eng = eng.clone();
                async move {
                    let who = &req.principal;
                    if host.runtime_profile() != "desktop"
                        || who.auth_method != "local_ipc"
                        || host
                            .check_principal_permission(who, "agistack.cua:manage")
                            .is_err()
                    {
                        return Response::error(403, "DESKTOP_OWNER_REQUIRED");
                    }
                    let actor = (who.tenant_id.clone(), who.user_id.clone());
                    if !write {
                        return Response::ok_json(&eng.control_status(&actor))
                            .with_header("Cache-Control", "no-store");
                    }
                    let Ok(request) = req.json_body::<AutomationRequest>() else {
                        return Response::error(400, "INVALID_OPERATION");
                    };
                    match eng.change_control(actor, request).await {
                        Ok(receipt) => {
                            Response::ok_json(&receipt).with_header("Cache-Control", "no-store")
                        }
                        Err(Refusal::Forbidden) => Response::error(403, "NOT_CONTROL_OWNER"),
                        Err(_) => Response::error(409, "STALE_TARGET"),
                    }
                }
            }),
        )?;
    }
    Ok(())
}

/// Reading a receipt can only check a stored grant. With an explicit resume,
/// ask the provider to resolve the exact app, without launching it or sending input.
async fn check_application(eng: &DshCuaEngine, sid: &str, target: &Value, confirm: bool) -> bool {
    use agistack_adapters_cua::{valid_application_id, CuaAccess, CuaAccessOutcome};
    let Some(id) = target["consent_app"]
        .as_str()
        .filter(|id| valid_application_id(id))
    else {
        return false;
    };
    let access = match target.get("access") {
        None => CuaAccess::Control,
        Some(v) if v == "control" => CuaAccess::Control,
        Some(v) if v == "view" => CuaAccess::View,
        _ => return false,
    };
    if target["launch_if_needed"] == true {
        return eng.recheck_consent_app(sid, target).await.is_ok_and(|app| {
            app.id == id
                && eng
                    .permissions
                    .check_access_for(sid, id, &app.attributes, access)
                    == CuaAccessOutcome::Allowed
        });
    }
    if eng
        .permissions
        .check_access_for(sid, id, &Default::default(), access)
        != CuaAccessOutcome::Allowed
    {
        return false;
    }
    if confirm && target.get("app").is_some() {
        return eng.recheck_target(sid, target).await;
    }
    !confirm
        || eng
            .execute(
                sid,
                &DshCuaRequest {
                    method: "getApp".into(),
                    params: json!({"selector":id}),
                },
            )
            .await
            .is_ok_and(|app| app["appId"] == id)
}
