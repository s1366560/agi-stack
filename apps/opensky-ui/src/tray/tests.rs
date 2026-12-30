//! Unit tests for localized tray menus, distinct menu ID stale-click
//! protection, 32x32 icon rendering, and `FakeTrayBackend`.

use agistack_desktop_surface_protocol::{
    HudMode, LifecycleSnapshot, UiToHostMessage, VoiceControlAction,
};

use super::*;
use crate::i18n::strings_for;

fn sample_snapshot(enabled: bool, voice_active: bool) -> LifecycleSnapshot {
    LifecycleSnapshot {
        plugin_id: "agistack.opensky".into(),
        installed: true,
        enabled,
        generation: Some(1),
        mode: if !enabled {
            HudMode::Standby
        } else if voice_active {
            HudMode::Listening
        } else {
            HudMode::Idle
        },
        voice_active,
        voice_muted: false,
        sharing: None,
        realtime_available: true,
        model_available: true,
        window_locked: false,
        locked_window_title: None,
        hotkey: None,
        locale: "en".into(),
        show_overlay_marks: true,
        patch_revision: Some(4),
        standby_notice: None,
    }
}

#[test]
fn distinct_tray_menu_ids_prevent_stale_voice_toggle_inversion() {
    let strings = strings_for("en");
    let idle_snap = sample_snapshot(true, false);
    let active_snap = sample_snapshot(true, true);
    let standby_snap = sample_snapshot(false, false);

    let idle_menu = build_tray_menu(&idle_snap, strings);
    assert!(idle_menu
        .iter()
        .any(|i| i.id == Some(menu_ids::VOICE_START)));
    assert!(!idle_menu.iter().any(|i| i.id == Some(menu_ids::VOICE_STOP)));
    assert!(idle_menu
        .iter()
        .any(|i| i.id == Some(menu_ids::TOGGLE_DISABLE)));

    let active_menu = build_tray_menu(&active_snap, strings);
    assert!(active_menu
        .iter()
        .any(|i| i.id == Some(menu_ids::VOICE_STOP)));
    assert!(!active_menu
        .iter()
        .any(|i| i.id == Some(menu_ids::VOICE_START)));

    assert_eq!(
        resolve_tray_action(menu_ids::VOICE_START, &active_snap),
        None
    );
    assert_eq!(resolve_tray_action(menu_ids::VOICE_STOP, &idle_snap), None);
    assert_eq!(
        resolve_tray_action(menu_ids::VOICE_START, &idle_snap),
        Some(TrayAction::Send(UiToHostMessage::VoiceControl {
            action: VoiceControlAction::Start,
        }))
    );
    assert_eq!(
        resolve_tray_action(menu_ids::VOICE_STOP, &active_snap),
        Some(TrayAction::Send(UiToHostMessage::VoiceControl {
            action: VoiceControlAction::Stop,
        }))
    );

    assert_eq!(
        resolve_tray_action(menu_ids::TOGGLE_ENABLE, &idle_snap),
        None
    );
    assert_eq!(
        resolve_tray_action(menu_ids::TOGGLE_DISABLE, &standby_snap),
        None
    );
    assert_eq!(
        resolve_tray_action(menu_ids::QUIT_STANDBY, &idle_snap),
        None
    );

    let standby_menu = build_tray_menu(&standby_snap, strings);
    assert!(standby_menu
        .iter()
        .any(|i| i.id == Some(menu_ids::TOGGLE_ENABLE)));
    assert!(standby_menu
        .iter()
        .any(|i| i.id == Some(menu_ids::QUIT_STANDBY)));
    assert!(standby_menu
        .iter()
        .any(|i| i.id == Some(menu_ids::QUIT_APP)));
    assert_eq!(
        resolve_tray_action(menu_ids::QUIT_STANDBY, &standby_snap),
        Some(TrayAction::Send(UiToHostMessage::RequestQuitStandby {}))
    );
    assert_eq!(
        resolve_tray_action(menu_ids::QUIT_APP, &standby_snap),
        Some(TrayAction::Send(UiToHostMessage::RequestQuitApp {}))
    );

    let mut tray = FakeTrayBackend::new();
    tray.sync_menu(&idle_snap, strings);
    assert_eq!(tray.sync_count, 1);
    let (w, h, rgba) = render_tray_icon_rgba(HudMode::Listening, true);
    tray.set_icon_rgba(w, h, &rgba);
    assert_eq!((w, h), (32, 32));
    assert_eq!(rgba.len(), 32 * 32 * 4);
    assert_eq!(rgba[3], 0, "corner pixel should be transparent");
    assert!(rgba[((16 * 32 + 16) * 4) + 3] > 0);
    tray.push_action(menu_ids::EMERGENCY_STOP);
    assert_eq!(
        tray.poll_action().as_deref(),
        Some(menu_ids::EMERGENCY_STOP)
    );
}
