//! Surface RPC JSON-to-[`HostToUiMessage`] translation helpers for
//! [`crate::NativeSurfaceTransport`].

use agistack_desktop_surface_protocol::{
    AssistantNoteKind, DisplayRect, HostToUiMessage, HudMode, OverlayPrimitive, SurfaceCommand,
    TranscriptSpeaker,
};
use agistack_runtime::DesktopLeaseScope;
use serde_json::{json, Value};

use crate::companion_supervisor::NativeSurfaceSupervisor;

pub(crate) fn dispatch_surface_method(
    supervisor: &NativeSurfaceSupervisor,
    method: &str,
    scope: Option<&DesktopLeaseScope>,
    params: Value,
) -> Result<Value, String> {
    if method == "surface.query_state" {
        return Ok(supervisor.query_state_json());
    }

    let scope_plugin = scope.map(|s| s.plugin_id.as_str());
    let generation = scope.map(|s| s.generation).unwrap_or(0);

    match method {
        "surface.publish_hud_state" => {
            let mode =
                parse_hud_mode(params.get("mode").and_then(Value::as_str).unwrap_or("idle"))?;
            supervisor.apply_hud_state(scope_plugin, generation, mode, &params)?;
            Ok(json!({ "ok": true }))
        }
        "surface.publish_hud_transcript" => {
            let speaker = parse_speaker(
                params
                    .get("speaker")
                    .and_then(Value::as_str)
                    .unwrap_or("user"),
            )?;
            supervisor.send_for_plugin(
                scope_plugin,
                HostToUiMessage::VoiceTranscriptUpdate {
                    generation,
                    seq: params.get("seq").and_then(Value::as_u64).unwrap_or(0),
                    speaker,
                    text: params
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    is_final: params
                        .get("is_final")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    clear: params
                        .get("clear")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                },
            )?;
            Ok(json!({ "ok": true }))
        }
        "surface.publish_hud_audio_level" => {
            supervisor.send_for_plugin(
                scope_plugin,
                HostToUiMessage::VoiceLevelUpdate {
                    generation,
                    rms: params
                        .get("rms")
                        .and_then(Value::as_f64)
                        .map(|v| v as f32)
                        .unwrap_or(0.0),
                    muted: params
                        .get("muted")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                },
            )?;
            Ok(json!({ "ok": true }))
        }
        "surface.publish_hud_note" => {
            let kind = parse_note_kind(
                params
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("reply"),
            )?;
            supervisor.send_for_plugin(
                scope_plugin,
                HostToUiMessage::AssistantNoteUpdate {
                    generation,
                    kind,
                    code: params
                        .get("code")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    message: params
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    needs_hand: params
                        .get("needs_hand")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                },
            )?;
            Ok(json!({ "ok": true }))
        }
        "surface.overlay_batch" => {
            let primitives: Vec<OverlayPrimitive> = params
                .get("primitives")
                .cloned()
                .ok_or_else(|| "surface.overlay_batch missing primitives".to_string())
                .and_then(|v| {
                    serde_json::from_value(v)
                        .map_err(|e| format!("invalid surface.overlay_batch primitives: {e}"))
                })?;
            let display_bounds: Vec<DisplayRect> = params
                .get("display_bounds")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            supervisor.send_for_plugin(
                scope_plugin,
                HostToUiMessage::OverlayUpdate {
                    generation,
                    display_bounds,
                    primitives,
                },
            )?;
            Ok(json!({ "ok": true }))
        }
        "surface.overlay_mark" => {
            let id = params
                .get("mark_id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let x = params.get("x").and_then(Value::as_f64).unwrap_or(0.0);
            let y = params.get("y").and_then(Value::as_f64).unwrap_or(0.0);
            let label = params
                .get("label")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let duration_ms = params.get("duration_ms").and_then(Value::as_u64);
            let primitive = match (
                params.get("width").and_then(Value::as_f64),
                params.get("height").and_then(Value::as_f64),
            ) {
                (Some(width), Some(height)) if width > 0.0 && height > 0.0 => {
                    OverlayPrimitive::Box {
                        id,
                        x,
                        y,
                        width,
                        height,
                        label,
                        color: None,
                        duration_ms,
                    }
                }
                _ => OverlayPrimitive::Pointer {
                    id,
                    x,
                    y,
                    label,
                    color: None,
                    duration_ms,
                },
            };
            supervisor.send_for_plugin(
                scope_plugin,
                HostToUiMessage::OverlayUpdate {
                    generation,
                    display_bounds: Vec::new(),
                    primitives: vec![primitive],
                },
            )?;
            Ok(json!({ "ok": true }))
        }
        "surface.overlay_clear" => {
            let id = params
                .get("mark_id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            supervisor.send_for_plugin(
                scope_plugin,
                HostToUiMessage::OverlayUpdate {
                    generation,
                    display_bounds: Vec::new(),
                    primitives: vec![OverlayPrimitive::Clear { id }],
                },
            )?;
            Ok(json!({ "ok": true }))
        }
        "surface.open_floating_bar" => {
            let focus_input = params
                .get("payload")
                .and_then(|p| p.get("focus_input"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            supervisor.send_for_plugin(
                scope_plugin,
                HostToUiMessage::SurfaceCommand(SurfaceCommand::ShowPill { focus_input }),
            )?;
            Ok(json!({ "ok": true }))
        }
        "surface.close_floating_bar" => {
            supervisor.send_for_plugin(
                scope_plugin,
                HostToUiMessage::SurfaceCommand(SurfaceCommand::HidePill),
            )?;
            Ok(json!({ "ok": true }))
        }
        "surface.resize_floating_bar" => Ok(json!({ "ok": true })),
        "surface.set_tray_status" => {
            let status = params
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("idle")
                .to_owned();
            let tooltip = params
                .get("tooltip")
                .and_then(Value::as_str)
                .map(str::to_owned);
            supervisor.send_for_plugin(
                scope_plugin,
                HostToUiMessage::SurfaceCommand(SurfaceCommand::SetTrayStatus { status, tooltip }),
            )?;
            Ok(json!({ "ok": true }))
        }
        "surface.bind_hotkeys" => {
            let bindings = params
                .get("bindings")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut first_accel: Option<String> = None;
            for binding in bindings {
                let Some(accelerator) = binding
                    .get("accelerator")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                else {
                    continue;
                };
                if first_accel.is_none() {
                    first_accel = Some(accelerator.clone());
                }
                let hotkey_id = binding.get("id").and_then(Value::as_str).map(str::to_owned);
                supervisor.send_for_plugin(
                    scope_plugin,
                    HostToUiMessage::SurfaceCommand(SurfaceCommand::BindHotkey {
                        hotkey_id,
                        accelerator,
                    }),
                )?;
            }
            if let Some(accel) = first_accel {
                supervisor.remember_hotkey(scope_plugin, Some(accel));
            }
            Ok(json!({ "ok": true }))
        }
        "surface.unbind_hotkeys" => {
            supervisor.remember_hotkey(scope_plugin, None);
            supervisor.send_for_plugin(
                scope_plugin,
                HostToUiMessage::SurfaceCommand(SurfaceCommand::UnbindHotkey),
            )?;
            Ok(json!({ "ok": true }))
        }
        _ => Err(format!("unsupported surface method '{method}'")),
    }
}

fn parse_hud_mode(raw: &str) -> Result<HudMode, String> {
    match raw {
        "idle" => Ok(HudMode::Idle),
        "listening" => Ok(HudMode::Listening),
        "acting" => Ok(HudMode::Acting),
        "reviewing" => Ok(HudMode::Reviewing),
        "learning" => Ok(HudMode::Learning),
        "reply" => Ok(HudMode::Reply),
        "trouble" => Ok(HudMode::Trouble),
        "standby" => Ok(HudMode::Standby),
        other => Err(format!("invalid_hud_mode: unsupported HUD mode '{other}'")),
    }
}

fn parse_speaker(raw: &str) -> Result<TranscriptSpeaker, String> {
    match raw {
        "user" => Ok(TranscriptSpeaker::User),
        "assistant" => Ok(TranscriptSpeaker::Assistant),
        other => Err(format!(
            "invalid_hud_transcript_speaker: unsupported speaker '{other}'"
        )),
    }
}

fn parse_note_kind(raw: &str) -> Result<AssistantNoteKind, String> {
    match raw {
        "reply" => Ok(AssistantNoteKind::Reply),
        "action" => Ok(AssistantNoteKind::Action),
        "trouble" => Ok(AssistantNoteKind::Trouble),
        other => Err(format!(
            "invalid_hud_note_kind: unsupported note kind '{other}'"
        )),
    }
}
