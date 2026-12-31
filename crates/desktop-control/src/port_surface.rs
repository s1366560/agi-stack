//! Generic desktop surface request validation and RPC mapping for [`DesktopControlPort`].
//!
//! Strictly plugin-agnostic: validates bounded HUD telemetry and closed-set
//! click-through overlay batches fail-closed before forwarding to the attached
//! surface bridge.

use agistack_runtime::{
    DesktopOverlayBadge, DesktopOverlayPrimitive, DesktopSurfaceRequest,
    MAX_DESKTOP_HUD_TRANSCRIPT_CHARS, MAX_DESKTOP_OVERLAY_BADGES, MAX_DESKTOP_OVERLAY_PRIMITIVES,
};
use serde_json::{json, Value};

use crate::port::DesktopControlPort;

fn is_valid_hud_mode(mode: &str) -> bool {
    matches!(
        mode,
        "idle"
            | "listening"
            | "acting"
            | "reviewing"
            | "learning"
            | "reply"
            | "trouble"
            | "standby"
    )
}

fn is_valid_transcript_speaker(speaker: &str) -> bool {
    matches!(speaker, "user" | "assistant")
}

fn is_valid_hud_note_kind(kind: &str) -> bool {
    matches!(kind, "reply" | "action" | "trouble")
}

fn validate_finite_point(label: &str, x: f64, y: f64) -> Result<(), String> {
    if !x.is_finite() || !y.is_finite() {
        return Err(format!(
            "invalid_overlay_primitive: {label} coordinates must be finite"
        ));
    }
    Ok(())
}

fn validate_overlay_badge(badge: &DesktopOverlayBadge) -> Result<(), String> {
    validate_finite_point("badge", badge.x, badge.y)?;
    if !badge.width.is_finite()
        || !badge.height.is_finite()
        || badge.width < 0.0
        || badge.height < 0.0
    {
        return Err(
            "invalid_overlay_primitive: badge width and height must be finite and non-negative"
                .into(),
        );
    }
    Ok(())
}

fn validate_overlay_batch(primitives: &[DesktopOverlayPrimitive]) -> Result<(), String> {
    if primitives.is_empty() {
        return Err("overlay_batch_empty: primitives must not be empty".into());
    }
    if primitives.len() > MAX_DESKTOP_OVERLAY_PRIMITIVES {
        return Err(format!(
            "overlay_batch_too_large: primitives count {} exceeds maximum {MAX_DESKTOP_OVERLAY_PRIMITIVES}",
            primitives.len()
        ));
    }

    let mut total_badges: usize = 0;
    for primitive in primitives {
        match primitive {
            DesktopOverlayPrimitive::Pointer { x, y, .. } => {
                validate_finite_point("pointer", *x, *y)?;
            }
            DesktopOverlayPrimitive::Tap { x, y, .. } => {
                validate_finite_point("tap", *x, *y)?;
            }
            DesktopOverlayPrimitive::Badges { items, .. } => {
                if items.is_empty() {
                    return Err("invalid_overlay_primitive: badges items must not be empty".into());
                }
                total_badges = total_badges.saturating_add(items.len());
                if total_badges > MAX_DESKTOP_OVERLAY_BADGES {
                    return Err(format!(
                        "overlay_batch_badges_limit_exceeded: badges count {total_badges} exceeds maximum {MAX_DESKTOP_OVERLAY_BADGES}"
                    ));
                }
                for badge in items {
                    validate_overlay_badge(badge)?;
                }
            }
            DesktopOverlayPrimitive::Label { x, y, text, .. } => {
                validate_finite_point("label", *x, *y)?;
                if text.trim().is_empty() {
                    return Err("invalid_overlay_primitive: label text must not be empty".into());
                }
            }
            DesktopOverlayPrimitive::Box {
                x,
                y,
                width,
                height,
                ..
            } => {
                validate_finite_point("box", *x, *y)?;
                if !width.is_finite() || !height.is_finite() || *width <= 0.0 || *height <= 0.0 {
                    return Err(
                        "invalid_overlay_primitive: box width and height must be finite and positive"
                            .into(),
                    );
                }
            }
            DesktopOverlayPrimitive::Line { x1, y1, x2, y2, .. } => {
                validate_finite_point("line start", *x1, *y1)?;
                validate_finite_point("line end", *x2, *y2)?;
            }
            DesktopOverlayPrimitive::Clear { .. } => {}
        }
    }
    Ok(())
}

impl DesktopControlPort {
    pub(crate) fn map_surface_request(
        request: DesktopSurfaceRequest,
    ) -> Result<(&'static str, Value), String> {
        let mapped = match request {
            DesktopSurfaceRequest::BindHotkeys { bindings } => {
                ("surface.bind_hotkeys", json!({ "bindings": bindings }))
            }
            DesktopSurfaceRequest::UnbindHotkeys { ids } => {
                ("surface.unbind_hotkeys", json!({ "ids": ids }))
            }
            DesktopSurfaceRequest::OpenFloatingBar {
                route,
                width,
                height,
                payload,
            } => (
                "surface.open_floating_bar",
                json!({
                    "route": route,
                    "width": width,
                    "height": height,
                    "payload": payload,
                }),
            ),
            DesktopSurfaceRequest::CloseFloatingBar => ("surface.close_floating_bar", json!({})),
            DesktopSurfaceRequest::ResizeFloatingBar { width, height } => (
                "surface.resize_floating_bar",
                json!({ "width": width, "height": height }),
            ),
            DesktopSurfaceRequest::OverlayMark {
                mark_id,
                x,
                y,
                width,
                height,
                label,
                duration_ms,
            } => (
                "surface.overlay_mark",
                json!({
                    "mark_id": mark_id,
                    "x": x,
                    "y": y,
                    "width": width,
                    "height": height,
                    "label": label,
                    "duration_ms": duration_ms,
                }),
            ),
            DesktopSurfaceRequest::OverlayClear { mark_id } => {
                ("surface.overlay_clear", json!({ "mark_id": mark_id }))
            }
            DesktopSurfaceRequest::SetTrayStatus { status, tooltip } => (
                "surface.set_tray_status",
                json!({ "status": status, "tooltip": tooltip }),
            ),
            DesktopSurfaceRequest::SetLoginItem { enabled } => {
                ("surface.set_login_item", json!({ "enabled": enabled }))
            }
            DesktopSurfaceRequest::QueryState => ("surface.query_state", json!({})),
            DesktopSurfaceRequest::PublishHudState {
                mode,
                voice_active,
                voice_muted,
                sharing,
                realtime_available,
                model_available,
                window_locked,
                locked_window_title,
                locale,
                hotkey,
                show_overlay_marks,
                status_label,
            } => {
                if !is_valid_hud_mode(&mode) {
                    return Err(format!("invalid_hud_mode: unsupported HUD mode '{mode}'"));
                }
                if locale.trim().is_empty() {
                    return Err("invalid_hud_locale: locale must not be empty".into());
                }
                (
                    "surface.publish_hud_state",
                    json!({
                        "mode": mode,
                        "voice_active": voice_active,
                        "voice_muted": voice_muted,
                        "sharing": sharing,
                        "realtime_available": realtime_available,
                        "model_available": model_available,
                        "window_locked": window_locked,
                        "locked_window_title": locked_window_title,
                        "locale": locale,
                        "hotkey": hotkey,
                        "show_overlay_marks": show_overlay_marks,
                        "status_label": status_label,
                    }),
                )
            }
            DesktopSurfaceRequest::PublishHudTranscript {
                seq,
                speaker,
                text,
                is_final,
                clear,
            } => {
                if !is_valid_transcript_speaker(&speaker) {
                    return Err(format!(
                        "invalid_hud_transcript_speaker: unsupported speaker '{speaker}' (expected 'user' or 'assistant')"
                    ));
                }
                let char_count = text.chars().count();
                if char_count > MAX_DESKTOP_HUD_TRANSCRIPT_CHARS {
                    return Err(format!(
                        "hud_transcript_too_long: transcript length {char_count} exceeds maximum {MAX_DESKTOP_HUD_TRANSCRIPT_CHARS} chars"
                    ));
                }
                (
                    "surface.publish_hud_transcript",
                    json!({
                        "seq": seq,
                        "speaker": speaker,
                        "text": text,
                        "is_final": is_final,
                        "clear": clear,
                    }),
                )
            }
            DesktopSurfaceRequest::PublishHudAudioLevel { rms, muted } => {
                if !rms.is_finite() {
                    return Err("invalid_hud_audio_level: rms must be finite".into());
                }
                let clamped_rms = rms.clamp(0.0, 1.0);
                (
                    "surface.publish_hud_audio_level",
                    json!({
                        "rms": clamped_rms,
                        "muted": muted,
                    }),
                )
            }
            DesktopSurfaceRequest::PublishHudNote {
                kind,
                code,
                message,
                needs_hand,
            } => {
                if !is_valid_hud_note_kind(&kind) {
                    return Err(format!(
                        "invalid_hud_note_kind: unsupported note kind '{kind}' (expected 'reply', 'action', or 'trouble')"
                    ));
                }
                (
                    "surface.publish_hud_note",
                    json!({
                        "kind": kind,
                        "code": code,
                        "message": message,
                        "needs_hand": needs_hand,
                    }),
                )
            }
            DesktopSurfaceRequest::OverlayBatch { primitives } => {
                validate_overlay_batch(&primitives)?;
                ("surface.overlay_batch", json!({ "primitives": primitives }))
            }
        };
        Ok(mapped)
    }
}
