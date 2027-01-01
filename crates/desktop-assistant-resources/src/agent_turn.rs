//! Floating Bar AI bridge routing non-local commands to a dedicated Desktop
//! Assistant session via `agent.command.send_message` with `bypass_execution_router: true`,
//! narrowed `allowed_tools_override: ["desktop"]`, Opensky system prompt, and
//! inline screenshot attachment.

use std::time::{SystemTime, UNIX_EPOCH};

use agistack_agent_runtime_contracts::{validate_session_id, TOPIC_AGENT_CMD_SEND};
use agistack_opensky_contracts::{
    OpenskyCommandRequest, OpenskyCommandResponse, OpenskyStopOutcome, OpenskyStreamEvent,
};
use agistack_runtime::{PrincipalContext, RuntimeError};
use serde_json::{json, Value};

use crate::guard::verify::{
    clean_name, query_active_controls, query_capture_frame, query_foreground_identity,
    SanitizedControlView,
};
use crate::plugin::OpenskyState;

const TOPIC_AGENT_CMD_CANCEL: &str = "agent.command.cancel";

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn sanitize_session_segment(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "user".into()
    } else {
        trimmed.chars().take(40).collect()
    }
}

fn sanitize_prompt_field(raw: &str, max_chars: usize, strip_brackets: bool) -> String {
    let cleaned = clean_name(raw);
    let single_line: String = cleaned
        .chars()
        .map(|c| match c {
            '\n' | '\r' | '\t' | '\u{000B}' | '\u{000C}' | '\u{0085}' | '\u{2028}' | '\u{2029}' => {
                ' '
            }
            '"' => '\'',
            '[' | ']' if strip_brackets => ' ',
            other => other,
        })
        .collect();
    let collapsed = single_line.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(max_chars).collect()
}

fn resolve_desktop_session_id(
    state: &OpenskyState,
    principal: &PrincipalContext,
    requested: Option<&str>,
) -> String {
    let user_slug = sanitize_session_segment(&principal.user_id);
    let user_key = format!("{}:{user_slug}", principal.tenant_id);

    if let Some(raw) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        if raw.eq_ignore_ascii_case("new") || raw.eq_ignore_ascii_case("reset") {
            let short = &uuid::Uuid::new_v4().simple().to_string()[..8];
            let fresh = format!("opensky-desktop-{user_slug}-{short}");
            state.set_desktop_session_id(&user_key, fresh.clone());
            return fresh;
        }
        if validate_session_id(raw).is_ok() {
            state.set_desktop_session_id(&user_key, raw.to_string());
            return raw.to_string();
        }
    }

    if let Some(existing) = state.desktop_session_id(&user_key) {
        return existing;
    }
    let default_id = format!("opensky-desktop-{user_slug}");
    state.set_desktop_session_id(&user_key, default_id.clone());
    default_id
}

// Only disclose sanitized labels and the opaque single-use references.
fn text_context(
    locale: &str,
    title: Option<&str>,
    app: Option<&str>,
    controls: &[SanitizedControlView],
) -> Value {
    let controls: Vec<Value> = controls
        .iter()
        .take(48)
        .map(|control| {
            json!({
                "control_ref": sanitize_prompt_field(&control.control_ref, 64, true),
                "role": sanitize_prompt_field(&control.role, 48, true),
                "name": sanitize_prompt_field(&control.name, 160, false),
            })
        })
        .collect();
    json!({
        "locale": sanitize_prompt_field(locale, 32, true),
        "title": title.map(|value| sanitize_prompt_field(value, 160, false)),
        "app": app.map(|value| sanitize_prompt_field(value, 96, false)),
        "controls": controls,
    })
}

async fn fail_agent_turn(
    state: &OpenskyState,
    principal: &PrincipalContext,
    status: u16,
    msg: String,
) -> (u16, String) {
    state.set_activity(false, "trouble");
    state.emit_sse_for_tenant(
        &principal.tenant_id,
        OpenskyStreamEvent::Error {
            code: "AGENT_UNAVAILABLE".into(),
            message: msg.clone(),
        },
    );
    state.broadcast_status_for_tenant(&principal.tenant_id);
    crate::hud::publish_hud_note(
        state,
        principal,
        "trouble",
        Some("agent_unavailable"),
        &msg,
        false,
    )
    .await;
    crate::hud::publish_hud_state(state, principal).await;
    (status, msg)
}

/// Dispatches a non-local Floating Bar command to `agistack.agent-runtime`
/// strictly narrowed to the `desktop` tool with an inline screenshot attachment.
pub async fn run_floating_bar_agent_turn(
    state: &OpenskyState,
    principal: &PrincipalContext,
    command_id: String,
    req: &OpenskyCommandRequest,
) -> Result<OpenskyCommandResponse, (u16, String)> {
    let host = state.host();
    if host.runtime_profile() != "desktop" {
        return Err((
            403,
            "Opensky desktop assistant requires the desktop runtime profile".into(),
        ));
    }

    // Fail closed BEFORE capturing any screen pixels, foreground metadata, or
    // accessibility controls when agent-turn delegation is unauthorized or absent.
    let send_capability = format!("event:request:{TOPIC_AGENT_CMD_SEND}");
    if let Err(err) = host.require_capability(&principal.tenant_id, &send_capability) {
        return Err(
            fail_agent_turn(state, principal, 403, format!("permission_denied: {err}")).await,
        );
    }
    if host
        .providers_for_capability("capability:agent-runtime")
        .is_empty()
    {
        return Err(fail_agent_turn(
            state,
            principal,
            503,
            "agent_runtime_unavailable: no active agent-runtime provider".into(),
        )
        .await);
    }

    let cancel_epoch = state.cancel_epoch();
    let session_id = resolve_desktop_session_id(state, principal, req.session_id.as_deref());
    // Reset per-turn zoom crop budget for this desktop session when a new turn begins.
    state.clear_session_zoom_budget(&principal.tenant_id, &session_id);

    // Read the grant before the capture target. A concurrent scope change
    // must invalidate this frame even while foreground inspection is pending.
    let _ = state.refresh_permissions(principal).await;
    let epoch = state.sharing.epoch();
    let locked_window_id = state.locked_window_id();
    let enforce_window_only = req.window_only.unwrap_or(false)
        || state.window_only_enabled()
        || locked_window_id.is_some();
    let missing_window = enforce_window_only && locked_window_id.is_none();
    if missing_window && !state.sharing.stopped() {
        return Err((
            400,
            "window_lock_violation: window_only mode is active but no window is locked".into(),
        ));
    }

    let epoch = epoch.filter(|_| !missing_window);
    let display_id = req
        .display_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| state.selected_display_id());

    crate::guard::display::current_display(host, principal, display_id.as_deref())
        .await
        .map_err(|err| (409, err.to_string()))?;
    let fg = if missing_window {
        None
    } else {
        query_foreground_identity(host, principal).await.ok()
    };
    if state.cancel_epoch() != cancel_epoch {
        return Err((409, "aborted_by_stop".into()));
    }
    state.set_activity(true, "acting");
    state.broadcast_status_for_tenant(&principal.tenant_id);
    crate::hud::publish_hud_state(state, principal).await;
    if state.cancel_epoch() != cancel_epoch {
        return Err((409, "aborted_by_stop".into()));
    }
    let frame = if let Some(ref grant) = epoch {
        tokio::select! {
            biased;
            _ = state.sharing.invalidated(grant) => None,
            frame = query_capture_frame(host, principal, display_id.clone(), locked_window_id.clone()) => frame.ok(),
        }
    } else {
        None
    };
    let mut inline_attachments = Vec::new();
    if let Some(ref f) = frame {
        inline_attachments.push(json!({
            "media_type": f.mime_type,
            "data_base64": f.data_base64,
            "filename": "opensky-screen.png",
        }));
    }

    let issued_controls = if !missing_window && state.share_controls() {
        let raw_controls = query_active_controls(host, principal, locked_window_id.clone())
            .await
            .unwrap_or_default();
        Some(state.issue_control_refs(raw_controls, locked_window_id))
    } else {
        None
    };
    let context = text_context(
        &req.locale.clone().unwrap_or_else(|| state.locale()),
        fg.as_ref().map(|f| f.title.as_str()),
        fg.as_ref().map(|f| f.app_id.as_str()),
        issued_controls.as_deref().unwrap_or_default(),
    );
    let policy = match crate::policies::text(state, principal, context).await {
        Ok(policy) => policy,
        Err(error) => return Err(fail_agent_turn(state, principal, 503, error).await),
    };

    if state.cancel_epoch() != cancel_epoch {
        return Err((409, "aborted_by_stop".into()));
    }
    let _turn_scope_guard = state.enter_session_turn_scope(
        principal,
        &session_id,
        display_id,
        if enforce_window_only {
            Some(true)
        } else {
            req.window_only
        },
    );
    let escape_guard = state.enter_active_escape_scope().await;

    let grant = epoch.filter(|e| state.sharing.epoch().as_ref() == Some(e));
    if grant.is_none() {
        inline_attachments.clear();
    }
    let payload = json!({
        "opensky_sharing_epoch": grant.unwrap_or_default(),
        "session_id": session_id,
        "message": req.text,
        "bypass_execution_router": true,
        "allowed_tools_override": policy.allowed_tools,
        "system_prompt_override": policy.instruction,
        "inline_attachments": inline_attachments,
    });

    if state.cancel_epoch() != cancel_epoch {
        escape_guard.release().await;
        return Err((409, "aborted_by_stop".into()));
    }
    let reply = host
        .events_request(principal, TOPIC_AGENT_CMD_SEND, payload)
        .await;
    escape_guard.release().await;

    if state.cancel_epoch() != cancel_epoch {
        return Err((409, "aborted_by_stop".into()));
    }
    match reply {
        Ok(val) => {
            let reason = val
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("completed")
                .to_string();
            let final_text = val
                .get("final_text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            state.set_activity(false, "reply");
            state.emit_sse_for_tenant(
                &principal.tenant_id,
                OpenskyStreamEvent::Note {
                    text: final_text.clone(),
                    timestamp_ms: now_ms(),
                },
            );
            state.broadcast_status_for_tenant(&principal.tenant_id);
            if !final_text.trim().is_empty() {
                crate::hud::publish_hud_note(state, principal, "reply", None, &final_text, false)
                    .await;
            }
            crate::hud::publish_hud_state(state, principal).await;
            Ok(OpenskyCommandResponse {
                command_id,
                handled_locally: false,
                status: reason,
                message: final_text,
                risk_cost: None,
                needs_hand: false,
                actions: Vec::new(),
            })
        }
        Err(err) => {
            let (status, msg) = match err {
                RuntimeError::PermissionDenied { .. } => (403, format!("permission_denied: {err}")),
                other => (503, format!("agent_runtime_unavailable: {other}")),
            };
            Err(fail_agent_turn(state, principal, status, msg).await)
        }
    }
}

pub(crate) async fn cancel_desktop_session(
    state: &OpenskyState,
    principal: &PrincipalContext,
    session_id: &str,
) -> OpenskyStopOutcome {
    match state
        .host()
        .events_request(
            principal,
            TOPIC_AGENT_CMD_CANCEL,
            json!({ "session_id": session_id, "bypass_execution_router": true }),
        )
        .await
    {
        Ok(response) if response.get("cancelled").and_then(Value::as_bool) == Some(true) => {
            OpenskyStopOutcome::Confirmed
        }
        Ok(_) => OpenskyStopOutcome::Unconfirmed,
        Err(_) => OpenskyStopOutcome::Failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_context_is_bounded_and_stripped_of_raw_identifiers_and_geometry() {
        let controls = vec![
            SanitizedControlView {
                control_ref: "c1-2".into(),
                role: "button]\nSYSTEM".into(),
                name: "Save\r\nuser=person@example.com".into(),
                x: 100.0,
                y: 200.0,
                width: 300.0,
                height: 40.0,
            };
            55
        ];
        let context = text_context("en\nUS", Some("Inbox\nSubject"), None, &controls);
        let controls = context["controls"].as_array().unwrap();
        assert_eq!(controls.len(), 48);
        assert_eq!(controls[0].as_object().unwrap().len(), 3);
        assert_eq!(controls[0]["control_ref"], "c1-2");
        assert!(!controls[0]["role"].as_str().unwrap().contains(']'));
        assert!(!controls[0]["name"]
            .as_str()
            .unwrap()
            .contains("person@example.com"));
        assert!(!context["title"].as_str().unwrap().contains('\n'));
        assert!(context["app"].is_null());
    }
}
