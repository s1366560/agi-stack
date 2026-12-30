//! Whole-device control belongs to the local desktop owner. Session tools
//! cannot mint this permission or choose a device by supplying an ID.
use super::*;
use agistack_automation_control::{AutomationRequest, Refusal};
use agistack_plugin_sdk::native::{route_handler, PluginHttpResponse as Response};

pub(super) fn register(host: &ScopedHostApi, engine: Arc<DshCuaEngine>) -> RuntimeResult<()> {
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
                    let granted = sys.helper_available
                        && sys.accessibility == Granted
                        && match env.payload["permission"].as_str() {
                            Some("screen_recording") => sys.screen_recording == Granted,
                            Some("accessibility") => true,
                            _ => false,
                        };
                    let mut ready = granted;
                    if granted && env.payload["confirm"] == true {
                        let sid = env.payload["session_id"].as_str().unwrap_or_default();
                        ready = validate_session_id(sid).is_ok()
                            && eng.recheck_target(sid, &env.payload["target"]).await;
                    }
                    Ok(json!({"ready":ready}))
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
