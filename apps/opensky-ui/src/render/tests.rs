//! Renderer unit tests verifying Pill (Active + Standby), Quick Panel,
//! 64 batched Overlay Badges, and Approval Card (with 400 ms settle bar + PNG preview).

use std::time::{Duration, Instant};

use agistack_desktop_surface_protocol::{
    BootstrapConfig, DisplayRect, HostToUiMessage, HudMode, OverlayBadge, OverlayPrimitive,
    TranscriptSpeaker,
};
use tiny_skia::Pixmap;

use super::*;
use crate::i18n::strings_for;
use crate::state::UiState;

fn assert_rounded_pixmap(pixmap: &Pixmap, label: &str) {
    let w = pixmap.width();
    let h = pixmap.height();
    assert!(w > 0 && h > 0, "{label} must have positive dimensions");
    for (cx, cy) in [(0, 0), (w - 1, 0), (0, h - 1), (w - 1, h - 1)] {
        let alpha = pixmap.pixel(cx, cy).map_or(255, |p| p.alpha());
        assert_eq!(alpha, 0, "{label} corner ({cx}, {cy}) must have zero alpha");
    }
    let center_alpha = pixmap.pixel(w / 2, h / 2).map_or(0, |p| p.alpha());
    assert!(
        center_alpha > 0,
        "{label} center pixel must have non-zero alpha"
    );
}

#[test]
fn render_pill_panel_overlay_approval_produce_nonempty_premultiplied_rgba() {
    let mut ctx = RenderContext::new();
    let strings = strings_for("zh-CN");
    let now = Instant::now();
    let bootstrap = BootstrapConfig {
        protocol_version: 1,
        endpoint: "/tmp/test.sock".into(),
        nonce: "b".repeat(64),
        plugin_id: "agistack.opensky".into(),
        locale: "zh-CN".into(),
        initial_enabled: true,
    };
    let mut state = UiState::from_bootstrap(&bootstrap);
    let idle_pill = pill::render_pill(&mut ctx, &state, strings, 1.5);
    assert_rounded_pixmap(&idle_pill.pixmap, "idle pill");
    assert!(idle_pill.hits.mic_button.is_some());
    let idle_stop = idle_pill
        .hits
        .stop_button
        .expect("idle pill keeps emergency stop reachable");
    assert!(idle_pill.hits.expand_button.is_some());

    state.snapshot.mode = HudMode::Listening;
    state.snapshot.voice_active = true;
    state.rms.push_sample(0.75, false);
    state.apply_host_message(
        HostToUiMessage::VoiceTranscriptUpdate {
            generation: 1,
            seq: 1,
            speaker: TranscriptSpeaker::User,
            text: "帮我把刚才那份报表导出成 PDF...".into(),
            is_final: false,
            clear: false,
        },
        now,
    );

    state.snapshot.sharing = Some("sharing".into());
    let active_pill = pill::render_pill(&mut ctx, &state, strings, 1.5);
    assert_rounded_pixmap(&active_pill.pixmap, "active pill");
    let (rect, hit) = active_pill
        .hits
        .share_button
        .expect("visible sharing action");
    assert_eq!(hit, pill::PillHitTarget::StopSharing);
    assert_eq!(
        active_pill.hits.hit_test(rect.x + 1.0, rect.y + 1.0),
        Some(hit)
    );
    state.snapshot.sharing = Some("stopped".into());
    let stopped = pill::render_pill(&mut ctx, &state, strings, 1.5);
    assert_eq!(
        stopped.hits.share_button.unwrap().1,
        pill::PillHitTarget::StartSharing
    );
    state.snapshot.sharing = Some("permission-required".into());
    let setup = pill::render_pill(&mut ctx, &state, strings, 1.5);
    assert_eq!(
        setup.hits.share_button.unwrap().1,
        pill::PillHitTarget::OpenWorkbench
    );
    assert!(active_pill.hits.mic_button.is_some());
    let active_stop = active_pill.hits.stop_button.expect("active stop button");
    assert!(active_pill.hits.expand_button.is_some());
    let idle_px = idle_pill
        .pixmap
        .pixel(idle_stop.x as u32 + 4, idle_stop.y as u32 + 4)
        .expect("idle stop pixel");
    let active_px = active_pill
        .pixmap
        .pixel(active_stop.x as u32 + 4, active_stop.y as u32 + 4)
        .expect("active stop pixel");
    assert!(
        active_px.red() > idle_px.red() + 80,
        "active Stop button should escalate to high-contrast red vs neutral idle state"
    );

    state.input.commit_text("导出报表 ");
    state.input.set_preedit("pdf");
    let rendered_panel = panel::render_panel(&mut ctx, &state, strings, 1.0);
    assert_rounded_pixmap(&rendered_panel.pixmap, "quick panel");

    let display = DisplayRect {
        display_id: "primary".into(),
        x: 0,
        y: 0,
        width: 1280,
        height: 720,
        scale_factor: 1.0,
        primary: true,
    };
    let badges: Vec<OverlayBadge> = (1..=64)
        .map(|idx| OverlayBadge {
            number: idx,
            x: 40.0 + ((idx - 1) % 8) as f64 * 150.0,
            y: 40.0 + ((idx - 1) / 8) as f64 * 80.0,
            width: 110.0,
            height: 36.0,
            label: Some(format!("Btn {idx}")),
        })
        .collect();
    let primitives = vec![
        OverlayPrimitive::Badges {
            id: Some("batch-64".into()),
            items: badges,
            color: Some("#38bdf8".into()),
            duration_ms: None,
        },
        OverlayPrimitive::Tap {
            id: Some("tap-1".into()),
            x: 640.0,
            y: 360.0,
            color: Some("#10b981".into()),
            duration_ms: Some(500),
        },
    ];
    let overlay_pixmap =
        overlay::render_overlay(&mut ctx, &display, &primitives).expect("overlay pixmap");
    let non_zero_overlay = overlay_pixmap
        .pixels()
        .iter()
        .filter(|p| p.alpha() > 0)
        .count();
    assert!(
        non_zero_overlay > 500,
        "64 batched overlay badges must paint visible pixels, got {non_zero_overlay}"
    );
    assert_eq!(
        overlay_pixmap.pixel(0, 0).map_or(255, |p| p.alpha()),
        0,
        "overlay canvas corners outside shapes must remain transparent"
    );

    let mut png_bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png_bytes, 4, 4);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png header");
        writer
            .write_image_data(&[255_u8; 4 * 4 * 4])
            .expect("png data");
    }
    let encoded_png = encode_base64(&png_bytes);
    state.apply_host_message(
        HostToUiMessage::ConsentPromptOpen {
            request_id: "req-render".into(),
            generation: 1,
            title: "Confirm Click".into(),
            summary: "Click Export PDF in Financial Report window.".into(),
            action_kind: "click".into(),
            preview_png_base64: Some(encoded_png),
            requires_scroll: false,
            timeout_ms: 30_000,
        },
        now,
    );
    let approval_state = state.approval.as_mut().expect("approval state");
    assert!(
        approval_state.decoded_preview.is_some(),
        "preview PNG must be decoded once and cached on ApprovalState"
    );
    let rendered_approval_settling = approval::render_approval(
        &mut ctx,
        approval_state,
        strings,
        1.0,
        now + Duration::from_millis(200),
    );
    assert_rounded_pixmap(&rendered_approval_settling.pixmap, "approval card settling");
    assert!(!rendered_approval_settling.approve_enabled);
    assert!(rendered_approval_settling.preview_decoded);

    let rendered_approval_ready = approval::render_approval(
        &mut ctx,
        approval_state,
        strings,
        1.0,
        now + Duration::from_millis(450),
    );
    assert_rounded_pixmap(&rendered_approval_ready.pixmap, "approval card ready");
    assert!(rendered_approval_ready.approve_enabled);

    let mut standby = state.snapshot.clone();
    standby.enabled = false;
    standby.mode = HudMode::Standby;
    state.apply_host_message(HostToUiMessage::LifecycleSnapshot(standby), now);
    let standby_pill = pill::render_pill(&mut ctx, &state, strings, 1.0);
    assert_rounded_pixmap(&standby_pill.pixmap, "standby pill");
    assert!(standby_pill.hits.power_enable_button.is_some());
    assert!(standby_pill.hits.open_main_button.is_some());
    assert!(standby_pill.hits.mic_button.is_none());
}

#[test]
fn overlay_label_and_scaled_pointer_do_not_bleed_across_monitors() {
    let mut ctx = RenderContext::new();
    let monitor_a = DisplayRect {
        display_id: "mon-a".into(),
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
        scale_factor: 2.0,
        primary: true,
    };
    let monitor_b = DisplayRect {
        display_id: "mon-b".into(),
        x: 1920,
        y: 0,
        width: 1920,
        height: 1080,
        scale_factor: 1.0,
        primary: false,
    };
    let primitives = vec![
        OverlayPrimitive::Label {
            id: Some("lbl-b".into()),
            x: 2200.0,
            y: 120.0,
            text: "Monitor B Only".into(),
            color: Some("#38bdf8".into()),
            duration_ms: None,
        },
        OverlayPrimitive::Pointer {
            id: Some("ptr-b".into()),
            x: 2250.0,
            y: 220.0,
            label: Some("Ptr B".into()),
            color: Some("#10b981".into()),
            duration_ms: None,
        },
        OverlayPrimitive::Tap {
            id: Some("tap-b".into()),
            x: 2300.0,
            y: 300.0,
            color: Some("#10b981".into()),
            duration_ms: Some(500),
        },
    ];

    let pixmap_a = overlay::render_overlay(&mut ctx, &monitor_a, &primitives).expect("mon-a");
    let non_zero_a = pixmap_a.pixels().iter().filter(|p| p.alpha() > 0).count();
    assert_eq!(
        non_zero_a, 0,
        "Monitor B primitives must never clamp onto Monitor A"
    );

    let pixmap_b = overlay::render_overlay(&mut ctx, &monitor_b, &primitives).expect("mon-b");
    let non_zero_b = pixmap_b.pixels().iter().filter(|p| p.alpha() > 0).count();
    assert!(
        non_zero_b > 100,
        "Monitor B primitives must render visibly on Monitor B"
    );
}

fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map(u32::from).unwrap_or(0);
        let b2 = chunk.get(2).copied().map(u32::from).unwrap_or(0);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}
