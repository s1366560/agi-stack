//! Unit tests covering approval post-settle final repaint, cached preview PNG,
//! `show_overlay_marks` + `duration_ms` expiry, hidden-surface click guards,
//! explicit PowerEnable/PowerDisable stale-click safety, and Notify event wakers.

use std::sync::Arc;
use std::time::{Duration, Instant};

use agistack_desktop_surface_protocol::{
    BootstrapConfig, DisplayRect, HostToUiMessage, HudMode, OverlayPrimitive, UiToHostMessage,
};
use tokio::sync::Notify;

use super::*;
use crate::platform::{FakeBackend, SurfaceBackend, SurfaceEvent};
use crate::render::RenderContext;
use crate::state::UiState;
use crate::tray::{FakeTrayBackend, TrayBackend};

fn bootstrap_enabled(initial_enabled: bool) -> BootstrapConfig {
    BootstrapConfig {
        protocol_version: 1,
        endpoint: "/tmp/test.sock".into(),
        nonce: "d".repeat(64),
        plugin_id: "agistack.opensky".into(),
        locale: "en".into(),
        initial_enabled,
    }
}

#[test]
fn approval_settle_completes_final_enabled_repaint_then_idles() {
    let start = Instant::now();
    let mut state = UiState::from_bootstrap(&bootstrap_enabled(true));
    let mut ctx = RenderContext::new();
    let mut surface = FakeBackend::new();
    let mut tray = FakeTrayBackend::new();
    let mut hits = ActiveHitMaps::default();

    state.apply_host_message(
        HostToUiMessage::ConsentPromptOpen {
            request_id: "req-anim".into(),
            generation: 1,
            title: "Confirm action".into(),
            summary: "Click Save".into(),
            action_kind: "click".into(),
            preview_png_base64: None,
            requires_scroll: false,
            timeout_ms: 15_000,
        },
        start,
    );

    // t = 0 ms: initial settling frame (Allow disabled).
    sync_dirty_surfaces(
        &mut state,
        &mut ctx,
        &mut surface,
        &mut tray,
        &mut hits,
        start,
    );
    assert_eq!(surface.approval_render_count, 1);
    assert_eq!(surface.last_approval.map(|(_, ok, _)| ok), Some(false));

    // t = 200 ms: still settling -> repaints progress bar, Allow still disabled.
    let t200 = start + Duration::from_millis(200);
    state.advance_timers(t200);
    sync_dirty_surfaces(
        &mut state,
        &mut ctx,
        &mut surface,
        &mut tray,
        &mut hits,
        t200,
    );
    assert_eq!(surface.approval_render_count, 2);
    assert_eq!(surface.last_approval.map(|(_, ok, _)| ok), Some(false));

    // t = 450 ms (>= 400 ms): MUST schedule and paint one final enabled frame!
    let t450 = start + Duration::from_millis(450);
    state.advance_timers(t450);
    assert!(state.dirty.approval);
    sync_dirty_surfaces(
        &mut state,
        &mut ctx,
        &mut surface,
        &mut tray,
        &mut hits,
        t450,
    );
    assert_eq!(surface.approval_render_count, 3);
    assert_eq!(surface.last_approval.map(|(_, ok, _)| ok), Some(true));
    assert!(state
        .approval
        .as_ref()
        .is_some_and(|a| a.settle_completed_rendered));

    // t = 500 ms: post-settle frame already rendered and whole second unchanged (15s) -> stays idle.
    let t500 = start + Duration::from_millis(500);
    state.advance_timers(t500);
    assert!(!state.dirty.approval);
    sync_dirty_surfaces(
        &mut state,
        &mut ctx,
        &mut surface,
        &mut tray,
        &mut hits,
        t500,
    );
    assert_eq!(surface.approval_render_count, 3);

    // t = 1100 ms: remaining countdown drops from 15s to 14s -> repaints once, then stays idle.
    let t1100 = start + Duration::from_millis(1100);
    state.advance_timers(t1100);
    assert!(state.dirty.approval);
    sync_dirty_surfaces(
        &mut state,
        &mut ctx,
        &mut surface,
        &mut tray,
        &mut hits,
        t1100,
    );
    assert_eq!(surface.approval_render_count, 4);
    state.advance_timers(start + Duration::from_millis(1500));
    assert!(!state.dirty.approval);
}

#[test]
fn overlay_honors_show_overlay_marks_and_expires_timed_primitives() {
    let start = Instant::now();
    let mut state = UiState::from_bootstrap(&bootstrap_enabled(true));
    let mut ctx = RenderContext::new();
    let mut surface = FakeBackend::new();
    let mut tray = FakeTrayBackend::new();
    let mut hits = ActiveHitMaps::default();

    let display = DisplayRect {
        display_id: "d0".into(),
        x: 0,
        y: 0,
        width: 1280,
        height: 720,
        scale_factor: 1.0,
        primary: true,
    };
    state.apply_host_message(
        HostToUiMessage::OverlayUpdate {
            generation: 1,
            display_bounds: vec![display],
            primitives: vec![
                OverlayPrimitive::Tap {
                    id: Some("tap-timed".into()),
                    x: 400.0,
                    y: 300.0,
                    color: Some("#10b981".into()),
                    duration_ms: Some(500),
                },
                OverlayPrimitive::Pointer {
                    id: Some("ptr-perm".into()),
                    x: 600.0,
                    y: 300.0,
                    label: Some("Target".into()),
                    color: Some("#38bdf8".into()),
                    duration_ms: None,
                },
            ],
        },
        start,
    );
    sync_dirty_surfaces(
        &mut state,
        &mut ctx,
        &mut surface,
        &mut tray,
        &mut hits,
        start,
    );
    assert!(
        surface
            .overlay_non_zero_pixels
            .get("d0")
            .copied()
            .unwrap_or(0)
            > 100
    );

    // Disable show_overlay_marks -> canvas clears to 0 non-zero pixels while keeping state.
    let mut hidden_marks = state.snapshot.clone();
    hidden_marks.show_overlay_marks = false;
    state.apply_host_message(HostToUiMessage::LifecycleSnapshot(hidden_marks), start);
    sync_dirty_surfaces(
        &mut state,
        &mut ctx,
        &mut surface,
        &mut tray,
        &mut hits,
        start,
    );
    assert_eq!(surface.overlay_non_zero_pixels.get("d0").copied(), Some(0));

    // Re-enable show_overlay_marks and verify duration_ms=500 expires at +500 ms.
    let mut visible_marks = state.snapshot.clone();
    visible_marks.show_overlay_marks = true;
    state.apply_host_message(HostToUiMessage::LifecycleSnapshot(visible_marks), start);
    sync_dirty_surfaces(
        &mut state,
        &mut ctx,
        &mut surface,
        &mut tray,
        &mut hits,
        start,
    );

    state.advance_timers(start + Duration::from_millis(400));
    assert_eq!(state.overlay.len(), 2);
    assert!(!state.dirty.overlay);

    state.advance_timers(start + Duration::from_millis(500));
    assert_eq!(state.overlay.len(), 1);
    assert!(state.dirty.overlay);
}

#[test]
fn hidden_surfaces_ignore_clicks_and_explicit_power_buttons_never_invert() {
    let now = Instant::now();
    let mut state = UiState::from_bootstrap(&bootstrap_enabled(true));
    state.snapshot.mode = HudMode::Acting;
    state.panel_expanded = true;
    state.snapshot.patch_revision = Some(7);
    let mut ctx = RenderContext::new();
    let mut surface = FakeBackend::new();
    let mut tray = FakeTrayBackend::new();
    let mut hits = ActiveHitMaps::default();

    sync_dirty_surfaces(
        &mut state,
        &mut ctx,
        &mut surface,
        &mut tray,
        &mut hits,
        now,
    );
    let (pill_stop_x, pill_stop_y) = hits.pill.stop_button.expect("pill stop rect").center();
    let (panel_disable_x, panel_disable_y) = hits
        .panel
        .power_disable_button
        .expect("panel disable rect")
        .center();

    // Active Panel PowerDisable emits explicit enabled: false.
    let mut outbound = Vec::new();
    handle_surface_event(
        SurfaceEvent::PanelClick {
            x: panel_disable_x,
            y: panel_disable_y,
        },
        &mut state,
        &hits,
        now,
        &mut outbound,
    );
    assert_eq!(
        outbound,
        vec![UiToHostMessage::TogglePlugin {
            enabled: false,
            expected_patch_revision: Some(7),
        }]
    );

    // Hide Pill & collapse Panel -> stale coordinates MUST be ignored before and after sync.
    state.pill_visible = false;
    state.panel_expanded = false;
    state.dirty.mark_all();
    outbound.clear();
    handle_surface_event(
        SurfaceEvent::PillClick {
            x: pill_stop_x,
            y: pill_stop_y,
        },
        &mut state,
        &hits,
        now,
        &mut outbound,
    );
    handle_surface_event(
        SurfaceEvent::PanelClick {
            x: panel_disable_x,
            y: panel_disable_y,
        },
        &mut state,
        &hits,
        now,
        &mut outbound,
    );
    assert!(outbound.is_empty());
    sync_dirty_surfaces(
        &mut state,
        &mut ctx,
        &mut surface,
        &mut tray,
        &mut hits,
        now,
    );
    assert!(hits.pill.stop_button.is_none());
    assert!(hits.panel.power_disable_button.is_none());

    // Render Standby Pill to capture explicit PowerEnable coordinates, then simulate
    // state flipping back to enabled=true BEFORE stale click arrives -> MUST NOT invert!
    let mut standby = state.snapshot.clone();
    standby.enabled = false;
    standby.mode = HudMode::Standby;
    state.apply_host_message(HostToUiMessage::LifecycleSnapshot(standby), now);
    state.pill_visible = true;
    state.dirty.pill = true;
    sync_dirty_surfaces(
        &mut state,
        &mut ctx,
        &mut surface,
        &mut tray,
        &mut hits,
        now,
    );
    let (enable_x, enable_y) = hits
        .pill
        .power_enable_button
        .expect("standby enable rect")
        .center();

    state.snapshot.enabled = true;
    outbound.clear();
    handle_surface_event(
        SurfaceEvent::PillClick {
            x: enable_x,
            y: enable_y,
        },
        &mut state,
        &hits,
        now,
        &mut outbound,
    );
    assert!(
        outbound.is_empty(),
        "stale Standby PowerEnable click must never invert into disable"
    );
}

#[tokio::test]
async fn event_waker_notifies_immediately_on_surface_and_tray_events() {
    let waker = Arc::new(Notify::new());
    let mut surface = FakeBackend::new();
    let mut tray = FakeTrayBackend::new();
    surface.set_event_waker(Arc::clone(&waker));
    tray.set_event_waker(Arc::clone(&waker));

    surface.push_event(SurfaceEvent::EscapePressed {
        double_escape: true,
    });
    tokio::time::timeout(Duration::from_millis(50), waker.notified())
        .await
        .expect("surface event must wake Notify immediately");

    tray.push_action("EMERGENCY_STOP");
    tokio::time::timeout(Duration::from_millis(50), waker.notified())
        .await
        .expect("tray action must wake Notify immediately");
}

#[test]
fn consent_review_uses_the_rendered_summary_and_real_scroll_deltas() {
    let start = Instant::now();
    let ready = start + Duration::from_millis(450);
    let mut state = UiState::from_bootstrap(&bootstrap_enabled(true));
    let mut ctx = RenderContext::new();
    let mut surface = FakeBackend::new();
    let mut tray = FakeTrayBackend::new();
    let mut hits = ActiveHitMaps::default();
    let mut outbound = Vec::new();
    for (id, summary) in [
        ("short", "Open a new tab".to_owned()),
        (
            "wrapped",
            "A detailed description of the action. ".repeat(24),
        ),
        ("lines", "检查当前窗口\n".repeat(16)),
    ] {
        state.apply_host_message(
            HostToUiMessage::ConsentPromptOpen {
                request_id: id.into(),
                generation: 1,
                title: "Review".into(),
                summary,
                action_kind: "click".into(),
                preview_png_base64: None,
                // A sender cannot predict how this screen wraps the text.
                requires_scroll: id != "lines",
                timeout_ms: 15_000,
            },
            start,
        );
        sync_dirty_surfaces(
            &mut state,
            &mut ctx,
            &mut surface,
            &mut tray,
            &mut hits,
            start,
        );
        assert!(!state.approval.as_ref().unwrap().can_approve(start));
        // An event arriving before the first enabled frame must never approve
        // the next request using a hit map from the previous frame.
        handle_surface_event(
            SurfaceEvent::ApprovalHotkeyApprove,
            &mut state,
            &hits,
            ready,
            &mut outbound,
        );
        assert!(outbound.is_empty());
        if id != "short" {
            handle_surface_event(
                SurfaceEvent::ApprovalScroll { delta_y: 12.0 },
                &mut state,
                &hits,
                ready,
                &mut outbound,
            );
            sync_dirty_surfaces(
                &mut state,
                &mut ctx,
                &mut surface,
                &mut tray,
                &mut hits,
                ready,
            );
            handle_surface_event(
                SurfaceEvent::ApprovalHotkeyApprove,
                &mut state,
                &hits,
                ready,
                &mut outbound,
            );
            assert!(outbound.is_empty());
            handle_surface_event(
                SurfaceEvent::ApprovalScroll { delta_y: 10000.0 },
                &mut state,
                &hits,
                ready,
                &mut outbound,
            );
            // Wheel input alone cannot attest that the final line was shown.
            assert!(!state.approval.as_ref().unwrap().can_approve(ready));
        }
        state.advance_timers(ready);
        sync_dirty_surfaces(
            &mut state,
            &mut ctx,
            &mut surface,
            &mut tray,
            &mut hits,
            ready,
        );
        assert!(surface.last_approval.unwrap().1, "{id}");
        assert!(state.approval.as_ref().unwrap().scroll_offset < 10000.0);
        assert!(outbound.is_empty());
        handle_surface_event(
            SurfaceEvent::ApprovalHotkeyApprove,
            &mut state,
            &hits,
            ready,
            &mut outbound,
        );
        assert!(
            matches!(outbound.pop(), Some(UiToHostMessage::ConsentVerdict {
            request_id, approved: true, scroll_reached_bottom: true, ..
        }) if request_id == id)
        );
    }
}
