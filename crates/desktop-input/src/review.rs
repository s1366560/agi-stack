//! Inline decisions are separate from cua.permission.check. Only an authenticated
//! desktop owner, through a bound Agent Runtime receipt, may call this endpoint.
use super::*;
use agistack_adapters_cua::{
    is_forbidden_app_target, valid_application_id, CuaAccess, CuaAccessOutcome, CuaConsentChoice,
};
use agistack_contracts::recovery::{
    DesktopReview, DesktopReviewState as State, DesktopScope, DesktopSystemPermission,
};
use agistack_cua_contracts::{CuaPermissionStatus, CuaSystemPermission};

const TOPIC: &str = "cua.permission.review";

fn stale() -> RuntimeError {
    RuntimeError::Other("STALE_OPERATION".into())
}

pub(super) fn register(host: &ScopedHostApi, engine: Arc<DshCuaEngine>) -> RuntimeResult<()> {
    if host.runtime_profile() != "desktop"
        || !host
            .manifest()
            .events
            .handles
            .iter()
            .any(|e| e.topic == TOPIC)
    {
        return Ok(());
    }
    let api = host.clone();
    host.events_handle(
        TOPIC,
        Arc::new(move |env| {
            let api = api.clone();
            let eng = engine.clone();
            Box::pin(async move {
                if env.source_plugin != AGENT_RUNTIME_PLUGIN_ID
                    || env.caller_auth_method != "local_ipc"
                    || !api.is_current()
                {
                    return Err(stale());
                }
                api.check_principal_permission(&env.to_principal(), "agistack.cua:manage")?;
                let review = review(&api, &eng, &env).await?;
                serde_json::to_value(review).map_err(|_| stale())
            })
        }),
    )
}

fn scope(eng: &DshCuaEngine, sid: &str, id: &str) -> Option<DesktopScope> {
    [CuaAccess::Control, CuaAccess::View]
        .into_iter()
        .find(|a| {
            eng.permissions
                .check_access_for(sid, id, &Default::default(), *a)
                == CuaAccessOutcome::Allowed
        })
        .map(|a| {
            if a == CuaAccess::Control {
                DesktopScope::Control
            } else {
                DesktopScope::View
            }
        })
}

async fn review(
    api: &ScopedHostApi,
    eng: &DshCuaEngine,
    env: &EventEnvelope,
) -> RuntimeResult<DesktopReview> {
    let p = &env.payload;
    let target = &p["target"];
    let sid = p["session_id"].as_str().ok_or_else(stale)?;
    validate_session_id(sid).map_err(|_| stale())?;
    let action = p["action"].as_str().ok_or_else(stale)?;
    let permission = p["permission"].as_str().ok_or_else(stale)?;
    let app = permission == "application";
    let id = target[if app { "consent_app" } else { "app" }]
        .as_str()
        .filter(|id| valid_application_id(id) && !is_forbidden_app_target(id))
        .ok_or_else(stale)?;
    let actor = (env.tenant_id.clone(), env.user_id.clone());
    let control = eng.control_status(&actor);
    let revision = eng.permissions.revision();
    let combined = format!("{}:{}", control.revision, revision);
    // Offline reductions still require the same store revision, even when a
    // previously declined card also carried a signature-bound offer.
    let presented = p["revision"].as_str().unwrap_or_default();
    let current = match action {
        "preview" => true,
        "allow" => app, // verified against the live descriptor below
        "downgrade" | "revoke" => app && presented.split('|').next() == Some(combined.as_str()),
        "request_system" => !app && presented == combined,
        _ => false,
    };
    if !current {
        return Err(stale());
    }
    let mut out = DesktopReview {
        launch_if_needed: (app && target["launch_if_needed"] == true).then_some(true),
        system_permission: None,
        application_id: id.to_owned(),
        application_name: id.to_owned(),
        access: DesktopScope::View,
        granted: scope(eng, sid, id),
        revision: combined,
        state: State::Unavailable,
    };
    let active = || {
        api.is_current()
            && eng.device.native_ticket().is_some()
            && !eng.device.interactive_paused()
            && eng.control_status(&actor).revision == control.revision
    };
    if !active() && !matches!(action, "revoke" | "downgrade") {
        if action != "preview" {
            return Err(stale());
        }
        out.state = State::Paused;
        return Ok(out);
    }
    if !app {
        if !DshCuaEngine::has_permission_target(target) || out.granted.is_none() {
            return Err(stale());
        }
        let kind = match permission {
            "accessibility" => CuaSystemPermission::Accessibility,
            "screen_recording" => CuaSystemPermission::ScreenRecording,
            _ => return Err(stale()),
        };
        let sys = eng.system_status().await.map_err(|_| stale())?;
        if sys.platform != "darwin" || !sys.helper_available || sys.desktop_locked.is_none() {
            return Err(stale());
        }
        let kind = if sys.accessibility != CuaPermissionStatus::Granted {
            CuaSystemPermission::Accessibility
        } else {
            kind
        };
        out.system_permission = Some(match kind {
            CuaSystemPermission::Accessibility => DesktopSystemPermission::Accessibility,
            CuaSystemPermission::ScreenRecording => DesktopSystemPermission::ScreenRecording,
        });
        let ready = sys.accessibility == CuaPermissionStatus::Granted
            && (kind != CuaSystemPermission::ScreenRecording
                || sys.screen_recording == CuaPermissionStatus::Granted);
        out.state = if sys.desktop_locked != Some(false) {
            State::Paused
        } else if ready {
            State::Allowed
        } else {
            State::System
        };
        match action {
            "preview" => (),
            "request_system" if out.state == State::System && active() => {
                // Target the one required pane, never grant through the agent.
                let status = if kind == CuaSystemPermission::Accessibility {
                    sys.accessibility
                } else {
                    sys.screen_recording
                };
                if matches!(
                    status,
                    CuaPermissionStatus::NotDetermined | CuaPermissionStatus::Unknown
                ) {
                    eng.request_permission(kind, "en")
                        .await
                        .map_err(|_| stale())?;
                } else {
                    eng.open_settings(kind, "en").await.map_err(|_| stale())?;
                }
            }
            _ => return Err(stale()),
        }
        return Ok(out);
    }
    // Old targets with no bound level cannot become new one-click grants.
    let access = match target["access"].as_str() {
        Some("view") => CuaAccess::View,
        Some("control") => CuaAccess::Control,
        _ => return Err(stale()),
    };
    out.access = if access == CuaAccess::Control {
        DesktopScope::Control
    } else {
        DesktopScope::View
    };
    if eng
        .permissions
        .check_access_for(sid, id, &Default::default(), access)
        == CuaAccessOutcome::Denied
    {
        if action != "preview" {
            return Err(stale());
        }
        out.state = State::Declined;
        return Ok(out);
    }
    if action == "revoke" && out.granted.is_some() {
        let saved = eng.revoke_app_decision(id, Some(&revision)).await;
        out.granted = None;
        out.state = saved_state(saved, State::Revoked)?;
    } else if action == "downgrade" && out.granted == Some(DesktopScope::Control) {
        // Reducing an existing decision must work offline. Reuse the stored
        // identity even if a different build now owns the same identifier.
        let saved = eng
            .save_app_decision(
                sid,
                &agistack_adapters_cua::CuaAppDescriptor {
                    id: id.into(),
                    app_name: id.into(),
                    executable_path: None,
                    icon_target: None,
                    attributes: Default::default(),
                },
                CuaConsentChoice::AlwaysView,
                Some(&revision),
            )
            .await;
        out.granted = Some(DesktopScope::View);
        out.state = saved_state(saved, State::Allowed)?;
    } else {
        let descriptor = match eng.recheck_consent_app(sid, target).await {
            Ok(d) if d.id == id && !is_forbidden_app_target(&d.app_name) => d,
            _ if action == "preview" => return Ok(out),
            _ => return Err(stale()),
        };
        out.application_name.clone_from(&descriptor.app_name);
        // Recompute on the click, so a replaced application cannot inherit a
        // decision made on a card that displayed another signed identity.
        let identity = json!([
            sid,
            &out.revision,
            target,
            &descriptor.attributes,
            &descriptor.app_name
        ]);
        let digest = agistack_core::tool_permission::permission_input_digest(&identity.to_string())
            .map_err(|_| stale())?;
        let offered = format!("{}|{digest}", out.revision);
        if action == "allow" && p["revision"] != offered {
            return Err(stale());
        }
        let sufficient = eng
            .permissions
            .check_access_for(sid, id, &descriptor.attributes, access)
            == CuaAccessOutcome::Allowed;
        match action {
            "preview" => {
                out.state = if sufficient {
                    State::Allowed
                } else if target["revision"] == revision {
                    out.revision = offered;
                    State::Request
                } else {
                    State::Paused
                };
            }
            "allow" if active() && !sufficient && target["revision"] == revision => {
                if target.get("app").is_some() && !eng.recheck_target(sid, target).await {
                    return Err(stale());
                }
                let choice = if access == CuaAccess::Control {
                    CuaConsentChoice::AlwaysAllow
                } else {
                    CuaConsentChoice::AlwaysView
                };
                if !active() {
                    return Err(stale());
                }
                let saved = eng
                    .save_app_decision(sid, &descriptor, choice, Some(&revision))
                    .await;
                out.state = saved_state(saved, State::Allowed)?;
                out.granted = Some(out.access);
            }
            _ => return Err(stale()),
        }
    }
    if action != "preview" {
        out.revision = format!("{}:{}", control.revision, eng.permissions.revision());
    }
    Ok(out)
}

fn saved_state(
    result: Result<(), agistack_adapters_cua::DshCuaError>,
    state: State,
) -> RuntimeResult<State> {
    match result {
        Ok(()) => Ok(state),
        Err(err) if err.code == "CUA_INPUT_CLEANUP_UNCONFIRMED" => Ok(State::CleanupRequired),
        Err(_) => Err(stale()),
    }
}
