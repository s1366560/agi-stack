//! Platform surface abstraction (`SurfaceBackend`), deterministic headless
//! `FakeBackend`, and `--backend fake` JSONL test-control driver.
//!
//! Task 7 drops Linux (X11/Wayland), macOS (AppKit/IME), and Win32 (Layered)
//! backends directly behind [`SurfaceBackend`] and [`create_surface_backend`].

#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "linux")]
pub mod wayland;
#[cfg(target_os = "windows")]
pub mod win32;
#[cfg(target_os = "linux")]
pub mod x11;

use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Arc;

use agistack_desktop_surface_protocol::{
    CaptureExclusionMode, DisplayRect, NativeWindowHandle, UiSurfaceCapabilities, WindowRole,
};
use serde::Deserialize;
use serde_json::Value;
use tiny_skia::Pixmap;
use tokio::sync::Notify;

use crate::i18n::UiStrings;
use crate::render::approval::RenderedApproval;
use crate::render::panel::RenderedPanel;
use crate::render::pill::RenderedPill;
use crate::state::UiState;

/// Pure probe inputs describing the active Linux desktop session.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinuxSessionProbe {
    pub wayland_display: bool,
    pub x11_display: bool,
    pub has_wlr_layer_shell: bool,
}

/// Deterministic Linux display backend decision for `--backend auto`.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxDisplayChoice {
    WaylandLayerShell,
    X11 { via_xwayland: bool },
    TrayOnlyUnavailable,
}

/// Selects the Linux surface backend from probed Wayland / X11 session state:
/// - Wayland with `zwlr_layer_shell_v1` -> native Wayland layer-shell.
/// - GNOME Wayland (lacking `zwlr_layer_shell_v1`) with `DISPLAY` -> XWayland X11 fallback.
/// - Pure Wayland without `zwlr_layer_shell_v1` and without `DISPLAY`, or headless -> Tray-only fail-closed.
#[cfg(any(target_os = "linux", test))]
pub fn select_linux_display_backend(probe: LinuxSessionProbe) -> LinuxDisplayChoice {
    if probe.wayland_display && probe.has_wlr_layer_shell {
        LinuxDisplayChoice::WaylandLayerShell
    } else if probe.wayland_display && probe.x11_display {
        LinuxDisplayChoice::X11 { via_xwayland: true }
    } else if !probe.wayland_display && probe.x11_display {
        LinuxDisplayChoice::X11 {
            via_xwayland: false,
        }
    } else {
        LinuxDisplayChoice::TrayOnlyUnavailable
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn has_linux_dbus_session() -> bool {
    std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|v| !v.is_empty())
}

/// Enters the platform main-thread event loop when required by the OS.
///
/// On macOS (`--backend auto`), `NSApplication` owns the process main thread
/// while `run` (Tokio runtime + IPC client) executes on a dedicated worker
/// thread. On Linux, Windows, and `--backend fake`, `run` executes directly.
pub fn run_platform_main<T: Send + 'static>(
    kind: BackendKind,
    run: impl FnOnce() -> T + Send + 'static,
) -> T {
    #[cfg(target_os = "macos")]
    {
        if kind == BackendKind::Auto {
            return macos::appkit::run_with_appkit(run);
        }
    }
    let _ = kind;
    run()
}

/// Converts physical display dimensions into logical `DisplayRect` units so
/// `render_overlay` (which multiplies by `scale_factor`) never double-scales.
#[cfg(any(target_os = "linux", target_os = "windows", test))]
pub fn logical_display_dimensions(phys_w: u32, phys_h: u32, scale_factor: f64) -> (u32, u32) {
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor.clamp(1.0, 4.0)
    } else {
        1.0
    };
    let lw = (f64::from(phys_w) / scale).round().max(1.0) as u32;
    let lh = (f64::from(phys_h) / scale).round().max(1.0) as u32;
    (lw, lh)
}

/// Converts a physical display origin into logical `DisplayRect` coordinates.
#[cfg(any(target_os = "windows", test))]
pub fn logical_display_origin(phys_x: i32, phys_y: i32, scale_factor: f64) -> (i32, i32) {
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor.clamp(1.0, 4.0)
    } else {
        1.0
    };
    (
        (f64::from(phys_x) / scale).round() as i32,
        (f64::from(phys_y) / scale).round() as i32,
    )
}

/// Selected UI surface backend mode (`--backend auto|fake`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    Auto,
    Fake,
}

/// Platform-neutral user interaction events polled from the native window loop.
#[derive(Debug, Clone, PartialEq)]
pub enum SurfaceEvent {
    PillClick { x: f32, y: f32 },
    PanelClick { x: f32, y: f32 },
    ApprovalClick { x: f32, y: f32 },
    ApprovalScroll { delta_y: f32 },
    ApprovalHotkeyApprove,
    ApprovalHotkeyDeny,
    ImePreedit(String),
    ImeCancelPreedit,
    ImeCommit(String),
    ImeBackspace,
    ImeDeleteForward,
    ImeCursorLeft,
    ImeCursorRight,
    ImeCursorHome,
    ImeCursorEnd,
    ImeHistoryPrev,
    ImeHistoryNext,
    ImeSubmit { reset_session: bool },
    EscapePressed { double_escape: bool },
    HotkeyTriggered(String),
    WindowHandlesChanged,
    CloseRequested,
}

/// Native windowing and compositor presentation contract.
pub trait SurfaceBackend: Send {
    fn platform_name(&self) -> &'static str;
    fn capabilities(&self) -> UiSurfaceCapabilities;
    fn scale_factor(&self) -> f32 {
        1.0
    }
    fn displays(&self) -> Vec<DisplayRect>;
    fn set_event_waker(&mut self, _waker: Arc<Notify>) {}
    fn apply_state(&mut self, state: &UiState, strings: &UiStrings);
    fn render_pill(&mut self, rendered: &RenderedPill);
    fn render_panel(&mut self, rendered: &RenderedPanel);
    fn render_overlay(&mut self, display_id: &str, pixmap: &Pixmap);
    fn render_approval(&mut self, rendered: &RenderedApproval);
    fn clear_hud_for_recording_sync(&mut self, cleared_pill: Option<&RenderedPill>);
    fn window_handles(&self) -> Vec<NativeWindowHandle>;
    fn capture_exclusion_mode(&self) -> CaptureExclusionMode;
    fn poll_events(&mut self) -> Vec<SurfaceEvent>;
}

/// Recorded geometry of the latest surface frame presented to [`FakeBackend`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RenderedSurfaceMetrics {
    pub physical_size: (u32, u32),
    pub logical_size: (u32, u32),
    pub corner_radius_px: f32,
}

/// Deterministic headless surface backend for CI and integration tests without
/// requiring X11, Wayland, AppKit, or Win32 display servers.
#[derive(Debug)]
pub struct FakeBackend {
    platform: &'static str,
    capabilities: UiSurfaceCapabilities,
    capture_exclusion: CaptureExclusionMode,
    displays: Vec<DisplayRect>,
    handles: Vec<NativeWindowHandle>,
    pub apply_count: usize,
    pub recording_clear_count: usize,
    pub approval_render_count: usize,
    pub last_pill: Option<RenderedSurfaceMetrics>,
    pub last_panel: Option<RenderedSurfaceMetrics>,
    pub last_approval: Option<(RenderedSurfaceMetrics, bool, bool)>,
    pub overlay_sizes: HashMap<String, (u32, u32)>,
    pub overlay_non_zero_pixels: HashMap<String, usize>,
    pending_events: VecDeque<SurfaceEvent>,
    event_waker: Option<Arc<Notify>>,
}

impl Default for FakeBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeBackend {
    /// Creates a full-capability headless `FakeBackend` with deterministic
    /// synthetic native window handles (`1001..=1004`).
    pub fn new() -> Self {
        Self {
            platform: "fake-headless",
            capabilities: UiSurfaceCapabilities {
                pill: true,
                overlay: true,
                approval: true,
                tray: true,
                global_hotkeys: true,
                inline_ime: true,
                capture_exclusion: CaptureExclusionMode::NativeVerified,
            },
            capture_exclusion: CaptureExclusionMode::NativeVerified,
            displays: vec![DisplayRect {
                display_id: "fake-display-0".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_factor: 1.0,
                primary: true,
            }],
            handles: vec![
                NativeWindowHandle {
                    role: WindowRole::Pill,
                    native_id: 1001,
                    display_id: Some("fake-display-0".into()),
                },
                NativeWindowHandle {
                    role: WindowRole::Panel,
                    native_id: 1002,
                    display_id: Some("fake-display-0".into()),
                },
                NativeWindowHandle {
                    role: WindowRole::Canvas,
                    native_id: 1003,
                    display_id: Some("fake-display-0".into()),
                },
                NativeWindowHandle {
                    role: WindowRole::Approval,
                    native_id: 1004,
                    display_id: Some("fake-display-0".into()),
                },
            ],
            apply_count: 0,
            recording_clear_count: 0,
            approval_render_count: 0,
            last_pill: None,
            last_panel: None,
            last_approval: None,
            overlay_sizes: HashMap::new(),
            overlay_non_zero_pixels: HashMap::new(),
            pending_events: VecDeque::new(),
            event_waker: None,
        }
    }

    /// Creates a fail-closed headless or Tray-only fallback (`approval == false`,
    /// `pill == false`) so `ConsentPromptOpen` immediately replies
    /// `confirmation_unavailable`.
    pub fn new_unavailable() -> Self {
        Self::new_tray_only(current_os_platform_name(), false)
    }

    /// Creates a Tray-only / unavailable surface backend with explicit platform
    /// label and tray availability while keeping visual surfaces & approval
    /// disabled (`pill == false`, `approval == false`).
    pub fn new_tray_only(platform: &'static str, tray_available: bool) -> Self {
        Self {
            platform,
            capabilities: UiSurfaceCapabilities {
                pill: false,
                overlay: false,
                approval: false,
                tray: tray_available,
                global_hotkeys: false,
                inline_ime: false,
                capture_exclusion: CaptureExclusionMode::Unavailable,
            },
            capture_exclusion: CaptureExclusionMode::Unavailable,
            displays: Vec::new(),
            handles: Vec::new(),
            apply_count: 0,
            recording_clear_count: 0,
            approval_render_count: 0,
            last_pill: None,
            last_panel: None,
            last_approval: None,
            overlay_sizes: HashMap::new(),
            overlay_non_zero_pixels: HashMap::new(),
            pending_events: VecDeque::new(),
            event_waker: None,
        }
    }

    #[cfg(test)]
    pub fn push_event(&mut self, event: SurfaceEvent) {
        self.pending_events.push_back(event);
        if let Some(waker) = &self.event_waker {
            waker.notify_one();
        }
    }
}

impl SurfaceBackend for FakeBackend {
    fn platform_name(&self) -> &'static str {
        self.platform
    }

    fn capabilities(&self) -> UiSurfaceCapabilities {
        self.capabilities.clone()
    }

    fn displays(&self) -> Vec<DisplayRect> {
        self.displays.clone()
    }

    fn set_event_waker(&mut self, waker: Arc<Notify>) {
        self.event_waker = Some(waker);
    }

    fn apply_state(&mut self, state: &UiState, _strings: &UiStrings) {
        self.apply_count += 1;
        if !state.overlay.display_bounds.is_empty() {
            self.displays = state.overlay.display_bounds.clone();
        }
    }

    fn render_pill(&mut self, rendered: &RenderedPill) {
        self.last_pill = Some(RenderedSurfaceMetrics {
            physical_size: (rendered.pixmap.width(), rendered.pixmap.height()),
            logical_size: (rendered.logical_width, rendered.logical_height),
            corner_radius_px: rendered.corner_radius_px,
        });
    }

    fn render_panel(&mut self, rendered: &RenderedPanel) {
        self.last_panel = Some(RenderedSurfaceMetrics {
            physical_size: (rendered.pixmap.width(), rendered.pixmap.height()),
            logical_size: (rendered.logical_width, rendered.logical_height),
            corner_radius_px: rendered.corner_radius_px,
        });
    }

    fn render_overlay(&mut self, display_id: &str, pixmap: &Pixmap) {
        self.overlay_sizes
            .insert(display_id.to_owned(), (pixmap.width(), pixmap.height()));
        let non_zero = pixmap.pixels().iter().filter(|p| p.alpha() > 0).count();
        self.overlay_non_zero_pixels
            .insert(display_id.to_owned(), non_zero);
    }

    fn render_approval(&mut self, rendered: &RenderedApproval) {
        let metrics = RenderedSurfaceMetrics {
            physical_size: (rendered.pixmap.width(), rendered.pixmap.height()),
            logical_size: (rendered.logical_width, rendered.logical_height),
            corner_radius_px: rendered.corner_radius_px,
        };
        self.approval_render_count += 1;
        self.last_approval = Some((metrics, rendered.approve_enabled, rendered.preview_decoded));
    }

    fn clear_hud_for_recording_sync(&mut self, cleared_pill: Option<&RenderedPill>) {
        self.recording_clear_count += 1;
        if let Some(pill) = cleared_pill {
            self.render_pill(pill);
        }
    }

    fn window_handles(&self) -> Vec<NativeWindowHandle> {
        self.handles.clone()
    }

    fn capture_exclusion_mode(&self) -> CaptureExclusionMode {
        self.capture_exclusion
    }

    fn poll_events(&mut self) -> Vec<SurfaceEvent> {
        self.pending_events.drain(..).collect()
    }
}

/// Instantiates the surface backend for `kind`.
pub fn create_surface_backend(kind: BackendKind) -> Box<dyn SurfaceBackend> {
    if kind == BackendKind::Fake {
        return Box::new(FakeBackend::new());
    }

    #[cfg(target_os = "linux")]
    {
        create_linux_auto_backend()
    }
    #[cfg(target_os = "macos")]
    {
        match macos::MacosBackend::connect() {
            Ok(backend) => Box::new(backend),
            Err(_) => Box::new(FakeBackend::new_unavailable()),
        }
    }
    #[cfg(target_os = "windows")]
    {
        match win32::Win32Backend::connect() {
            Ok(backend) => Box::new(backend),
            Err(_) => Box::new(FakeBackend::new_unavailable()),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        Box::new(FakeBackend::new_unavailable())
    }
}

#[cfg(target_os = "linux")]
fn create_linux_auto_backend() -> Box<dyn SurfaceBackend> {
    let wayland_display = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let x11_display = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
    let has_wlr_layer_shell = if wayland_display {
        wayland::probe_wlr_layer_shell()
    } else {
        false
    };
    let probe = LinuxSessionProbe {
        wayland_display,
        x11_display,
        has_wlr_layer_shell,
    };
    let dbus_tray = has_linux_dbus_session();

    let tray_only_fallback = |wayland_session: bool| -> Box<dyn SurfaceBackend> {
        if !wayland_session && !dbus_tray {
            Box::new(FakeBackend::new_unavailable())
        } else {
            Box::new(FakeBackend::new_tray_only(
                if wayland_session {
                    "linux-wayland-tray-only"
                } else {
                    "linux-headless"
                },
                dbus_tray,
            ))
        }
    };

    match select_linux_display_backend(probe) {
        LinuxDisplayChoice::WaylandLayerShell => match wayland::WaylandBackend::connect() {
            Ok(backend) => Box::new(backend),
            Err(_) if probe.x11_display => match x11::X11Backend::connect(true) {
                Ok(backend) => Box::new(backend),
                Err(_) => tray_only_fallback(true),
            },
            Err(_) => tray_only_fallback(true),
        },
        LinuxDisplayChoice::X11 { via_xwayland } => match x11::X11Backend::connect(via_xwayland) {
            Ok(backend) => Box::new(backend),
            Err(_) => tray_only_fallback(via_xwayland),
        },
        LinuxDisplayChoice::TrayOnlyUnavailable => tray_only_fallback(probe.wayland_display),
    }
}

fn current_os_platform_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos-headless"
    } else if cfg!(target_os = "windows") {
        "windows-headless"
    } else {
        "linux-headless"
    }
}

/// Test-only JSONL commands strictly gated behind `--backend fake`.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum FakeControlCommand {
    PillClickButton {
        target: String,
    },
    PanelClickButton {
        target: String,
    },
    TrayClick {
        menu_id: String,
    },
    Escape {
        #[serde(default)]
        double_escape: bool,
    },
    HotkeyTriggered {
        hotkey_id: String,
    },
    ImeSubmit {
        text: String,
        #[serde(default)]
        reset_session: bool,
    },
    ImeBackspace,
    ImeCancelPreedit,
    ApprovalScroll {
        delta_y: f32,
    },
    ApprovalVerdict {
        approved: bool,
    },
    ApprovalHotkey {
        approved: bool,
    },
    WindowHandlesChanged,
    CloseRequested,
}

/// File-backed JSONL control/event driver active ONLY under `--backend fake`.
#[derive(Debug)]
pub struct FakeControlDriver {
    commands_path: Option<PathBuf>,
    commands_offset: u64,
    partial_line: String,
    events_path: Option<PathBuf>,
}

impl FakeControlDriver {
    pub fn new(commands_path: Option<PathBuf>, events_path: Option<PathBuf>) -> Self {
        Self {
            commands_path,
            commands_offset: 0,
            partial_line: String::new(),
            events_path,
        }
    }

    pub fn has_commands_source(&self) -> bool {
        self.commands_path.is_some()
    }

    pub fn poll_commands(&mut self) -> Vec<FakeControlCommand> {
        let Some(path) = self.commands_path.as_ref() else {
            return Vec::new();
        };
        let Ok(mut file) = File::open(path) else {
            return Vec::new();
        };
        if file.seek(SeekFrom::Start(self.commands_offset)).is_err() {
            return Vec::new();
        }
        let mut chunk = String::new();
        let Ok(read_bytes) = file.read_to_string(&mut chunk) else {
            return Vec::new();
        };
        if read_bytes == 0 {
            return Vec::new();
        }
        self.commands_offset = self.commands_offset.saturating_add(read_bytes as u64);
        self.partial_line.push_str(&chunk);

        let mut parsed = Vec::new();
        while let Some(newline_pos) = self.partial_line.find('\n') {
            let line: String = self.partial_line.drain(..=newline_pos).collect();
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(cmd) = serde_json::from_str::<FakeControlCommand>(trimmed) {
                parsed.push(cmd);
            }
        }
        parsed
    }

    pub fn record_event(&self, value: &Value) {
        let Some(path) = self.events_path.as_ref() else {
            return;
        };
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(file, "{value}");
            let _ = file.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fake_backend_reports_verified_capabilities_and_synthetic_handles() {
        let mut backend = FakeBackend::new();
        assert_eq!(backend.platform_name(), "fake-headless");
        assert_eq!(
            backend.capture_exclusion_mode(),
            CaptureExclusionMode::NativeVerified
        );
        assert_eq!(backend.window_handles().len(), 4);
        backend.push_event(SurfaceEvent::EscapePressed {
            double_escape: false,
        });
        assert_eq!(backend.poll_events().len(), 1);
        assert!(backend.poll_events().is_empty());
    }

    #[test]
    fn wayland_without_layer_shell_falls_back_to_xwayland_or_tray_only_fail_closed() {
        use std::time::Instant;

        use agistack_desktop_surface_protocol::{
            BootstrapConfig, ConsentInputProvenance, HostToUiMessage, UiToHostMessage,
        };

        use crate::state::HostMessageEffect;

        // 1. Wayland with zwlr_layer_shell_v1 -> native Wayland layer-shell.
        assert_eq!(
            select_linux_display_backend(LinuxSessionProbe {
                wayland_display: true,
                x11_display: true,
                has_wlr_layer_shell: true,
            }),
            LinuxDisplayChoice::WaylandLayerShell
        );

        // 2. GNOME Wayland (no zwlr_layer_shell_v1) with XWayland DISPLAY -> X11 fallback.
        assert_eq!(
            select_linux_display_backend(LinuxSessionProbe {
                wayland_display: true,
                x11_display: true,
                has_wlr_layer_shell: false,
            }),
            LinuxDisplayChoice::X11 { via_xwayland: true }
        );

        // 3. Pure Wayland without zwlr_layer_shell_v1 and without DISPLAY -> Tray-only fail closed.
        let choice = select_linux_display_backend(LinuxSessionProbe {
            wayland_display: true,
            x11_display: false,
            has_wlr_layer_shell: false,
        });
        assert_eq!(choice, LinuxDisplayChoice::TrayOnlyUnavailable);

        // Verify tray-only unavailable backend fails closed on ConsentPromptOpen.
        let tray_only = FakeBackend::new_unavailable();
        let caps = tray_only.capabilities();
        assert!(!caps.pill);
        assert!(!caps.approval);

        let bootstrap = BootstrapConfig {
            protocol_version: 1,
            endpoint: "/tmp/test.sock".into(),
            nonce: "0".repeat(64),
            plugin_id: "agistack.opensky".into(),
            locale: "en".into(),
            initial_enabled: true,
        };
        let mut state = UiState::from_bootstrap(&bootstrap);
        state.set_capabilities(&caps);
        let effect = state.apply_host_message(
            HostToUiMessage::ConsentPromptOpen {
                request_id: "req-gnome-pure-wayland".into(),
                generation: 1,
                title: "Confirm Click".into(),
                summary: "Click submit".into(),
                action_kind: "click".into(),
                preview_png_base64: None,
                requires_scroll: false,
                timeout_ms: 30_000,
            },
            Instant::now(),
        );
        assert_eq!(
            effect,
            HostMessageEffect::ConsentUnavailable {
                request_id: "req-gnome-pure-wayland".into(),
            }
        );

        // Mirror main.rs ConsentUnavailable handling -> deterministic fail-closed verdict.
        let verdict = match effect {
            HostMessageEffect::ConsentUnavailable { request_id } => {
                UiToHostMessage::ConsentVerdict {
                    request_id,
                    approved: false,
                    reason: Some("confirmation_unavailable".into()),
                    elapsed_ms: 0,
                    scroll_reached_bottom: false,
                    input_provenance: ConsentInputProvenance::PhysicalClick,
                }
            }
            other => panic!("expected ConsentUnavailable, got {other:?}"),
        };
        assert_eq!(
            verdict,
            UiToHostMessage::ConsentVerdict {
                request_id: "req-gnome-pure-wayland".into(),
                approved: false,
                reason: Some("confirmation_unavailable".into()),
                elapsed_ms: 0,
                scroll_reached_bottom: false,
                input_provenance: ConsentInputProvenance::PhysicalClick,
            }
        );
    }

    #[test]
    fn hidpi_logical_display_conversion_avoids_double_scaling() {
        // 3840x2160 physical @ 2.0x -> 1920x1080 logical (so render_overlay * 2.0 = 3840x2160).
        assert_eq!(logical_display_dimensions(3840, 2160, 2.0), (1920, 1080));
        // 2880x1800 physical @ 1.5x -> 1920x1200 logical.
        assert_eq!(logical_display_dimensions(2880, 1800, 1.5), (1920, 1200));
        // Non-finite or zero scale safely falls back to 1.0x.
        assert_eq!(logical_display_dimensions(1920, 1080, 0.0), (1920, 1080));
        assert_eq!(
            logical_display_dimensions(1920, 1080, f64::NAN),
            (1920, 1080)
        );
        assert_eq!(logical_display_origin(3840, 0, 2.0), (1920, 0));
    }
}
