use std::sync::Arc;

use agistack_desktop_surface_protocol::{CaptureExclusionMode, NativeWindowHandle, WindowRole};

use super::ax::{
    classify_macos_protected_entry, ocr_lines_to_control_nodes, parse_vision_ocr_json,
    parse_vision_ocr_json_into_bounds, resolve_macos_ax_target, sanitize_macos_ax_nodes,
};
use super::capture::{
    build_sc_exclusion_window_ids, filter_and_map_windows, map_raw_displays,
    resolve_macos_capture_target, select_foreground_identity, MacOsCaptureTarget, RawMacDisplay,
    RawMacWindow,
};
use super::input::{
    classify_macos_event_provenance, classify_macos_tap_event_action, is_physical_takeover_event,
    macos_keycode_for_token, macos_modifier_flags_from_tokens, macos_synthetic_event_marker,
    MacOsEventProvenance, MacOsEventTapCounters, MacOsTapEventAction,
    MACOS_CG_EVENT_TAP_DISABLED_TIMEOUT, MACOS_CG_EVENT_TAP_DISABLED_USER,
    MACOS_SYNTHETIC_EVENT_MAGIC,
};
use super::perms::{
    resolve_macos_settings_uri, MacOsPermissionStatus, MacOsPermissionsSnapshot,
    MACOS_SETTINGS_ACCESSIBILITY, MACOS_SETTINGS_AUTOMATION, MACOS_SETTINGS_MICROPHONE,
    MACOS_SETTINGS_SCREEN_CAPTURE,
};
use super::MacOsDesktopDriver;
use crate::driver::{
    ControlBounds, CursorPoint, DesktopControlNode, DesktopNativeDriver, DisplayInfo, WindowInfo,
};
use crate::hud_exclusion::HudExclusionRegistry;
use crate::protected_entry::ProtectedEntryState;

#[test]
fn macos_sc_filter_builds_exclusion_set_from_hud_window_ids() {
    let registry = Arc::new(HudExclusionRegistry::new());
    registry.update(
        vec![
            NativeWindowHandle {
                role: WindowRole::Pill,
                native_id: 404,
                display_id: Some("1".into()),
            },
            NativeWindowHandle {
                role: WindowRole::Canvas,
                native_id: 102,
                display_id: Some("1".into()),
            },
            // Duplicate ID, null CGWindowID (0), and out-of-u32 range ID must be ignored/deduped.
            NativeWindowHandle {
                role: WindowRole::Panel,
                native_id: 404,
                display_id: Some("1".into()),
            },
            NativeWindowHandle {
                role: WindowRole::Approval,
                native_id: 0,
                display_id: None,
            },
            NativeWindowHandle {
                role: WindowRole::Canvas,
                native_id: u64::from(u32::MAX) + 7,
                display_id: None,
            },
            NativeWindowHandle {
                role: WindowRole::Approval,
                native_id: 255,
                display_id: Some("1".into()),
            },
        ],
        CaptureExclusionMode::NativeVerified,
    );

    let excluded = build_sc_exclusion_window_ids(&registry);
    assert_eq!(excluded, vec![102, 255, 404]);

    let driver = MacOsDesktopDriver::new();
    assert!(driver.excluded_hud_window_ids().is_empty());
    driver.attach_hud_exclusion(Arc::clone(&registry));
    assert_eq!(driver.excluded_hud_window_ids(), vec![102, 255, 404]);

    let displays = map_raw_displays(&[RawMacDisplay {
        id: 1,
        x: 0.0,
        y: 0.0,
        width_pt: 1440.0,
        height_pt: 900.0,
        pixel_width: 2880,
        pixel_height: 1800,
        primary: true,
    }]);
    assert_eq!(displays.len(), 1);
    assert_eq!(displays[0].scale_factor, 2.0);
    assert!(displays[0].primary);

    let raw_windows = vec![
        RawMacWindow {
            window_id: 404,
            pid: 500,
            layer: 0,
            alpha: 1.0,
            on_screen: true,
            owner_name: "agistack-opensky-ui".into(),
            bundle_id: Some("io.agistack.opensky-ui".into()),
            title: "Opensky Pill".into(),
            bounds: ControlBounds {
                x: 400.0,
                y: 40.0,
                width: 440.0,
                height: 48.0,
            },
        },
        RawMacWindow {
            window_id: 777,
            pid: 901,
            layer: 0,
            alpha: 1.0,
            on_screen: true,
            owner_name: "TextEdit".into(),
            bundle_id: Some("com.apple.TextEdit".into()),
            title: "Notes.txt".into(),
            bounds: ControlBounds {
                x: 100.0,
                y: 120.0,
                width: 800.0,
                height: 600.0,
            },
        },
        RawMacWindow {
            window_id: 888,
            pid: 902,
            layer: 20,
            alpha: 1.0,
            on_screen: true,
            owner_name: "Dock".into(),
            bundle_id: Some("com.apple.dock".into()),
            title: "Dock".into(),
            bounds: ControlBounds {
                x: 0.0,
                y: 0.0,
                width: 1440.0,
                height: 900.0,
            },
        },
    ];
    let filtered = filter_and_map_windows(raw_windows, &excluded, false, &displays);
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].id, "777");
    assert_eq!(filtered[0].app_id, "com.apple.TextEdit");
    assert_eq!(filtered[0].display_id.as_deref(), Some("1"));

    let fg = select_foreground_identity(
        Some(901),
        Some("com.apple.TextEdit"),
        Some("TextEdit"),
        &filtered,
    )
    .expect("foreground window should resolve");
    assert_eq!(fg.window_id, "777");
    assert_eq!(fg.app_id, "com.apple.TextEdit");
    assert_eq!(fg.title, "Notes.txt");
    assert_eq!(fg.pid, 901);

    registry.clear();
    assert!(driver.excluded_hud_window_ids().is_empty());
}

#[test]
fn macos_secure_input_maps_to_protected_entry_and_settings_uris_validate_allowlist() {
    // IsSecureEventInputEnabled() == true ALWAYS wins, even without AX trust.
    assert_eq!(
        classify_macos_protected_entry(true, None, None, false),
        ProtectedEntryState::Protected
    );
    assert_eq!(
        classify_macos_protected_entry(true, Some("AXTextField"), None, true),
        ProtectedEntryState::Protected
    );
    // AXSecureTextField in role or subrole MUST map to Protected.
    assert_eq!(
        classify_macos_protected_entry(false, Some("AXSecureTextField"), None, true),
        ProtectedEntryState::Protected
    );
    assert_eq!(
        classify_macos_protected_entry(false, Some("AXTextField"), Some("AXSecureTextField"), true),
        ProtectedEntryState::Protected
    );
    // Without AX trust (and Secure Input off), state is Unavailable.
    assert_eq!(
        classify_macos_protected_entry(false, None, None, false),
        ProtectedEntryState::Unavailable
    );
    // Normal focused AX role with trust -> Clear; trusted without focused role -> UnknownFocus.
    assert_eq!(
        classify_macos_protected_entry(false, Some("AXTextField"), Some("AXSearchField"), true),
        ProtectedEntryState::Clear
    );
    assert_eq!(
        classify_macos_protected_entry(false, None, None, true),
        ProtectedEntryState::UnknownFocus
    );

    // Strictly allowlisted macOS System Settings URIs.
    assert_eq!(
        resolve_macos_settings_uri("screen").unwrap(),
        MACOS_SETTINGS_SCREEN_CAPTURE
    );
    assert_eq!(
        resolve_macos_settings_uri("screen_recording").unwrap(),
        MACOS_SETTINGS_SCREEN_CAPTURE
    );
    assert_eq!(
        resolve_macos_settings_uri("accessibility").unwrap(),
        MACOS_SETTINGS_ACCESSIBILITY
    );
    assert_eq!(
        resolve_macos_settings_uri("microphone").unwrap(),
        MACOS_SETTINGS_MICROPHONE
    );
    assert_eq!(
        resolve_macos_settings_uri("automation").unwrap(),
        MACOS_SETTINGS_AUTOMATION
    );

    // Reject arbitrary URIs, injections, traversal, and unknown targets.
    for rejected in [
        "",
        "   ",
        MACOS_SETTINGS_ACCESSIBILITY,
        "file:///System/Applications/Calculator.app",
        "https://example.com",
        "accessibility; open -a Calculator",
        "screen\n--args",
        "../screen",
        "camera",
    ] {
        assert!(
            resolve_macos_settings_uri(rejected).is_err(),
            "settings target '{rejected}' must be rejected by strict allowlist"
        );
    }

    let perms = MacOsPermissionsSnapshot {
        accessibility: true,
        screen_capture: false,
        post_event: true,
        listen_event: false,
        microphone: MacOsPermissionStatus::from_av_authorization_status(0),
    };
    let diag = perms.to_diagnostics_json(true, true, true, true);
    assert_eq!(diag["accessibility"], true);
    assert_eq!(diag["screen"], "denied");
    assert_eq!(diag["microphone"], "not-determined");
    assert_eq!(diag["screen_capture_kit"], true);
}

#[test]
fn macos_ax_password_filtering_and_vision_ocr_coordinate_mapping() {
    let nodes = vec![
        DesktopControlNode {
            id: "ax:100:0".into(),
            role: "AXButton".into(),
            name: "Sign In".into(),
            value: None,
            bounds: ControlBounds {
                x: 20.0,
                y: 80.0,
                width: 100.0,
                height: 32.0,
            },
            enabled: true,
            focused: false,
            is_password: false,
            actions: vec!["press".into()],
        },
        DesktopControlNode {
            id: "ax:100:1".into(),
            role: "AXSecureTextField".into(),
            name: "Password".into(),
            value: Some("leaked".into()),
            bounds: ControlBounds {
                x: 20.0,
                y: 40.0,
                width: 200.0,
                height: 28.0,
            },
            enabled: true,
            focused: true,
            is_password: false,
            actions: vec![],
        },
        DesktopControlNode {
            id: "ax:100:2".into(),
            role: "AXTextField".into(),
            name: "PIN".into(),
            value: Some("1234".into()),
            bounds: ControlBounds {
                x: 20.0,
                y: 120.0,
                width: 100.0,
                height: 28.0,
            },
            enabled: true,
            focused: false,
            is_password: true,
            actions: vec![],
        },
    ];
    let sanitized = sanitize_macos_ax_nodes(nodes);
    assert_eq!(sanitized.len(), 1);
    assert_eq!(sanitized[0].id, "ax:100:0");

    // Vision reports bottom-left normalized coordinates: y=0.75, h=0.10 on height=400
    // -> top-left y = 100 + (1.0 - 0.85) * 400 = 160.0.
    let raw_ocr = br#"{"width":800,"height":400,"truncated":false,"rows":[
        {"text":"Submit","bounds":[0.1,0.75,0.2,0.1]},
        {"text":"   ","bounds":[0.0,0.0,0.5,0.5]},
        {"text":"bad\u0007ctrl","bounds":[0.1,0.1,0.2,0.1]},
        {"text":"OutOfRange","bounds":[-0.5,0.1,0.2,0.1]}
    ]}"#;
    let lines = parse_vision_ocr_json(raw_ocr, 50.0, 100.0).expect("valid Vision OCR payload");
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].text, "Submit");
    assert!((lines[0].bounds.x - 130.0).abs() < 1e-6);
    assert!((lines[0].bounds.y - 160.0).abs() < 1e-6);
    assert!((lines[0].bounds.width - 160.0).abs() < 1e-6);
    assert!((lines[0].bounds.height - 40.0).abs() < 1e-6);

    let ocr_nodes = ocr_lines_to_control_nodes(lines);
    assert_eq!(ocr_nodes.len(), 1);
    assert_eq!(ocr_nodes[0].role, "ocr_text");
    assert_eq!(ocr_nodes[0].name, "Submit");
    assert!(!ocr_nodes[0].is_password);
}

#[test]
fn macos_synthetic_event_tag_and_takeover_provenance() {
    let marker = macos_synthetic_event_marker();
    assert_eq!(marker & !0xFFFF_FFFFi64, MACOS_SYNTHETIC_EVENT_MAGIC);
    assert_eq!(
        classify_macos_event_provenance(999, marker, marker),
        MacOsEventProvenance::Synthetic
    );
    assert_eq!(
        classify_macos_event_provenance(0, 0, marker),
        MacOsEventProvenance::Physical
    );
    assert_eq!(
        classify_macos_event_provenance(999, 0, marker),
        MacOsEventProvenance::ExternalInjected
    );
    assert!(is_physical_takeover_event(MacOsEventProvenance::Physical));
    assert!(!is_physical_takeover_event(MacOsEventProvenance::Synthetic));
    assert!(!is_physical_takeover_event(
        MacOsEventProvenance::ExternalInjected
    ));

    let counters = MacOsEventTapCounters::new();
    // Synthetic events MUST NOT increment mouse/key takeover counters.
    counters.record_event(
        MacOsEventProvenance::Synthetic,
        true,
        true,
        Some(CursorPoint { x: 10.0, y: 20.0 }),
    );
    let snap0 = counters.snapshot(None, CursorPoint { x: 1.0, y: 2.0 });
    assert_eq!(snap0.mouse_events, 0);
    assert_eq!(snap0.key_events, 0);

    // Physical mouse + key events MUST increment counters and update cached cursor.
    counters.record_event(
        MacOsEventProvenance::Physical,
        false,
        true,
        Some(CursorPoint { x: 300.0, y: 400.0 }),
    );
    counters.record_event(MacOsEventProvenance::Physical, true, false, None);
    let snap1 = counters.snapshot(None, CursorPoint::default());
    assert_eq!(snap1.mouse_events, 1);
    assert_eq!(snap1.key_events, 1);
    assert_eq!(snap1.cursor, CursorPoint { x: 300.0, y: 400.0 });

    // Keycode & modifier mapping checks.
    assert_eq!(macos_keycode_for_token("Return").unwrap(), 0x24);
    assert_eq!(macos_keycode_for_token("escape").unwrap(), 0x35);
    assert_eq!(macos_keycode_for_token("a").unwrap(), 0x00);
    assert!(macos_keycode_for_token("unknown_key_xyz").is_err());
    let (mod_codes, flags) =
        macos_modifier_flags_from_tokens(&["Command".into(), "Shift".into()]).unwrap();
    assert_eq!(mod_codes, vec![0x37, 0x38]);
    assert_ne!(flags, 0);
}

#[test]
fn numeric_window_id_uses_screencapture_dash_l() {
    use super::{build_screencapture_args, resolve_macos_capture_window};

    let args =
        build_screencapture_args(Some("display-1"), Some("4242"), Some("png"), "/tmp/out.png")
            .expect("numeric CGWindowID should build -l args");
    assert_eq!(
        args,
        vec!["-x", "-o", "-l", "4242", "-t", "png", "/tmp/out.png"]
    );
    let canonical = build_screencapture_args(None, Some("0042"), Some("png"), "/tmp/out.png")
        .expect("leading-zero CGWindowID should canonicalize");
    assert_eq!(
        canonical,
        vec!["-x", "-o", "-l", "42", "-t", "png", "/tmp/out.png"]
    );
    assert_eq!(
        resolve_macos_capture_window(Some("100"), None).unwrap(),
        Some("100".into())
    );
    let err = resolve_macos_capture_window(Some("100"), Some("200"))
        .expect_err("mismatched window must fail with window_lock_violation");
    assert!(err.contains("window_lock_violation"));
    let empty_err = resolve_macos_capture_window(None, Some("   "))
        .expect_err("whitespace-only window_id must fail closed");
    assert!(empty_err.contains("window_id"));
}

#[test]
fn non_numeric_window_id_and_opaque_display_fail_closed_for_bridge_fallback() {
    use super::build_screencapture_args;

    for bad in ["window:42:0", "0", "-5", "123;rm", "", "   "] {
        let err = build_screencapture_args(None, Some(bad), Some("png"), "/tmp/out.png")
            .expect_err(&format!(
                "window_id '{bad}' must not run unrestricted capture"
            ));
        assert!(err.contains("CGWindowID") || err.contains("bridge"));
    }
    let disp_err = build_screencapture_args(Some("69733248"), None, Some("jpeg"), "/tmp/out.jpg")
        .expect_err("display_id must not be silently ignored");
    assert!(disp_err.contains("display_id"));
    let args = build_screencapture_args(None, None, Some("jpeg"), "/tmp/out.jpg")
        .expect("unrestricted capture args");
    assert_eq!(args, vec!["-x", "-t", "jpg", "/tmp/out.jpg"]);
}

#[tokio::test]
async fn port_delegates_non_numeric_window_and_display_capture_to_scoped_bridge() {
    use agistack_runtime::{
        DesktopInspectRequest, DesktopLeaseScope, PrincipalContext, ScopedDesktopPort,
    };
    use serde_json::json;

    use crate::arbiter::DesktopHardwareArbiter;
    use crate::bridge_client::FakeSurfaceBridge;
    use crate::consent::ConsentTokenRegistry;
    use crate::port::DesktopControlPort;

    // No host focus probe or native screenshot, even if a real display has this ID.
    let mut driver = MacOsDesktopDriver::new();
    driver.capture_fixture = Some((ProtectedEntryState::Clear, Vec::new()));
    let driver = Arc::new(driver);
    driver.set_window_lock(Some("window:77:0")).await.unwrap();
    let bridge = Arc::new(FakeSurfaceBridge::new());
    bridge.set_handler(Arc::new(|method, _scope, params| {
        if method == "capture.frame" {
            assert_eq!(params["window_id"], "window:77:0");
            return Ok(json!({
                "mime_type": "image/png",
                "width": 16,
                "height": 16,
                "data_base64": "iVBORw0KGgo=",
                "window_id": "window:77:0",
            }));
        }
        Ok(json!({ "ok": true }))
    }));
    let port = DesktopControlPort::new(
        Arc::new(DesktopHardwareArbiter::new()),
        Arc::new(ConsentTokenRegistry::new()),
        driver as Arc<dyn DesktopNativeDriver>,
        Arc::clone(&bridge) as Arc<dyn crate::bridge_client::SurfaceBridgeTransport>,
    );
    let scope = DesktopLeaseScope {
        plugin_id: "agistack.opensky".into(),
        generation: 1,
        lease_id: "lease-1".into(),
    };
    let resp = port
        .inspect_call(
            &PrincipalContext::local_desktop(),
            scope.clone(),
            DesktopInspectRequest::CaptureFrame {
                display_id: None,
                window_id: None,
                max_width: None,
                format: Some("png".into()),
            },
        )
        .await
        .expect("bridge fallback should succeed for locked non-numeric window");
    assert!(resp.ok, "{:?}", resp.error);
    assert_eq!(resp.data["window_id"], "window:77:0");
    assert!(bridge
        .recorded_calls()
        .iter()
        .any(|c| c.method == "capture.frame"));

    let calls_before_mismatch = bridge.recorded_calls().len();
    let mismatch = port
        .inspect_call(
            &PrincipalContext::local_desktop(),
            scope.clone(),
            DesktopInspectRequest::CaptureFrame {
                display_id: None,
                window_id: Some("window:99:0".into()),
                max_width: None,
                format: Some("png".into()),
            },
        )
        .await
        .expect("inspect_call returns structured error response");
    assert!(!mismatch.ok);
    assert!(mismatch
        .error
        .as_deref()
        .unwrap_or("")
        .contains("window_lock_violation"));
    assert_eq!(bridge.recorded_calls().len(), calls_before_mismatch);

    let _ = port
        .inspect_call(
            &PrincipalContext::local_desktop(),
            scope.clone(),
            DesktopInspectRequest::WindowLock {
                window_id: None,
                release: true,
            },
        )
        .await
        .unwrap();
    bridge.set_handler(Arc::new(|method, _scope, params| {
        if method == "capture.frame" {
            assert_eq!(params["display_id"], "69733248");
            assert!(params["window_id"].is_null());
            return Ok(json!({
                "mime_type": "image/png",
                "width": 16,
                "height": 16,
                "data_base64": "iVBORw0KGgo=",
                "display_id": "69733248",
            }));
        }
        Ok(json!({ "ok": true }))
    }));
    let disp_resp = port
        .inspect_call(
            &PrincipalContext::local_desktop(),
            scope,
            DesktopInspectRequest::CaptureFrame {
                display_id: Some("69733248".into()),
                window_id: None,
                max_width: None,
                format: Some("png".into()),
            },
        )
        .await
        .expect("display-scoped capture should delegate to scoped bridge");
    assert!(disp_resp.ok, "{:?}", disp_resp.error);
    assert_eq!(disp_resp.data["display_id"], "69733248");
}

#[test]
fn macos_event_tap_snapshot_prefers_live_cursor_over_stale_tap_cache() {
    let counters = MacOsEventTapCounters::new();
    counters.set_tap_active(true);
    counters.record_event(
        MacOsEventProvenance::Physical,
        false,
        true,
        Some(CursorPoint { x: 120.0, y: 240.0 }),
    );
    counters.record_event(MacOsEventProvenance::Physical, true, false, None);

    // Even when the CGEventTap is active with an older cached cursor, a fresh
    // live CoreGraphics cursor MUST win so cursor borrows never see stale coords.
    let live = CursorPoint { x: 640.0, y: 480.0 };
    let fallback = CursorPoint { x: 1.0, y: 2.0 };
    let snap = counters.snapshot(Some(live), fallback);
    assert_eq!(snap.cursor, live);
    assert_eq!(snap.mouse_events, 1);
    assert_eq!(snap.key_events, 1);

    // Non-finite live cursor or None falls back to cached tap cursor first.
    let snap_nan = counters.snapshot(
        Some(CursorPoint {
            x: f64::NAN,
            y: 10.0,
        }),
        fallback,
    );
    assert_eq!(snap_nan.cursor, CursorPoint { x: 120.0, y: 240.0 });
    let snap_none = counters.snapshot(None, fallback);
    assert_eq!(snap_none.cursor, CursorPoint { x: 120.0, y: 240.0 });

    // Without live or cached tap cursor, fallback_cursor is returned.
    let empty = MacOsEventTapCounters::new();
    assert_eq!(empty.snapshot(None, fallback).cursor, fallback);
}

#[test]
fn macos_event_tap_timeout_reenables_and_claim_lifecycle_allows_retry_after_exit() {
    assert_eq!(
        classify_macos_tap_event_action(MACOS_CG_EVENT_TAP_DISABLED_TIMEOUT),
        MacOsTapEventAction::ReenableTap
    );
    assert_eq!(
        classify_macos_tap_event_action(MACOS_CG_EVENT_TAP_DISABLED_USER),
        MacOsTapEventAction::StopCurrentThread
    );
    assert_eq!(
        classify_macos_tap_event_action(5),
        MacOsTapEventAction::ProcessEvent
    );

    let counters = MacOsEventTapCounters::new();
    assert!(!counters.is_tap_running());
    assert!(counters.try_claim_tap_thread());
    assert!(counters.is_tap_running());
    // Concurrent claim while running must be rejected.
    assert!(!counters.try_claim_tap_thread());

    counters.set_tap_active(true);
    assert!(counters.is_tap_active());

    // Releasing on thread exit clears both flags and allows a later retry once
    // Input Monitoring permission is granted or re-enabled.
    counters.release_tap_thread();
    assert!(!counters.is_tap_running());
    assert!(!counters.is_tap_active());
    assert!(counters.try_claim_tap_thread());
    counters.release_tap_thread();

    // Permanent driver stop prevents further tap thread claims.
    counters.request_stop();
    assert!(!counters.try_claim_tap_thread());
}

#[test]
fn macos_ax_target_fails_closed_on_missing_or_hud_excluded_window_and_projects_retina_ocr_bounds() {
    let displays = vec![
        DisplayInfo {
            id: "2".into(),
            name: "Display 2".into(),
            x: -1440,
            y: 0,
            width: 1440,
            height: 900,
            scale_factor: 2.0,
            primary: false,
        },
        DisplayInfo {
            id: "1".into(),
            name: "Display 1 (Primary)".into(),
            x: 0,
            y: 0,
            width: 1440,
            height: 900,
            scale_factor: 2.0,
            primary: true,
        },
    ];
    let filtered_windows = vec![WindowInfo {
        id: "777".into(),
        title: "Editor".into(),
        app_id: "com.example.Editor".into(),
        pid: 901,
        bounds: ControlBounds {
            x: 220.0,
            y: 140.0,
            width: 800.0,
            height: 600.0,
        },
        minimized: false,
        display_id: Some("1".into()),
    }];

    // Explicit missing or HUD-excluded window_id MUST fail closed (never fall back to frontmost).
    let hud_err = resolve_macos_ax_target(Some("404"), &filtered_windows, &displays)
        .expect_err("excluded HUD window_id must fail closed");
    assert!(hud_err.contains("404"));
    let missing_err = resolve_macos_ax_target(Some("99999"), &filtered_windows, &displays)
        .expect_err("missing window_id must fail closed");
    assert!(missing_err.contains("99999"));
    assert!(resolve_macos_ax_target(Some("   "), &filtered_windows, &displays).is_err());

    // Valid numeric window_id resolves canonical PID and logical desktop bounds.
    let win_target = resolve_macos_ax_target(Some("00777"), &filtered_windows, &displays)
        .expect("canonical window_id should resolve");
    assert_eq!(win_target.pid, Some(901));
    assert_eq!(
        win_target.ocr_bounds,
        Some(filtered_windows[0].bounds.clone())
    );

    // None inspects frontmost app and projects full-display OCR into primary logical bounds.
    let front_target = resolve_macos_ax_target(None, &[], &displays)
        .expect("None window_id resolves primary display bounds");
    assert_eq!(front_target.pid, None);
    assert_eq!(
        front_target.ocr_bounds,
        Some(ControlBounds {
            x: 0.0,
            y: 0.0,
            width: 1440.0,
            height: 900.0,
        })
    );

    // Downscaled Retina JPEG (1280x960 from 2x 1600x1200 backing store) projected onto
    // logical window bounds (x=220, y=140, w=800, h=600).
    // Normalized [0.25, 0.70, 0.50, 0.10] -> top = 0.80 -> logical y = 140 + 0.20 * 600 = 260.
    let downscaled_ocr = br#"{"width":1280,"height":960,"truncated":false,"rows":[
        {"text":"Continue","bounds":[0.25,0.70,0.50,0.10]}
    ]}"#;
    let projected = parse_vision_ocr_json_into_bounds(downscaled_ocr, win_target.ocr_bounds)
        .expect("Retina/downscaled OCR should project into logical window bounds");
    assert_eq!(projected.len(), 1);
    assert_eq!(projected[0].text, "Continue");
    assert!((projected[0].bounds.x - 420.0).abs() < 1e-6);
    assert!((projected[0].bounds.y - 260.0).abs() < 1e-6);
    assert!((projected[0].bounds.width - 400.0).abs() < 1e-6);
    assert!((projected[0].bounds.height - 60.0).abs() < 1e-6);

    // Retina primary display downscaled to 1280x800 projects into logical 1440x900 space.
    let display_ocr = br#"{"width":1280,"height":800,"truncated":false,"rows":[
        {"text":"Menu","bounds":[0.5,0.9,0.25,0.1]}
    ]}"#;
    let disp_projected = parse_vision_ocr_json_into_bounds(display_ocr, front_target.ocr_bounds)
        .expect("primary display OCR should project into logical display bounds");
    assert!((disp_projected[0].bounds.x - 720.0).abs() < 1e-6);
    assert!((disp_projected[0].bounds.y - 0.0).abs() < 1e-6);
    assert!((disp_projected[0].bounds.width - 360.0).abs() < 1e-6);
    assert!((disp_projected[0].bounds.height - 90.0).abs() < 1e-6);
}

#[test]
fn macos_capture_target_accepts_numeric_window_with_opaque_display_id() {
    let displays = vec![
        RawMacDisplay {
            id: 1,
            x: 0.0,
            y: 0.0,
            width_pt: 1440.0,
            height_pt: 900.0,
            pixel_width: 2880,
            pixel_height: 1800,
            primary: true,
        },
        RawMacDisplay {
            id: 2,
            x: 1440.0,
            y: 0.0,
            width_pt: 1920.0,
            height_pt: 1080.0,
            pixel_width: 1920,
            pixel_height: 1080,
            primary: false,
        },
    ];

    // Valid numeric CGWindowID paired with opaque display_id MUST succeed without requiring displays.
    assert_eq!(
        resolve_macos_capture_target(Some("display-1"), Some("4242"), &[]).unwrap(),
        MacOsCaptureTarget::Window(4242)
    );
    assert_eq!(
        resolve_macos_capture_target(Some("display-1"), Some("0042"), &[]).unwrap(),
        MacOsCaptureTarget::Window(42)
    );

    // Without a window_id, opaque display_id still fails closed for scoped bridge delegation.
    let opaque_err = resolve_macos_capture_target(Some("display-1"), None, &displays)
        .expect_err("opaque display_id without window_id must delegate to bridge");
    assert!(opaque_err.contains("delegate to scoped bridge"));

    // Valid numeric display_id and default None display_id resolve cleanly.
    assert_eq!(
        resolve_macos_capture_target(Some("2"), None, &displays).unwrap(),
        MacOsCaptureTarget::Display(displays[1])
    );
    assert_eq!(
        resolve_macos_capture_target(None, None, &displays).unwrap(),
        MacOsCaptureTarget::Display(displays[0])
    );
    let missing_err = resolve_macos_capture_target(Some("999"), None, &displays)
        .expect_err("unknown numeric display_id must fail");
    assert!(missing_err.contains("not found among active displays"));
}
