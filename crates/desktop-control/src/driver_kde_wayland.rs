//! Linux KDE Plasma Wayland desktop driver (`org.kde.KWin.ScreenShot2` via
//! async `zbus` over a sealed `pipe2` fd + shared `zbus` AT-SPI2 + opt-in
//! bus-verified `evdev` physical monitor).
//!
//! Native Wayland actuation remains explicitly capability-gated / fail-closed
//! (`input_available: false`) until hardware `t2 - t0` verification passes.

#[path = "driver_kde_wayland_dbus.rs"]
mod dbus;

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use agistack_runtime::DesktopMouseButton;
use async_trait::async_trait;
use serde_json::{json, Value};

use crate::atspi::AtspiClient;
use crate::clipboard::ClipboardSnapshot;
use crate::driver::{
    AppLaunchAllowlist, CapturedFrame, CursorPoint, DesktopControlNode, DesktopNativeDriver,
    DisplayInfo, DriverCapabilities, DriverDiagnostics, ForegroundWindowIdentity,
    HardwareActivityCounters, WindowInfo, WindowLockState,
};
use crate::linux_detect::{
    correlate_clipboard_marker, EnvSnapshot, LinuxCommandRunner, SystemLinuxCommandRunner,
    KDE_WAYLAND_ENV_ALLOWLIST, WAYLAND_CLIPBOARD_TEXT_MIME,
};
use crate::linux_evdev::EvdevPhysicalMonitor;
use crate::protected_entry::ProtectedEntryState;

pub use self::dbus::DbusKdeScreenshotBackend;
use self::dbus::{decode_kwin_raw_frame, encode_kwin_captured_frame};

pub const KWIN_SCREENSHOT2_SERVICE: &str = "org.kde.KWin";
pub const KWIN_SCREENSHOT2_PATH: &str = "/org/kde/KWin/ScreenShot2";
pub const KWIN_SCREENSHOT2_INTERFACE: &str = "org.kde.KWin.ScreenShot2";
pub const KDE_WAYLAND_ACTUATION_GATED: &str = "kde_wayland_actuation_gated";

pub const QIMAGE_FORMAT_RGB32: u32 = 4;
pub const QIMAGE_FORMAT_ARGB32: u32 = 5;
pub const QIMAGE_FORMAT_ARGB32_PREMULTIPLIED: u32 = 6;
pub const QIMAGE_FORMAT_RGBX8888: u32 = 16;
pub const QIMAGE_FORMAT_RGBA8888: u32 = 17;
pub const QIMAGE_FORMAT_RGBA8888_PREMULTIPLIED: u32 = 18;

const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(2);

/// Raw pixel geometry metadata returned by `org.kde.KWin.ScreenShot2`.
#[derive(Debug, Clone, PartialEq)]
pub struct KdeScreenshotMetadata {
    pub format: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub scale: f64,
}

/// Raw frame returned by a [`KdeScreenshotBackend`] implementation prior to
/// QImage format conversion and PNG/JPEG encoding.
#[derive(Debug, Clone, PartialEq)]
pub struct KdeRawScreenshot {
    pub meta: KdeScreenshotMetadata,
    pub pixels: Vec<u8>,
}

/// Injectable backend trait for `org.kde.KWin.ScreenShot2` capture.
#[async_trait]
pub trait KdeScreenshotBackend: Send + Sync {
    async fn probe_available(&self) -> bool;
    async fn capture_workspace(&self) -> Result<KdeRawScreenshot, String>;
    async fn capture_screen(&self, screen_name: &str) -> Result<KdeRawScreenshot, String>;
    async fn capture_active_window(&self) -> Result<KdeRawScreenshot, String>;
}

struct KdeState {
    locked_window_id: Option<String>,
    clipboard_ownership: Option<(String, String)>,
    allowlist: AppLaunchAllowlist,
}

/// Linux KDE Plasma Wayland driver using `org.kde.KWin.ScreenShot2`,
/// shared `zbus` AT-SPI2, and opt-in bus-verified `evdev` physical monitoring.
pub struct KdeWaylandDriver {
    env: EnvSnapshot,
    screenshot: Arc<dyn KdeScreenshotBackend>,
    runner: Arc<dyn LinuxCommandRunner>,
    atspi: AtspiClient,
    evdev: Arc<EvdevPhysicalMonitor>,
    state: StdMutex<KdeState>,
}

impl KdeWaylandDriver {
    pub fn new(env: EnvSnapshot) -> Self {
        let screenshot: Arc<dyn KdeScreenshotBackend> =
            Arc::new(DbusKdeScreenshotBackend::new(env.clone()));
        Self::with_backends(
            env,
            screenshot,
            Arc::new(SystemLinuxCommandRunner::new()),
            AtspiClient::new(),
            Arc::new(EvdevPhysicalMonitor::from_env()),
        )
    }

    pub fn with_backends(
        env: EnvSnapshot,
        screenshot: Arc<dyn KdeScreenshotBackend>,
        runner: Arc<dyn LinuxCommandRunner>,
        atspi: AtspiClient,
        evdev: Arc<EvdevPhysicalMonitor>,
    ) -> Self {
        Self {
            env,
            screenshot,
            runner,
            atspi,
            evdev,
            state: StdMutex::new(KdeState {
                locked_window_id: None,
                clipboard_ownership: None,
                allowlist: AppLaunchAllowlist::default_platform(),
            }),
        }
    }

    fn has_session(&self) -> bool {
        self.env
            .wayland_display
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    }

    fn kde_env(&self) -> Vec<(String, String)> {
        self.env.allowlisted_env(KDE_WAYLAND_ENV_ALLOWLIST)
    }

    fn actuation_gated_err(op: &str) -> String {
        format!(
            "{KDE_WAYLAND_ACTUATION_GATED}: native Wayland actuation is disabled on kde-wayland until hardware t2 - t0 passes (blocked '{op}')"
        )
    }

    fn record_clipboard_ownership(&self, text: &str, marker: Option<&str>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.clipboard_ownership = marker.map(|m| (text.to_string(), m.to_string()));
    }

    fn resolve_clipboard_ownership(&self, live_text: Option<&str>) -> Option<String> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let matched = correlate_clipboard_marker(live_text, st.clipboard_ownership.as_ref());
        if matched.is_none() {
            st.clipboard_ownership = None;
        }
        matched
    }
}

#[async_trait]
impl DesktopNativeDriver for KdeWaylandDriver {
    fn platform(&self) -> &'static str {
        "linux"
    }

    fn driver_kind(&self) -> &'static str {
        "kde-wayland"
    }

    fn supports_cursor_borrow(&self) -> bool {
        false
    }

    async fn protected_entry_state(&self) -> ProtectedEntryState {
        if !self.atspi.endpoint_likely_available() {
            return ProtectedEntryState::Unavailable;
        }
        self.atspi.focused_protected_entry_state_for_pid(None).await
    }

    async fn mouse_move(&self, _x: f64, _y: f64) -> Result<(), String> {
        Err(Self::actuation_gated_err("mouse_move"))
    }

    async fn mouse_click(
        &self,
        _x: f64,
        _y: f64,
        _button: DesktopMouseButton,
        _clicks: u8,
        _modifiers: &[String],
    ) -> Result<(), String> {
        Err(Self::actuation_gated_err("mouse_click"))
    }

    async fn mouse_click_in_place(
        &self,
        _button: DesktopMouseButton,
        _clicks: u8,
        _modifiers: &[String],
    ) -> Result<(), String> {
        Err(Self::actuation_gated_err("mouse_click"))
    }

    async fn mouse_drag(
        &self,
        _from_x: f64,
        _from_y: f64,
        _to_x: f64,
        _to_y: f64,
        _button: DesktopMouseButton,
        _duration_ms: Option<u64>,
    ) -> Result<(), String> {
        Err(Self::actuation_gated_err("mouse_drag"))
    }

    async fn mouse_scroll(&self, _x: f64, _y: f64, _dx: f64, _dy: f64) -> Result<(), String> {
        Err(Self::actuation_gated_err("mouse_scroll"))
    }

    async fn mouse_scroll_in_place(&self, _dx: f64, _dy: f64) -> Result<(), String> {
        Err(Self::actuation_gated_err("mouse_scroll"))
    }

    async fn type_text(&self, _text: &str) -> Result<(), String> {
        Err(Self::actuation_gated_err("type_text"))
    }

    async fn key_press(&self, _key: &str, _modifiers: &[String]) -> Result<(), String> {
        Err(Self::actuation_gated_err("key_press"))
    }

    async fn key_combo(&self, _keys: &[String]) -> Result<(), String> {
        Err(Self::actuation_gated_err("key_combo"))
    }

    async fn release_all_modifiers(&self) -> Result<(), String> {
        Ok(())
    }

    async fn hardware_activity_counters(&self) -> Result<HardwareActivityCounters, String> {
        Ok(self.evdev.hardware_counters(CursorPoint::default()))
    }

    async fn clipboard_read_snapshot(&self) -> Result<ClipboardSnapshot, String> {
        let env = self.kde_env();
        let args = vec![
            "--no-newline".to_string(),
            "--type".to_string(),
            WAYLAND_CLIPBOARD_TEXT_MIME.to_string(),
        ];
        let text = self
            .runner
            .run("wl-paste", &args, &env, CLIPBOARD_TIMEOUT)
            .await
            .ok()
            .map(|b| String::from_utf8_lossy(&b).to_string());
        let ownership_marker = self.resolve_clipboard_ownership(text.as_deref());
        Ok(ClipboardSnapshot {
            text,
            ownership_marker,
        })
    }

    async fn clipboard_write_with_marker(
        &self,
        text: &str,
        marker: Option<&str>,
    ) -> Result<(), String> {
        let env = self.kde_env();
        let args = vec![
            "--type".to_string(),
            WAYLAND_CLIPBOARD_TEXT_MIME.to_string(),
        ];
        self.runner
            .run_with_stdin("wl-copy", &args, text.as_bytes(), &env, CLIPBOARD_TIMEOUT)
            .await?;
        self.record_clipboard_ownership(text, marker);
        Ok(())
    }

    async fn clipboard_clear(&self) -> Result<(), String> {
        self.record_clipboard_ownership("", None);
        let env = self.kde_env();
        let args = vec!["--clear".to_string()];
        self.runner
            .run_with_stdin("wl-copy", &args, b"", &env, CLIPBOARD_TIMEOUT)
            .await
    }

    async fn capabilities(&self) -> Result<DriverCapabilities, String> {
        let capture_available = self.has_session() && self.screenshot.probe_available().await;
        let accessibility_available = self.atspi.probe_available().await;
        Ok(DriverCapabilities {
            platform: "linux".into(),
            driver_kind: "kde-wayland".into(),
            // Native Wayland actuation stays honestly gated until hardware t2 - t0 passes.
            input_available: false,
            accessibility_available,
            capture_available,
            window_lock_supported: true,
            app_launcher_supported: true,
        })
    }

    async fn list_displays(&self) -> Result<Vec<DisplayInfo>, String> {
        Ok(Vec::new())
    }

    async fn list_windows(&self, _include_minimized: bool) -> Result<Vec<WindowInfo>, String> {
        Ok(Vec::new())
    }

    async fn active_controls(
        &self,
        window_id: Option<&str>,
        max_depth: Option<u32>,
    ) -> Result<Vec<DesktopControlNode>, String> {
        self.atspi.active_controls(window_id, None, max_depth).await
    }

    async fn background_controls(
        &self,
        window_id: &str,
        max_depth: Option<u32>,
    ) -> Result<Vec<DesktopControlNode>, String> {
        self.atspi
            .background_controls(window_id, None, max_depth)
            .await
    }

    async fn foreground_identity(&self) -> Result<ForegroundWindowIdentity, String> {
        Err(
            "KDE Wayland foreground window identity is not exposed without compositor metadata"
                .into(),
        )
    }

    async fn direct_invoke(
        &self,
        control_id: &str,
        action: &str,
        _window_id: Option<&str>,
        value: Option<Value>,
    ) -> Result<Value, String> {
        if action.eq_ignore_ascii_case("open") {
            if let Some(app_id) = control_id.strip_prefix("app:") {
                return self.launch_app(app_id, &[]).await;
            }
        }
        self.atspi.direct_invoke(control_id, action, value).await
    }

    async fn set_window_lock(&self, window_id: Option<&str>) -> Result<WindowLockState, String> {
        let locked_window_id = window_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.locked_window_id = locked_window_id.clone();
        Ok(WindowLockState { locked_window_id })
    }

    async fn window_lock_state(&self) -> Result<WindowLockState, String> {
        let locked_window_id = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .locked_window_id
            .clone();
        Ok(WindowLockState { locked_window_id })
    }

    async fn capture_frame(
        &self,
        display_id: Option<&str>,
        window_id: Option<&str>,
        max_width: Option<u32>,
        format: Option<&str>,
    ) -> Result<CapturedFrame, String> {
        if !self.has_session() {
            return Err("KDE Wayland session unavailable for ScreenShot2 capture".into());
        }
        let raw = if window_id.is_some() {
            self.screenshot.capture_active_window().await?
        } else if let Some(screen) = display_id.map(str::trim).filter(|s| !s.is_empty()) {
            self.screenshot.capture_screen(screen).await?
        } else {
            self.screenshot.capture_workspace().await?
        };
        let display_owned = display_id.map(str::to_owned);
        let window_owned = window_id.map(str::to_owned);
        let format_owned = format.map(str::to_owned);
        tokio::task::spawn_blocking(move || {
            let img = decode_kwin_raw_frame(raw)?;
            encode_kwin_captured_frame(
                img,
                max_width,
                format_owned.as_deref(),
                display_owned.as_deref(),
                window_owned.as_deref(),
            )
        })
        .await
        .map_err(|e| format!("KDE Wayland frame encode worker failed: {e}"))?
    }

    async fn launch_app(&self, app_id: &str, args: &[String]) -> Result<Value, String> {
        let validated = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.allowlist.validate(app_id, args)?
        };
        let pid = self.runner.spawn_allowlisted(&validated)?;
        Ok(json!({
            "launched": true,
            "pid": pid,
            "app_id": validated.app_id,
            "executable": validated.executable.to_string_lossy(),
        }))
    }

    async fn diagnostics(&self) -> Result<DriverDiagnostics, String> {
        let kwin_screenshot2 = self.has_session() && self.screenshot.probe_available().await;
        let atspi_available = self.atspi.probe_available().await;
        let evdev_snap = self.evdev.snapshot();
        let locked_window_id = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .locked_window_id
            .clone();
        Ok(DriverDiagnostics {
            platform: "linux".into(),
            driver_kind: "kde-wayland".into(),
            display_count: 0,
            locked_window_id,
            held_modifiers: Vec::new(),
            permissions: json!({
                "kde_wayland_session": self.has_session(),
                "kwin_screenshot2": kwin_screenshot2,
                "input_available": false,
                "actuation_gated_reason": "native Wayland actuation disabled until hardware t2 - t0 passes",
                "atspi_available": atspi_available,
                "evdev_monitor_active": evdev_snap.active_devices > 0,
                "evdev_physical_devices": evdev_snap.active_devices,
                "evdev_escape_presses": evdev_snap.escape_presses,
            }),
            notes: vec![
                "Linux KDE Plasma Wayland driver (KWin ScreenShot2 + AT-SPI2 + opt-in evdev; actuation capability-gated)".into(),
            ],
        })
    }
}

#[cfg(test)]
#[path = "driver_kde_wayland_tests.rs"]
mod tests;
