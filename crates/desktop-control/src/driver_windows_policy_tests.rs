use std::sync::Arc;

use agistack_desktop_surface_protocol::{CaptureExclusionMode, NativeWindowHandle, WindowRole};

use super::capture::{
    build_hud_exclusion_hwnds, filter_and_map_windows, map_raw_displays, parse_windows_hwnd,
    resolve_windows_capture_window, select_foreground_identity, RawWindowsDisplay,
    RawWindowsWindow,
};
use super::input::{
    is_extended_vk, normalize_virtual_desktop_coord, resolve_windows_settings_uri,
    windows_vk_for_token, WINDOWS_SETTINGS_ACCESSIBILITY, WINDOWS_SETTINGS_AUTOMATION,
    WINDOWS_SETTINGS_MICROPHONE, WINDOWS_SETTINGS_SCREEN,
};
use super::WindowsDesktopDriver;
use crate::driver::{ControlBounds, DesktopNativeDriver};
use crate::hud_exclusion::HudExclusionRegistry;

fn bounds(x: f64, y: f64, width: f64, height: f64) -> ControlBounds {
    ControlBounds {
        x,
        y,
        width,
        height,
    }
}

#[test]
fn windows_dwm_bounds_hud_exclusion_and_settings_uri_allowlist() {
    let registry = Arc::new(HudExclusionRegistry::new());
    registry.update(
        vec![
            NativeWindowHandle {
                role: WindowRole::Pill,
                native_id: 0x1004,
                display_id: Some("DISPLAY1".into()),
            },
            NativeWindowHandle {
                role: WindowRole::Canvas,
                native_id: 0x1002,
                display_id: Some("DISPLAY1".into()),
            },
            NativeWindowHandle {
                role: WindowRole::Panel,
                native_id: 0x1004,
                display_id: Some("DISPLAY1".into()),
            },
            NativeWindowHandle {
                role: WindowRole::Approval,
                native_id: 0,
                display_id: None,
            },
        ],
        CaptureExclusionMode::NativeVerified,
    );
    assert_eq!(build_hud_exclusion_hwnds(&registry), vec![0x1002, 0x1004]);

    let driver = WindowsDesktopDriver::new();
    assert!(driver.excluded_hud_hwnds().is_empty());
    driver.attach_hud_exclusion(Arc::clone(&registry));
    assert_eq!(driver.excluded_hud_hwnds(), vec![0x1002, 0x1004]);

    let displays = map_raw_displays(&[
        RawWindowsDisplay {
            device_name: r"\\.\DISPLAY2".into(),
            x: 1920,
            y: 0,
            width: 2560,
            height: 1440,
            dpi: 96,
            primary: false,
        },
        RawWindowsDisplay {
            device_name: r"\\.\DISPLAY1".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            dpi: 144,
            primary: true,
        },
    ]);
    assert_eq!(
        (
            displays.len(),
            displays[0].primary,
            displays[0].scale_factor,
            displays[1].scale_factor,
        ),
        (2, true, 1.5, 1.0)
    );

    let windows = filter_and_map_windows(
        vec![
            RawWindowsWindow {
                hwnd: 0x1004,
                pid: 42,
                title: "Opensky Pill".into(),
                app_id: "agistack-opensky-ui.exe".into(),
                outer_bounds: bounds(400.0, 20.0, 440.0, 48.0),
                extended_frame_bounds: None,
                minimized: false,
                cloaked: false,
            },
            RawWindowsWindow {
                hwnd: 0x2000,
                pid: 99,
                title: "Hidden UWP".into(),
                app_id: "calc.exe".into(),
                outer_bounds: bounds(10.0, 10.0, 400.0, 500.0),
                extended_frame_bounds: None,
                minimized: false,
                cloaked: true,
            },
            RawWindowsWindow {
                hwnd: 0x3000,
                pid: 777,
                title: "Notes.txt - Notepad".into(),
                app_id: "notepad.exe".into(),
                outer_bounds: bounds(93.0, 100.0, 814.0, 607.0),
                extended_frame_bounds: Some(bounds(100.0, 100.0, 800.0, 600.0)),
                minimized: false,
                cloaked: false,
            },
        ],
        &driver.excluded_hud_hwnds(),
        false,
        &displays,
    );
    assert_eq!(windows.len(), 1);
    assert_eq!(
        (
            windows[0].id.as_str(),
            windows[0].bounds.x,
            windows[0].bounds.width
        ),
        ("0x3000", 100.0, 800.0)
    );
    assert_eq!(
        windows[0].display_id.as_deref(),
        Some(displays[0].id.as_str())
    );

    let fg = select_foreground_identity(Some(0x3000), &windows).expect("non-HUD foreground");
    assert_eq!(
        (fg.window_id.as_str(), fg.app_id.as_str(), fg.pid),
        ("0x3000", "notepad.exe", 777)
    );

    assert_eq!(parse_windows_hwnd("0x3000"), Some(0x3000));
    assert_eq!(parse_windows_hwnd("12288"), Some(0x3000));
    assert_eq!(parse_windows_hwnd("0"), None);
    assert_eq!(parse_windows_hwnd("0x0"), None);
    assert_eq!(parse_windows_hwnd("window:1:0"), None);

    assert_eq!(
        resolve_windows_capture_window(Some("0x3000"), None).unwrap(),
        Some("0x3000".into())
    );
    assert!(
        resolve_windows_capture_window(Some("0x3000"), Some("0x4000"))
            .unwrap_err()
            .contains("window_lock_violation")
    );

    assert_eq!(normalize_virtual_desktop_coord(0, 0, 1920).unwrap(), 0);
    assert_eq!(
        normalize_virtual_desktop_coord(1919, 0, 1920).unwrap(),
        65535
    );
    assert_eq!(windows_vk_for_token("Return").unwrap(), 0x0D);
    assert_eq!(windows_vk_for_token("escape").unwrap(), 0x1B);
    assert_eq!(windows_vk_for_token("a").unwrap(), b'A' as u16);
    assert_eq!(windows_vk_for_token("F12").unwrap(), 0x7B);
    assert!(windows_vk_for_token("bogus_key").is_err());
    assert!(is_extended_vk(0x25, 0x004B));
    assert!(!is_extended_vk(b'A' as u16, 0x001E));

    assert_eq!(
        resolve_windows_settings_uri("microphone").unwrap(),
        WINDOWS_SETTINGS_MICROPHONE
    );
    assert_eq!(
        resolve_windows_settings_uri("accessibility").unwrap(),
        WINDOWS_SETTINGS_ACCESSIBILITY
    );
    assert_eq!(
        resolve_windows_settings_uri("screen").unwrap(),
        WINDOWS_SETTINGS_SCREEN
    );
    assert_eq!(
        resolve_windows_settings_uri("automation").unwrap(),
        WINDOWS_SETTINGS_AUTOMATION
    );
    for bad in [
        "",
        "ms-settings:privacy-microphone",
        "cmd.exe",
        "https://example.com",
        "microphone; calc.exe",
        "screen\n--bad",
    ] {
        assert!(resolve_windows_settings_uri(bad).is_err());
    }
}
