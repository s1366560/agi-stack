//! Native system tray contract (`TrayBackend`), localized menu builder with
//! distinct action IDs preventing stale toggle inversion, 32x32 RGBA icon
//! renderer, and deterministic headless `FakeTrayBackend`.

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "windows")]
pub mod win32;

use std::collections::VecDeque;

use agistack_desktop_surface_protocol::{
    EmergencyStopReason, HostSurfaceTarget, HudMode, LifecycleSnapshot, UiToHostMessage,
    VoiceControlAction,
};
use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Stroke, Transform};

use crate::i18n::UiStrings;
use crate::platform::BackendKind;

/// Distinct menu item IDs preventing stale menu clicks from inverting live
/// voice or plugin enable state.
pub mod menu_ids {
    pub const VOICE_START: &str = "VOICE_START";
    pub const VOICE_STOP: &str = "VOICE_STOP";
    pub const EMERGENCY_STOP: &str = "EMERGENCY_STOP";
    pub const TOGGLE_ENABLE: &str = "TOGGLE_ENABLE";
    pub const TOGGLE_DISABLE: &str = "TOGGLE_DISABLE";
    pub const SHOW_HIDE_PILL: &str = "SHOW_HIDE_PILL";
    pub const OPEN_MAIN: &str = "OPEN_MAIN";
    pub const OPEN_WORKBENCH: &str = "OPEN_WORKBENCH";
    pub const OPEN_SETTINGS: &str = "OPEN_SETTINGS";
    pub const QUIT_STANDBY: &str = "QUIT_STANDBY";
    pub const QUIT_APP: &str = "QUIT_APP";
}

/// Platform-neutral representation of a tray menu entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayMenuItem {
    pub id: Option<&'static str>,
    pub label: String,
    pub enabled: bool,
    pub is_separator: bool,
}

impl TrayMenuItem {
    pub fn header(label: String) -> Self {
        Self {
            id: None,
            label,
            enabled: false,
            is_separator: false,
        }
    }

    pub fn action(id: &'static str, label: &str, enabled: bool) -> Self {
        Self {
            id: Some(id),
            label: label.to_owned(),
            enabled,
            is_separator: false,
        }
    }

    pub fn separator() -> Self {
        Self {
            id: None,
            label: String::new(),
            enabled: false,
            is_separator: true,
        }
    }
}

/// Action produced when resolving a clicked tray menu item against live state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayAction {
    TogglePill,
    Send(UiToHostMessage),
}

/// Builds the localized menu reflecting Active vs. Standby lifecycle state.
pub fn build_tray_menu(snapshot: &LifecycleSnapshot, strings: &UiStrings) -> Vec<TrayMenuItem> {
    let mut items = vec![TrayMenuItem::header(
        strings.tray_header(snapshot.mode, snapshot.enabled),
    )];

    if snapshot.enabled {
        items.push(TrayMenuItem::action(
            menu_ids::SHOW_HIDE_PILL,
            strings.tray_show_hide_pill,
            true,
        ));
        if snapshot.voice_active {
            items.push(TrayMenuItem::action(
                menu_ids::VOICE_STOP,
                strings.tray_voice_stop,
                true,
            ));
        } else {
            items.push(TrayMenuItem::action(
                menu_ids::VOICE_START,
                strings.tray_voice_start,
                true,
            ));
        }
        items.push(TrayMenuItem::action(
            menu_ids::EMERGENCY_STOP,
            strings.tray_emergency_stop,
            true,
        ));
        items.push(TrayMenuItem::separator());
        items.push(TrayMenuItem::action(
            menu_ids::TOGGLE_DISABLE,
            strings.tray_disable_plugin,
            true,
        ));
        items.push(TrayMenuItem::action(
            menu_ids::OPEN_MAIN,
            strings.tray_open_main,
            true,
        ));
        items.push(TrayMenuItem::action(
            menu_ids::OPEN_WORKBENCH,
            strings.tray_open_workbench,
            true,
        ));
        items.push(TrayMenuItem::action(
            menu_ids::OPEN_SETTINGS,
            strings.tray_open_settings,
            true,
        ));
        items.push(TrayMenuItem::separator());
        items.push(TrayMenuItem::action(
            menu_ids::QUIT_APP,
            strings.tray_quit_app,
            true,
        ));
    } else {
        items.push(TrayMenuItem::action(
            menu_ids::TOGGLE_ENABLE,
            strings.tray_enable_plugin,
            true,
        ));
        items.push(TrayMenuItem::action(
            menu_ids::OPEN_MAIN,
            strings.tray_open_main,
            true,
        ));
        items.push(TrayMenuItem::separator());
        items.push(TrayMenuItem::action(
            menu_ids::QUIT_STANDBY,
            strings.tray_quit_standby,
            true,
        ));
        items.push(TrayMenuItem::action(
            menu_ids::QUIT_APP,
            strings.tray_quit_app,
            true,
        ));
    }

    items
}

/// Resolves a clicked menu item ID against the authoritative `LifecycleSnapshot`.
///
/// Distinct `VOICE_START`/`VOICE_STOP` and `TOGGLE_ENABLE`/`TOGGLE_DISABLE` IDs
/// guarantee that stale menu clicks arriving after a state change become
/// harmless no-ops rather than inverting voice or plugin enable state.
pub fn resolve_tray_action(menu_id: &str, snapshot: &LifecycleSnapshot) -> Option<TrayAction> {
    match menu_id {
        menu_ids::VOICE_START => {
            if snapshot.enabled && !snapshot.voice_active {
                Some(TrayAction::Send(UiToHostMessage::VoiceControl {
                    action: VoiceControlAction::Start,
                }))
            } else {
                None
            }
        }
        menu_ids::VOICE_STOP => {
            if snapshot.enabled && snapshot.voice_active {
                Some(TrayAction::Send(UiToHostMessage::VoiceControl {
                    action: VoiceControlAction::Stop,
                }))
            } else {
                None
            }
        }
        menu_ids::EMERGENCY_STOP => Some(TrayAction::Send(UiToHostMessage::EmergencyStop {
            reason: EmergencyStopReason::TrayStop,
        })),
        menu_ids::TOGGLE_ENABLE => {
            if !snapshot.enabled {
                Some(TrayAction::Send(UiToHostMessage::TogglePlugin {
                    enabled: true,
                    expected_patch_revision: snapshot.patch_revision,
                }))
            } else {
                None
            }
        }
        menu_ids::TOGGLE_DISABLE => {
            if snapshot.enabled {
                Some(TrayAction::Send(UiToHostMessage::TogglePlugin {
                    enabled: false,
                    expected_patch_revision: snapshot.patch_revision,
                }))
            } else {
                None
            }
        }
        menu_ids::SHOW_HIDE_PILL => Some(TrayAction::TogglePill),
        menu_ids::OPEN_MAIN => Some(TrayAction::Send(UiToHostMessage::OpenHostSurface {
            target: HostSurfaceTarget::Main,
        })),
        menu_ids::OPEN_WORKBENCH => Some(TrayAction::Send(UiToHostMessage::OpenHostSurface {
            target: HostSurfaceTarget::Workbench,
        })),
        menu_ids::OPEN_SETTINGS => Some(TrayAction::Send(UiToHostMessage::OpenHostSurface {
            target: HostSurfaceTarget::Settings,
        })),
        menu_ids::QUIT_STANDBY => {
            if !snapshot.enabled {
                Some(TrayAction::Send(UiToHostMessage::RequestQuitStandby {}))
            } else {
                None
            }
        }
        menu_ids::QUIT_APP => Some(TrayAction::Send(UiToHostMessage::RequestQuitApp {})),
        _ => None,
    }
}

/// Renders a 32x32 straight-RGBA tray status icon tinted by HUD mode and
/// enabled/standby state.
pub fn render_tray_icon_rgba(mode: HudMode, enabled: bool) -> (u32, u32, Vec<u8>) {
    const SIZE: u32 = 32;
    let mut pixmap = Pixmap::new(SIZE, SIZE).expect("32x32 pixmap allocation");
    let (r, g, b) = if !enabled {
        (148, 163, 184)
    } else {
        match mode {
            HudMode::Listening | HudMode::Acting => (16, 185, 129),
            HudMode::Reviewing | HudMode::Learning => (245, 158, 11),
            HudMode::Trouble => (239, 68, 68),
            HudMode::Reply => (56, 189, 248),
            HudMode::Idle | HudMode::Standby => (148, 163, 184),
        }
    };

    if let Some(outer) = PathBuilder::from_circle(16.0, 16.0, 13.0) {
        let mut bg = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        bg.set_color(Color::from_rgba8(20, 24, 32, 235));
        pixmap.fill_path(&outer, &bg, FillRule::Winding, Transform::identity(), None);

        let mut ring = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        ring.set_color(Color::from_rgba8(r, g, b, 255));
        let stroke = Stroke {
            width: 2.5,
            ..Stroke::default()
        };
        pixmap.stroke_path(&outer, &ring, &stroke, Transform::identity(), None);
    }

    if enabled {
        if let Some(dot) = PathBuilder::from_circle(16.0, 16.0, 6.0) {
            let mut fill = Paint {
                anti_alias: true,
                ..Paint::default()
            };
            fill.set_color(Color::from_rgba8(r, g, b, 255));
            pixmap.fill_path(&dot, &fill, FillRule::Winding, Transform::identity(), None);
        }
    }

    // Convert premultiplied RGBA from tiny-skia to straight RGBA for OS tray APIs.
    let mut rgba = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for px in pixmap.pixels() {
        let c = px.demultiply();
        rgba.extend_from_slice(&[c.red(), c.green(), c.blue(), c.alpha()]);
    }
    (SIZE, SIZE, rgba)
}

/// Platform tray backend implemented by Linux SNI, macOS `NSStatusBar`,
/// Windows `Shell_NotifyIconW`, and headless [`FakeTrayBackend`].
pub trait TrayBackend: Send {
    fn set_event_waker(&mut self, _waker: std::sync::Arc<tokio::sync::Notify>) {}
    fn sync_menu(&mut self, snapshot: &LifecycleSnapshot, strings: &UiStrings);
    fn set_icon_rgba(&mut self, width: u32, height: u32, rgba: &[u8]);
    fn poll_action(&mut self) -> Option<String>;
}

/// Deterministic headless tray backend for CI and unit/E2E testing.
#[derive(Debug, Default)]
pub struct FakeTrayBackend {
    pub menu: Vec<TrayMenuItem>,
    pub last_icon: Option<(u32, u32, Vec<u8>)>,
    pub sync_count: usize,
    pending_actions: VecDeque<String>,
    event_waker: Option<std::sync::Arc<tokio::sync::Notify>>,
}

impl FakeTrayBackend {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub fn push_action(&mut self, menu_id: impl Into<String>) {
        self.pending_actions.push_back(menu_id.into());
        if let Some(waker) = &self.event_waker {
            waker.notify_one();
        }
    }
}

impl TrayBackend for FakeTrayBackend {
    fn set_event_waker(&mut self, waker: std::sync::Arc<tokio::sync::Notify>) {
        self.event_waker = Some(waker);
    }

    fn sync_menu(&mut self, snapshot: &LifecycleSnapshot, strings: &UiStrings) {
        self.menu = build_tray_menu(snapshot, strings);
        self.sync_count += 1;
    }

    fn set_icon_rgba(&mut self, width: u32, height: u32, rgba: &[u8]) {
        self.last_icon = Some((width, height, rgba.to_vec()));
    }

    fn poll_action(&mut self) -> Option<String> {
        self.pending_actions.pop_front()
    }
}

/// Instantiates the tray backend for the selected runtime backend kind.
pub fn create_tray_backend(kind: BackendKind) -> Box<dyn TrayBackend> {
    if kind == BackendKind::Fake {
        return Box::new(FakeTrayBackend::new());
    }
    #[cfg(target_os = "linux")]
    {
        Box::new(linux::LinuxTrayBackend::start())
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(macos::MacosTrayBackend::start())
    }
    #[cfg(target_os = "windows")]
    {
        Box::new(win32::Win32TrayBackend::start())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        Box::new(FakeTrayBackend::new())
    }
}

#[cfg(test)]
mod tests;
