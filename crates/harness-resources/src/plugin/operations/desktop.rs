//! A permission receipt is resumable only by its original desktop owner.
//! A read may refresh status, but only an explicit resume reselects a target.
use super::{Event, FailureDomain, OperationReceipt, Store};
use agistack_core::agent::session::SessionLog;
use serde_json::{json, Value};

pub(super) fn permission(r: &OperationReceipt) -> Option<(&'static str, &'static str)> {
    let f = r
        .failure
        .as_ref()
        .filter(|f| f.domain == FailureDomain::Permission)?;
    Some(match f.code.as_str() {
        "CUA_APP_CONSENT_REQUIRED" => ("cua.permission.check", "application"),
        "CUA_ACCESSIBILITY_REQUIRED" => ("cua.permission.check", "accessibility"),
        "CUA_SCREEN_RECORDING_REQUIRED" => ("cua.permission.check", "screen_recording"),
        "OPENSKY_ACCESSIBILITY_REQUIRED" => ("opensky.sharing.check", "accessibility"),
        "OPENSKY_SCREEN_RECORDING_REQUIRED" => ("opensky.sharing.check", "screen_recording"),
        "OPENSKY_MICROPHONE_REQUIRED" => ("opensky.sharing.check", "microphone"),
        _ => return None,
    })
}

pub(super) fn target<'a>(log: &'a SessionLog, turn: u32, code: &str) -> Option<&'a Value> {
    log.iter_events().rev().find_map(|e| match &e.payload {
        Event::ToolResult {
            turn: t,
            error: Some(err),
            meta: Some(meta),
            ..
        } if *t == turn && err.desktop_permission() && err.code == code => {
            meta.get("desktop_permission")?.get("target")
        }
        _ => None,
    })
}

pub(super) async fn ready(
    store: &Store,
    r: &OperationReceipt,
    log: &SessionLog,
    turn: u32,
    confirm: bool,
) -> bool {
    let Some((topic, permission)) = permission(r) else {
        return true;
    };
    if store.host.runtime_profile() != "desktop"
        || store.principal.auth_method != "local_ipc"
        || !store.authorized()
    {
        return false;
    }
    let Some(target) = r
        .failure
        .as_ref()
        .and_then(|f| target(log, turn, &f.code))
        .filter(|v| v.is_object())
    else {
        return false;
    };
    let owner = if topic == "cua.permission.check" {
        "agistack.cua"
    } else {
        "agistack.opensky"
    };
    let check = store.host.events_request_to(
        &store.principal,
        owner,
        topic,
        json!({
            "session_id":r.session_id,"permission":permission,"confirm":confirm,"target":target
        }),
    );
    tokio::time::timeout(std::time::Duration::from_secs(8), check)
        .await
        .is_ok_and(|reply| reply.is_ok_and(|value| value["ready"] == true))
}
