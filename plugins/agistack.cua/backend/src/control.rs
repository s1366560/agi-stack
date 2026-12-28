//! Whole-device control belongs to the local desktop owner. Session tools
//! cannot mint this permission or choose a device by supplying an ID.
use super::*;
use agistack_automation_control::{AutomationRequest, Refusal};
use agistack_plugin_sdk::native::{route_handler, PluginHttpResponse as Response};

pub(super) fn register(host: &ScopedHostApi, engine: Arc<DshCuaEngine>) -> RuntimeResult<()> {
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
