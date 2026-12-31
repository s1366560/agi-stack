use std::io::Cursor;

use agistack_desktop_surface_protocol::CaptureExclusionMode;

use super::capture::{
    is_virtual_display_adapter, select_windows_capture_plan, WindowsCaptureBackend,
    WindowsHudCaptureAction, DISPLAY_DEVICE_MIRRORING_FLAG, DISPLAY_DEVICE_REMOTE_FLAG,
};
use super::input::{
    classify_windows_input_provenance, is_physical_takeover_event, WindowsHookCounters,
    WindowsInputProvenance, WINDOWS_LLKHF_INJECTED_MASK, WINDOWS_LLMHF_INJECTED_MASK,
    WINDOWS_SYNTHETIC_INPUT_MARKER,
};
use super::uia::{
    classify_uia_focused_entry, decode_framed_uia_message, encode_framed_uia_message,
    is_win32_edit_class_name, process_uia_controls_response, RawUiaControlNode, UiaHelperRequest,
    UiaHelperResponse, MAX_UIA_REQUEST_BYTES, UIA_HELPER_ARG,
};
use crate::driver::{ControlBounds, CursorPoint};
use crate::protected_entry::ProtectedEntryState;

fn focused_entry(
    protected: bool,
    has_focus: bool,
    role: Option<&str>,
    control_type: Option<i32>,
    unsupported: bool,
) -> UiaHelperResponse {
    UiaHelperResponse::FocusedEntry {
        protected,
        has_focus,
        role: role.map(str::to_owned),
        control_type,
        unsupported,
    }
}

fn raw_node(
    id: &str,
    role: &str,
    name: &str,
    value: Option<&str>,
    focused: bool,
    is_password: bool,
    action: &str,
) -> RawUiaControlNode {
    RawUiaControlNode {
        id: id.into(),
        role: role.into(),
        name: name.into(),
        value: value.map(str::to_owned),
        bounds: ControlBounds {
            x: 100.0,
            y: 160.0,
            width: 200.0,
            height: 32.0,
        },
        enabled: true,
        focused,
        is_password,
        actions: vec![action.into()],
    }
}

#[test]
fn windows_input_marker_and_wda_fallback_policy_match_spec() {
    assert_eq!(WINDOWS_SYNTHETIC_INPUT_MARKER, 0x4444_5645);

    assert_eq!(
        classify_windows_input_provenance(
            WINDOWS_LLMHF_INJECTED_MASK,
            WINDOWS_LLMHF_INJECTED_MASK,
            WINDOWS_SYNTHETIC_INPUT_MARKER,
        ),
        WindowsInputProvenance::Synthetic
    );
    assert_eq!(
        classify_windows_input_provenance(
            WINDOWS_LLKHF_INJECTED_MASK,
            WINDOWS_LLKHF_INJECTED_MASK,
            WINDOWS_SYNTHETIC_INPUT_MARKER,
        ),
        WindowsInputProvenance::Synthetic
    );
    assert_eq!(
        classify_windows_input_provenance(0, WINDOWS_LLMHF_INJECTED_MASK, 0),
        WindowsInputProvenance::Physical
    );
    assert_eq!(
        classify_windows_input_provenance(0, WINDOWS_LLKHF_INJECTED_MASK, 0x1234),
        WindowsInputProvenance::Physical
    );
    for (flags, mask) in [
        (0x0000_0001, WINDOWS_LLMHF_INJECTED_MASK),
        (0x0000_0002, WINDOWS_LLMHF_INJECTED_MASK),
        (0x0000_0010, WINDOWS_LLKHF_INJECTED_MASK),
    ] {
        assert_eq!(
            classify_windows_input_provenance(flags, mask, 0),
            WindowsInputProvenance::ExternalInjected
        );
    }
    assert!(is_physical_takeover_event(WindowsInputProvenance::Physical));
    assert!(!is_physical_takeover_event(
        WindowsInputProvenance::Synthetic
    ));
    assert!(!is_physical_takeover_event(
        WindowsInputProvenance::ExternalInjected
    ));

    let counters = WindowsHookCounters::new();
    counters.record_mouse(
        WindowsInputProvenance::Synthetic,
        true,
        Some(CursorPoint { x: 10.0, y: 20.0 }),
    );
    counters.record_key(WindowsInputProvenance::Synthetic);
    counters.record_key(WindowsInputProvenance::ExternalInjected);
    let snap0 = counters.snapshot(None, CursorPoint { x: 1.0, y: 2.0 });
    assert_eq!((snap0.mouse_events, snap0.key_events), (0, 0));

    counters.record_mouse(
        WindowsInputProvenance::Physical,
        true,
        Some(CursorPoint { x: 320.0, y: 240.0 }),
    );
    counters.record_key(WindowsInputProvenance::Physical);
    let snap1 = counters.snapshot(None, CursorPoint::default());
    assert_eq!((snap1.mouse_events, snap1.key_events), (1, 1));
    assert_eq!(snap1.cursor, CursorPoint { x: 320.0, y: 240.0 });
    let snap2 = counters.snapshot(
        Some(CursorPoint { x: 800.0, y: 600.0 }),
        CursorPoint::default(),
    );
    assert_eq!(snap2.cursor, CursorPoint { x: 800.0, y: 600.0 });

    assert!(is_virtual_display_adapter(
        "Microsoft Basic Display Adapter",
        "PCI\\VEN_1234&DEV_1111",
        0,
    ));
    assert!(is_virtual_display_adapter(
        "Red Hat VirtIO GPU DOD controller",
        "PCI\\VEN_1AF4&DEV_1050",
        0,
    ));
    assert!(is_virtual_display_adapter(
        "NVIDIA GeForce RTX 4070",
        "PCI\\VEN_10DE&DEV_2786",
        DISPLAY_DEVICE_REMOTE_FLAG,
    ));
    assert!(is_virtual_display_adapter(
        "Mirror Driver",
        "ROOT\\DISPLAY",
        DISPLAY_DEVICE_MIRRORING_FLAG,
    ));
    assert!(!is_virtual_display_adapter(
        "NVIDIA GeForce RTX 4070",
        "PCI\\VEN_10DE&DEV_2786",
        0,
    ));

    let hw = select_windows_capture_plan(
        true,
        false,
        true,
        2,
        true,
        CaptureExclusionMode::NativeVerified,
    );
    assert_eq!(
        (hw.backend, hw.hud_action),
        (
            WindowsCaptureBackend::Wgc,
            WindowsHudCaptureAction::NativeExcluded,
        )
    );
    let virt = select_windows_capture_plan(
        true,
        true,
        true,
        2,
        true,
        CaptureExclusionMode::NativeVerified,
    );
    assert_eq!(
        (virt.backend, virt.hud_action),
        (
            WindowsCaptureBackend::Gdi,
            WindowsHudCaptureAction::HideFallback,
        )
    );
    let unverified = select_windows_capture_plan(
        true,
        false,
        true,
        2,
        false,
        CaptureExclusionMode::NativeVerified,
    );
    assert_eq!(
        (unverified.backend, unverified.hud_action),
        (
            WindowsCaptureBackend::Wgc,
            WindowsHudCaptureAction::HideFallback,
        )
    );
    let hide_mode = select_windows_capture_plan(
        true,
        false,
        true,
        1,
        true,
        CaptureExclusionMode::HideFallback,
    );
    assert_eq!(hide_mode.hud_action, WindowsHudCaptureAction::HideFallback);
    // Window capture (`target_is_single_display = false`) on a virtual adapter MUST still
    // trigger `HideFallback` even when companion reports `NativeVerified`.
    let virt_win = select_windows_capture_plan(
        false,
        true,
        true,
        2,
        true,
        CaptureExclusionMode::NativeVerified,
    );
    assert_eq!(
        (virt_win.backend, virt_win.hud_action),
        (
            WindowsCaptureBackend::Gdi,
            WindowsHudCaptureAction::HideFallback,
        )
    );
    let no_hud = select_windows_capture_plan(
        false,
        false,
        true,
        0,
        false,
        CaptureExclusionMode::Unavailable,
    );
    assert_eq!(
        (no_hud.backend, no_hud.hud_action),
        (
            WindowsCaptureBackend::Gdi,
            WindowsHudCaptureAction::NoHudWindows,
        )
    );
}

#[test]
fn windows_uia_response_filters_password_controls_and_flags_protected_entry() {
    assert_eq!(UIA_HELPER_ARG, "--agistack-uia-helper");

    // ES_PASSWORD (`0x0020`) class filter MUST accept Edit/RichEdit classes only, never
    // unrelated controls where 0x0020 collides (e.g. TVS_SHOWSELALWAYS, BS_LEFTTEXT).
    for edit_cls in [
        "Edit",
        "EDIT",
        "RichEdit",
        "RichEdit20A",
        "RichEdit20W",
        "RICHEDIT50W",
        "RichEditD2DPT",
        "WindowsForms10.EDIT.app.0.141b42a_r7_ad1",
    ] {
        assert!(
            is_win32_edit_class_name(edit_cls),
            "expected '{edit_cls}' to match Win32 Edit/RichEdit class"
        );
    }
    for non_edit_cls in [
        "",
        "SysTreeView32",
        "Button",
        "SysListView32",
        "ComboBox",
        "Static",
        "Chrome_WidgetWin_1",
        "ApplicationFrameWindow",
    ] {
        assert!(
            !is_win32_edit_class_name(non_edit_cls),
            "non-edit class '{non_edit_cls}' must not be tested with ES_PASSWORD"
        );
    }

    let cases = [
        (
            focused_entry(true, true, Some("edit"), Some(50004), false),
            ProtectedEntryState::Protected,
        ),
        (
            focused_entry(true, false, None, None, false),
            ProtectedEntryState::Protected,
        ),
        (
            focused_entry(false, true, Some("PasswordBox"), Some(50004), false),
            ProtectedEntryState::Protected,
        ),
        (
            focused_entry(false, true, Some("edit"), Some(50004), false),
            ProtectedEntryState::Clear,
        ),
        (
            focused_entry(false, false, None, None, false),
            ProtectedEntryState::UnknownFocus,
        ),
        (
            focused_entry(false, false, None, None, true),
            ProtectedEntryState::Unavailable,
        ),
        (
            UiaHelperResponse::Unavailable {
                reason: "uia_init_failed".into(),
            },
            ProtectedEntryState::Unavailable,
        ),
    ];
    for (resp, expected) in cases {
        assert_eq!(classify_uia_focused_entry(&resp), expected);
    }

    let resp = UiaHelperResponse::Controls {
        nodes: vec![
            raw_node(
                "uia:0x100:1",
                "button",
                "Sign In",
                None,
                false,
                false,
                "invoke",
            ),
            raw_node(
                "uia:0x100:2",
                "edit",
                "Password",
                Some("top-secret"),
                true,
                true,
                "set_value",
            ),
            raw_node(
                "uia:0x100:3",
                "PasswordBox",
                "Confirm PIN",
                Some("9999"),
                false,
                false,
                "set_value",
            ),
        ],
        focused_is_password: true,
        truncated: false,
    };
    let (controls, protected_state) =
        process_uia_controls_response(resp).expect("valid UIA controls response");
    assert_eq!(protected_state, ProtectedEntryState::Protected);
    assert_eq!(controls.len(), 1);
    assert_eq!(
        (
            controls[0].id.as_str(),
            controls[0].name.as_str(),
            controls[0].is_password,
        ),
        ("uia:0x100:1", "Sign In", false)
    );

    let req = UiaHelperRequest::ActiveControls {
        window_id: Some("0x2040".into()),
        max_depth: Some(6),
        excluded_hwnds: vec![0x999],
    };
    let mut wire = Vec::new();
    encode_framed_uia_message(&mut wire, &req, MAX_UIA_REQUEST_BYTES).unwrap();
    let decoded: UiaHelperRequest =
        decode_framed_uia_message(&mut Cursor::new(&wire), MAX_UIA_REQUEST_BYTES).unwrap();
    assert_eq!(decoded, req);

    let mut bad_frame = Vec::new();
    bad_frame.extend_from_slice(&((MAX_UIA_REQUEST_BYTES as u32) + 1).to_be_bytes());
    let err = decode_framed_uia_message::<_, UiaHelperRequest>(
        &mut Cursor::new(&bad_frame),
        MAX_UIA_REQUEST_BYTES,
    )
    .expect_err("oversized UIA frame must fail closed");
    assert!(err.contains("exceeds maximum"));
}
