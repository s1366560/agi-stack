//! Generic HUD state, transcript, audio-level, assistant-note publication and
//! upstream `desktop.surface.{voice_control,prompt_submitted}` event handlers
//! for `agistack.opensky` (`in-host` only).

use std::sync::Arc;

use agistack_opensky_contracts::{OpenskyCommandRequest, OpenskyVoiceActionRequest};
use agistack_plugin_sdk::native::PrincipalContext;
use agistack_runtime::{
    DesktopInspectRequest, DesktopSurfaceRequest, MAX_DESKTOP_HUD_TRANSCRIPT_CHARS,
};
use serde_json::Value;

use crate::commands::execute_command;
use crate::plugin::OpenskyState;
use crate::policy::parse_protocol_command;

/// Maps an internal Opensky mode string onto the closed HUD mode set accepted
/// by `DesktopControlPort` (`idle|listening|acting|reviewing|learning|reply|trouble|standby`).
pub(crate) fn normalize_hud_mode(mode: &str) -> &'static str {
    match mode.trim() {
        "listening" => "listening",
        "acting" => "acting",
        "reviewing" => "reviewing",
        "learning" => "learning",
        "reply" => "reply",
        "trouble" => "trouble",
        "standby" => "standby",
        _ => "idle",
    }
}

/// Maps a normalized HUD mode and mute flag to a concise default status label.
pub(crate) fn status_label_for_mode(mode: &str, voice_muted: bool) -> Option<String> {
    let label = match normalize_hud_mode(mode) {
        "listening" if voice_muted => "Muted",
        "listening" => "Listening",
        "acting" => "Working",
        "reviewing" => "Approval required",
        "learning" => "Learning",
        "trouble" => "Attention needed",
        "standby" => "Standby",
        _ => "Ready",
    };
    Some(label.to_string())
}

/// Truncates transcript text cleanly on a Unicode scalar boundary to satisfy
/// `MAX_DESKTOP_HUD_TRANSCRIPT_CHARS` (512 chars).
pub(crate) fn truncate_hud_transcript(text: &str) -> String {
    text.chars()
        .take(MAX_DESKTOP_HUD_TRANSCRIPT_CHARS)
        .collect()
}

/// Sanitizes an RMS energy reading into a finite `[0.0, 1.0]` scalar.
pub(crate) fn sanitize_hud_rms(rms: f32) -> f32 {
    if rms.is_finite() {
        rms.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn can_publish_hud(state: &OpenskyState) -> bool {
    state.host().is_current() && state.host().runtime_profile() == "desktop"
}

/// Publishes the current Opensky runtime snapshot to the generic desktop HUD surface.
pub(crate) async fn publish_hud_state(state: &OpenskyState, principal: &PrincipalContext) {
    publish_hud_state_with_mute(state, principal, None).await;
}

/// Publishes the current Opensky runtime snapshot with an optional effective-mute
/// override (e.g., when Host's hard approval consent mute lock holds `muted: true`).
pub(crate) async fn publish_hud_state_with_mute(
    state: &OpenskyState,
    principal: &PrincipalContext,
    voice_muted_override: Option<bool>,
) {
    if !can_publish_hud(state) {
        return;
    }
    let req = state.build_hud_state_request_with_mute(&principal.tenant_id, voice_muted_override);
    let _ = state.host().desktop_surface_call(principal, req).await;
}

/// Schedules an asynchronous HUD state snapshot publish on the active Tokio runtime.
pub(crate) fn spawn_publish_hud_state(state: &Arc<OpenskyState>) {
    if !can_publish_hud(state) {
        return;
    }
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let st = Arc::clone(state);
        handle.spawn(async move {
            publish_hud_state(&st, &PrincipalContext::local_desktop()).await;
        });
    }
}

/// Publishes a live partial/final transcript update or transcript clear with a
/// strictly monotonic sequence number and safe Unicode truncation (`<= 512` chars).
pub(crate) async fn publish_hud_transcript(
    state: &OpenskyState,
    principal: &PrincipalContext,
    speaker: &str,
    text: &str,
    is_final: bool,
    clear: bool,
) {
    if !can_publish_hud(state) {
        return;
    }
    let normalized_speaker = if speaker == "assistant" {
        "assistant"
    } else {
        "user"
    };
    let bounded_text = if clear {
        String::new()
    } else {
        truncate_hud_transcript(text)
    };
    let seq = state.next_hud_transcript_seq();
    let _ = state
        .host()
        .desktop_surface_call(
            principal,
            DesktopSurfaceRequest::PublishHudTranscript {
                seq,
                speaker: normalized_speaker.into(),
                text: bounded_text,
                is_final,
                clear,
            },
        )
        .await;
}

/// Publishes a finite, clamped RMS audio level update for the Pill waveform.
pub(crate) async fn publish_hud_audio_level(
    state: &OpenskyState,
    principal: &PrincipalContext,
    rms: f32,
    muted: bool,
) {
    if !can_publish_hud(state) {
        return;
    }
    let _ = state
        .host()
        .desktop_surface_call(
            principal,
            DesktopSurfaceRequest::PublishHudAudioLevel {
                rms: sanitize_hud_rms(rms),
                muted,
            },
        )
        .await;
}

/// Publishes a concise assistant reply, action confirmation, or trouble toast to the HUD.
pub(crate) async fn publish_hud_note(
    state: &OpenskyState,
    principal: &PrincipalContext,
    kind: &str,
    code: Option<&str>,
    message: &str,
    needs_hand: bool,
) {
    if !can_publish_hud(state) {
        return;
    }
    let normalized_kind = match kind {
        "reply" => "reply",
        "action" => "action",
        _ => "trouble",
    };
    let _ = state
        .host()
        .desktop_surface_call(
            principal,
            DesktopSurfaceRequest::PublishHudNote {
                kind: normalized_kind.into(),
                code: code.map(str::to_owned),
                message: message.to_string(),
                needs_hand,
            },
        )
        .await;
}

fn spawn_voice_start_from_surface(state: &Arc<OpenskyState>, principal: PrincipalContext) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let fence = state.voice().capture_start_fence(state);
    let st = Arc::clone(state);
    handle.spawn(async move {
        if !can_publish_hud(&st) {
            return;
        }
        let req = OpenskyVoiceActionRequest {
            action: "start".into(),
            ..Default::default()
        };
        if let Err((status, msg)) = st
            .voice()
            .start_with_fence(&st, &principal, req, Some(fence))
            .await
        {
            if crate::voice::is_voice_startup_cancelled(status, &msg) {
                return;
            }
            if msg == "DESKTOP_PERMISSION_REQUIRED:microphone" {
                request_mic_from_surface(&st, &principal).await;
                return;
            }
            publish_hud_note(
                &st,
                &principal,
                "trouble",
                Some("voice_start_failed"),
                &msg,
                false,
            )
            .await;
            publish_hud_state(&st, &principal).await;
        }
    });
}

/// Only a physical Mic click reaches this path. The OS request never
/// acquires audio. The next explicit click revalidates the session and model.
async fn request_mic_from_surface(state: &OpenskyState, principal: &PrincipalContext) {
    let api = state.host();
    let locale = state.locale();
    let chinese = locale.starts_with("zh");
    let mut prompted = false;
    if api.is_current()
        && api
            .check_principal_permission(principal, crate::routes::PERM_MANAGE)
            .is_ok()
        && api
            .require_capability(&principal.tenant_id, "desktop:audio")
            .is_ok()
    {
        prompted = api
            .desktop_inspect_call(
                principal,
                DesktopInspectRequest::RequestPermission {
                    permission: "microphone".into(),
                },
            )
            .await
            .is_ok_and(|r| r.ok && r.data["requested"] == true);
    }
    let note = match (prompted, chinese) {
        (true, true) => "允许麦克风后，点语音继续。",
        (true, false) => "Allow microphone access, then press Mic again.",
        (false, true) => "请在系统隐私设置中为 AGI Stack 允许麦克风。",
        (false, false) => "Allow microphone access for AGI Stack in privacy settings.",
    };
    publish_hud_note(
        state,
        principal,
        "trouble",
        Some("microphone_required"),
        note,
        false,
    )
    .await;
}

/// Handles upstream `desktop.surface.voice_control` events from the surface companion.
pub(crate) async fn handle_voice_control_event(state: &Arc<OpenskyState>, payload: &Value) {
    let Some(action) = payload.get("action").and_then(Value::as_str) else {
        return;
    };
    let principal = PrincipalContext::local_desktop();
    match action {
        "stop_sharing" | "start_sharing" => {
            if let Err(e) = state
                .set_sharing(&principal, action == "start_sharing")
                .await
            {
                publish_hud_note(state, &principal, "trouble", Some("sharing"), &e, false).await;
            }
        }
        "start" => {
            spawn_voice_start_from_surface(state, principal);
        }
        "stop" => {
            let _ = state
                .voice()
                .stop_for_tenant(state, &principal.tenant_id)
                .await;
            publish_hud_state(state, &principal).await;
        }
        "toggle" => {
            if state.voice().is_active_for_tenant(&principal.tenant_id) {
                let _ = state
                    .voice()
                    .stop_for_tenant(state, &principal.tenant_id)
                    .await;
                publish_hud_state(state, &principal).await;
            } else {
                spawn_voice_start_from_surface(state, principal);
            }
        }
        "interrupt" => {
            let _ = state
                .voice()
                .interrupt_for_tenant(state, &principal.tenant_id)
                .await;
        }
        "mute" => {
            let _ = state
                .voice()
                .set_muted_for_tenant(state, &principal, true)
                .await;
        }
        "unmute" => {
            let _ = state
                .voice()
                .set_muted_for_tenant(state, &principal, false)
                .await;
        }
        _ => {}
    }
}

/// Dispatches an upstream `desktop.surface.prompt_submitted` event on a background
/// task so long-running turns or approval prompts never block the Host event bridge.
pub(crate) fn spawn_prompt_submitted_event(state: &Arc<OpenskyState>, payload: &Value) {
    let Some(text) = payload
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    else {
        return;
    };
    let reset_session = payload
        .get("reset_session")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let submitted_cancel_epoch = state.cancel_epoch();
    let st = Arc::clone(state);
    handle.spawn(async move {
        if !can_publish_hud(&st) || st.cancel_epoch() != submitted_cancel_epoch {
            return;
        }
        let principal = PrincipalContext::local_desktop();
        let is_local = parse_protocol_command(&text).is_some();
        let req = OpenskyCommandRequest {
            text,
            locale: None,
            source: Some("surface_companion".into()),
            session_id: reset_session.then(|| "reset".to_string()),
            display_id: None,
            window_only: None,
        };
        match execute_command(&st, &principal, req).await {
            Ok(resp) => {
                if st.cancel_epoch() != submitted_cancel_epoch {
                    return;
                }
                if is_local && resp.status != "stopped" {
                    if !resp.message.trim().is_empty() {
                        publish_hud_note(
                            &st,
                            &principal,
                            "action",
                            None,
                            &resp.message,
                            resp.needs_hand,
                        )
                        .await;
                    }
                    publish_hud_state(&st, &principal).await;
                }
            }
            Err((status, msg)) => {
                if st.cancel_epoch() != submitted_cancel_epoch {
                    return;
                }
                if is_local || status == 400 {
                    let code = format!("command_error_{status}");
                    publish_hud_note(&st, &principal, "trouble", Some(&code), &msg, false).await;
                    publish_hud_state(&st, &principal).await;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_hud_transcript_respects_unicode_char_boundary() {
        let short = "hello world";
        assert_eq!(truncate_hud_transcript(short), short);

        let exact = "\u{6d4b}".repeat(MAX_DESKTOP_HUD_TRANSCRIPT_CHARS);
        assert_eq!(truncate_hud_transcript(&exact), exact);

        let over = format!(
            "{}EXTRA",
            "\u{6d4b}".repeat(MAX_DESKTOP_HUD_TRANSCRIPT_CHARS)
        );
        let truncated = truncate_hud_transcript(&over);
        assert_eq!(truncated.chars().count(), MAX_DESKTOP_HUD_TRANSCRIPT_CHARS);
        assert_eq!(truncated, exact);
    }

    #[test]
    fn normalize_hud_mode_and_rms_sanitize_inputs() {
        assert_eq!(normalize_hud_mode("ready"), "idle");
        assert_eq!(normalize_hud_mode("unknown"), "idle");
        assert_eq!(normalize_hud_mode("listening"), "listening");
        assert_eq!(normalize_hud_mode("acting"), "acting");

        assert_eq!(sanitize_hud_rms(f32::NAN), 0.0);
        assert_eq!(sanitize_hud_rms(f32::INFINITY), 0.0);
        assert_eq!(sanitize_hud_rms(-0.4), 0.0);
        assert_eq!(sanitize_hud_rms(1.8), 1.0);
        assert!((sanitize_hud_rms(0.42) - 0.42).abs() < f32::EPSILON);
    }
}
