//! Experimental Linux wlroots (niri / Sway) desktop driver.
//!
//! Strictly gated behind `experimental_wlroots: bool` (default fail-closed).
//! Even when enabled, permits ONLY local-only `scroll`, `copy_region`/`screenshot`,
//! `open` (allowlisted app launcher), and `label`, rejecting unrestricted pointer
//! clicks, pointer moves, drags, arbitrary keystrokes, and mutating direct invokes
//! with a clear `experimental_backend_restricted` error.

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use agistack_runtime::DesktopMouseButton;
use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use serde_json::{json, Value};

#[path = "driver_wlroots_parse.rs"]
mod parse;

use crate::atspi::AtspiClient;
use crate::clipboard::ClipboardSnapshot;
use crate::driver::{
    AppLaunchAllowlist, CapturedFrame, CursorPoint, DesktopControlNode, DesktopNativeDriver,
    DisplayInfo, DriverCapabilities, DriverDiagnostics, ForegroundWindowIdentity,
    HardwareActivityCounters, WindowInfo, WindowLockState,
};
use crate::linux_detect::{
    correlate_clipboard_marker, EnvSnapshot, LinuxCommandRunner, SystemLinuxCommandRunner,
    WAYLAND_CLIPBOARD_TEXT_MIME, WLROOTS_ENV_ALLOWLIST,
};
use crate::linux_evdev::EvdevPhysicalMonitor;
use crate::protected_entry::ProtectedEntryState;

const CMD_TIMEOUT: Duration = Duration::from_secs(5);
const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(2);

/// Supported experimental wlroots Wayland compositors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WlrootsCompositor {
    Niri,
    Sway,
}

struct WlrootsState {
    locked_window_id: Option<String>,
    clipboard_ownership: Option<(String, String)>,
    allowlist: AppLaunchAllowlist,
}

/// Experimental niri / Sway driver restricted to local-only operations.
pub struct WlrootsExperimentalDriver {
    compositor: WlrootsCompositor,
    env: EnvSnapshot,
    experimental_wlroots: bool,
    runner: Arc<dyn LinuxCommandRunner>,
    atspi: AtspiClient,
    evdev: Arc<EvdevPhysicalMonitor>,
    state: StdMutex<WlrootsState>,
}

impl WlrootsExperimentalDriver {
    pub fn new(
        compositor: WlrootsCompositor,
        env: EnvSnapshot,
        experimental_wlroots: bool,
    ) -> Self {
        Self::with_runner(
            compositor,
            env,
            experimental_wlroots,
            Arc::new(SystemLinuxCommandRunner::new()),
        )
    }

    pub fn with_runner(
        compositor: WlrootsCompositor,
        env: EnvSnapshot,
        experimental_wlroots: bool,
        runner: Arc<dyn LinuxCommandRunner>,
    ) -> Self {
        Self::with_full_backends(
            compositor,
            env,
            experimental_wlroots,
            runner,
            AtspiClient::new(),
            Arc::new(EvdevPhysicalMonitor::from_env()),
        )
    }

    pub fn with_full_backends(
        compositor: WlrootsCompositor,
        env: EnvSnapshot,
        experimental_wlroots: bool,
        runner: Arc<dyn LinuxCommandRunner>,
        atspi: AtspiClient,
        evdev: Arc<EvdevPhysicalMonitor>,
    ) -> Self {
        Self {
            compositor,
            env,
            experimental_wlroots,
            runner,
            atspi,
            evdev,
            state: StdMutex::new(WlrootsState {
                locked_window_id: None,
                clipboard_ownership: None,
                allowlist: AppLaunchAllowlist::default_platform(),
            }),
        }
    }

    fn wlroots_env(&self) -> Vec<(String, String)> {
        self.env.allowlisted_env(WLROOTS_ENV_ALLOWLIST)
    }

    fn has_session(&self) -> bool {
        let sock = match self.compositor {
            WlrootsCompositor::Niri => self.env.niri_socket.as_deref(),
            WlrootsCompositor::Sway => self.env.swaysock.as_deref(),
        };
        sock.is_some_and(|s| !s.trim().is_empty())
            || self
                .env
                .wayland_display
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
    }

    fn require_enabled(&self, op: &str) -> Result<(), String> {
        if !self.experimental_wlroots {
            return Err(format!(
                "experimental_backend_restricted: {} is disabled by default (enable experimental_wlroots for local-only scroll, copy_region/screenshot, open, and label; blocked '{op}')",
                self.driver_kind()
            ));
        }
        Ok(())
    }

    fn restricted_op(&self, op: &str) -> String {
        format!(
            "experimental_backend_restricted: {} permits only local-only scroll, copy_region/screenshot, open, and label (rejected '{op}')",
            self.driver_kind()
        )
    }

    async fn run_cmd(
        &self,
        bin: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Result<Vec<u8>, String> {
        let env = self.wlroots_env();
        let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        self.runner.run(bin, &owned, &env, timeout).await
    }

    async fn run_cmd_stdin(
        &self,
        bin: &str,
        args: &[&str],
        stdin: &[u8],
        timeout: Duration,
    ) -> Result<(), String> {
        let env = self.wlroots_env();
        let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        self.runner
            .run_with_stdin(bin, &owned, stdin, &env, timeout)
            .await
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
impl DesktopNativeDriver for WlrootsExperimentalDriver {
    fn platform(&self) -> &'static str {
        "linux"
    }

    fn driver_kind(&self) -> &'static str {
        match self.compositor {
            WlrootsCompositor::Niri => "niri-experimental",
            WlrootsCompositor::Sway => "sway-experimental",
        }
    }

    fn supports_cursor_borrow(&self) -> bool {
        false
    }

    async fn protected_entry_state(&self) -> ProtectedEntryState {
        if !self.atspi.endpoint_likely_available() {
            return ProtectedEntryState::Unavailable;
        }
        let active_pid = if self.experimental_wlroots {
            self.foreground_identity()
                .await
                .ok()
                .map(|fg| fg.pid)
                .filter(|&pid| pid > 0)
        } else {
            None
        };
        self.atspi
            .focused_protected_entry_state_for_pid(active_pid)
            .await
    }

    async fn mouse_move(&self, _x: f64, _y: f64) -> Result<(), String> {
        Err(self.restricted_op("mouse_move"))
    }

    async fn mouse_click(
        &self,
        _x: f64,
        _y: f64,
        _button: DesktopMouseButton,
        _clicks: u8,
        _modifiers: &[String],
    ) -> Result<(), String> {
        Err(self.restricted_op("mouse_click"))
    }

    async fn mouse_click_in_place(
        &self,
        _button: DesktopMouseButton,
        _clicks: u8,
        _modifiers: &[String],
    ) -> Result<(), String> {
        Err(self.restricted_op("mouse_click"))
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
        Err(self.restricted_op("mouse_drag"))
    }

    async fn mouse_scroll(&self, x: f64, y: f64, delta_x: f64, delta_y: f64) -> Result<(), String> {
        if !x.is_finite() || !y.is_finite() || !delta_x.is_finite() || !delta_y.is_finite() {
            return Err("scroll coordinates and deltas must be finite".into());
        }
        self.mouse_scroll_in_place(delta_x, delta_y).await
    }

    async fn mouse_scroll_in_place(&self, delta_x: f64, delta_y: f64) -> Result<(), String> {
        self.require_enabled("scroll")?;
        if !delta_x.is_finite() || !delta_y.is_finite() {
            return Err("scroll deltas must be finite".into());
        }
        if delta_x.abs() < 0.5 && delta_y.abs() < 0.5 {
            return Ok(());
        }
        let dy = (delta_y.round() as i64).clamp(-500, 500).to_string();
        let dx = (delta_x.round() as i64).clamp(-500, 500).to_string();
        self.run_cmd("wlrctl", &["pointer", "scroll", &dy, &dx], CMD_TIMEOUT)
            .await
            .map(|_| ())
    }

    async fn type_text(&self, _text: &str) -> Result<(), String> {
        Err(self.restricted_op("type_text"))
    }

    async fn key_press(&self, _key: &str, _modifiers: &[String]) -> Result<(), String> {
        Err(self.restricted_op("key_press"))
    }

    async fn key_combo(&self, _keys: &[String]) -> Result<(), String> {
        Err(self.restricted_op("key_combo"))
    }

    async fn release_all_modifiers(&self) -> Result<(), String> {
        Ok(())
    }

    async fn hardware_activity_counters(&self) -> Result<HardwareActivityCounters, String> {
        Ok(self.evdev.hardware_counters(CursorPoint::default()))
    }

    async fn clipboard_read_snapshot(&self) -> Result<ClipboardSnapshot, String> {
        self.require_enabled("clipboard_read")?;
        let text = self
            .run_cmd(
                "wl-paste",
                &["--no-newline", "--type", WAYLAND_CLIPBOARD_TEXT_MIME],
                CLIPBOARD_TIMEOUT,
            )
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
        self.require_enabled("clipboard_write")?;
        self.run_cmd_stdin(
            "wl-copy",
            &["--type", WAYLAND_CLIPBOARD_TEXT_MIME],
            text.as_bytes(),
            CLIPBOARD_TIMEOUT,
        )
        .await?;
        self.record_clipboard_ownership(text, marker);
        Ok(())
    }

    async fn clipboard_clear(&self) -> Result<(), String> {
        self.require_enabled("clipboard_clear")?;
        self.record_clipboard_ownership("", None);
        self.run_cmd_stdin("wl-copy", &["--clear"], b"", CLIPBOARD_TIMEOUT)
            .await
    }

    async fn capabilities(&self) -> Result<DriverCapabilities, String> {
        let enabled = self.experimental_wlroots && self.has_session();
        let accessibility_available = enabled && self.atspi.probe_available().await;
        Ok(DriverCapabilities {
            platform: "linux".into(),
            driver_kind: self.driver_kind().into(),
            // Full pointer/keyboard control is strictly restricted on experimental wlroots.
            input_available: false,
            accessibility_available,
            capture_available: enabled && self.runner.binary_available("grim"),
            window_lock_supported: enabled,
            app_launcher_supported: enabled,
        })
    }

    async fn list_displays(&self) -> Result<Vec<DisplayInfo>, String> {
        self.require_enabled("list_displays")?;
        if !self.has_session() {
            return Ok(Vec::new());
        }
        match self.compositor {
            WlrootsCompositor::Niri => {
                if !self.runner.binary_available("niri") {
                    return Ok(Vec::new());
                }
                let raw = self
                    .run_cmd("niri", &["msg", "-j", "outputs"], CMD_TIMEOUT)
                    .await?;
                parse::parse_niri_outputs(&raw)
            }
            WlrootsCompositor::Sway => {
                if !self.runner.binary_available("swaymsg") {
                    return Ok(Vec::new());
                }
                let raw = self
                    .run_cmd("swaymsg", &["-t", "get_outputs"], CMD_TIMEOUT)
                    .await?;
                parse::parse_sway_outputs(&raw)
            }
        }
    }

    async fn list_windows(&self, include_minimized: bool) -> Result<Vec<WindowInfo>, String> {
        self.require_enabled("list_windows")?;
        if !self.has_session() {
            return Ok(Vec::new());
        }
        match self.compositor {
            WlrootsCompositor::Niri => {
                if !self.runner.binary_available("niri") {
                    return Ok(Vec::new());
                }
                let raw = self
                    .run_cmd("niri", &["msg", "-j", "windows"], CMD_TIMEOUT)
                    .await?;
                parse::parse_niri_windows(&raw)
            }
            WlrootsCompositor::Sway => {
                if !self.runner.binary_available("swaymsg") {
                    return Ok(Vec::new());
                }
                let raw = self
                    .run_cmd("swaymsg", &["-t", "get_tree"], CMD_TIMEOUT)
                    .await?;
                parse::parse_sway_windows(&raw, include_minimized)
            }
        }
    }

    async fn active_controls(
        &self,
        window_id: Option<&str>,
        max_depth: Option<u32>,
    ) -> Result<Vec<DesktopControlNode>, String> {
        if !self.experimental_wlroots {
            return Ok(Vec::new());
        }
        let target_pid = match window_id {
            Some(wid) => self
                .list_windows(true)
                .await
                .ok()
                .and_then(|wins| wins.into_iter().find(|w| w.id == wid))
                .map(|w| w.pid)
                .filter(|&pid| pid > 0),
            None => self
                .foreground_identity()
                .await
                .ok()
                .map(|fg| fg.pid)
                .filter(|&pid| pid > 0),
        };
        self.atspi
            .active_controls(window_id, target_pid, max_depth)
            .await
    }

    async fn background_controls(
        &self,
        window_id: &str,
        max_depth: Option<u32>,
    ) -> Result<Vec<DesktopControlNode>, String> {
        if !self.experimental_wlroots {
            return Ok(Vec::new());
        }
        let target_pid = self
            .list_windows(true)
            .await
            .ok()
            .and_then(|wins| wins.into_iter().find(|w| w.id == window_id))
            .map(|w| w.pid)
            .filter(|&pid| pid > 0);
        self.atspi
            .background_controls(window_id, target_pid, max_depth)
            .await
    }

    async fn foreground_identity(&self) -> Result<ForegroundWindowIdentity, String> {
        self.require_enabled("foreground_identity")?;
        match self.compositor {
            WlrootsCompositor::Niri => {
                let raw = self
                    .run_cmd("niri", &["msg", "-j", "focused-window"], CMD_TIMEOUT)
                    .await?;
                parse::parse_niri_focused(&raw)
            }
            WlrootsCompositor::Sway => {
                let raw = self
                    .run_cmd("swaymsg", &["-t", "get_tree"], CMD_TIMEOUT)
                    .await?;
                parse::parse_sway_focused(&raw)
            }
        }
    }

    async fn direct_invoke(
        &self,
        control_id: &str,
        action: &str,
        window_id: Option<&str>,
        value: Option<Value>,
    ) -> Result<Value, String> {
        self.require_enabled(action)?;
        if action.eq_ignore_ascii_case("open") {
            if let Some(app_id) = control_id.strip_prefix("app:") {
                return self.launch_app(app_id, &[]).await;
            }
        }
        if action.eq_ignore_ascii_case("label") {
            return Ok(json!({
                "labeled": true,
                "control_id": control_id,
                "window_id": window_id,
                "value": value,
            }));
        }
        if control_id.starts_with("atspi:") {
            return self.atspi.direct_invoke(control_id, action, value).await;
        }
        Err(self.restricted_op(&format!("direct_invoke:{action}")))
    }

    async fn set_window_lock(&self, window_id: Option<&str>) -> Result<WindowLockState, String> {
        self.require_enabled("window_lock")?;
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
        _max_width: Option<u32>,
        format: Option<&str>,
    ) -> Result<CapturedFrame, String> {
        self.require_enabled("screenshot")?;
        if !self.has_session() || !self.runner.binary_available("grim") {
            return Err("wlroots grim capture helper unavailable".into());
        }
        let use_jpeg = matches!(
            format.map(str::to_ascii_lowercase).as_deref(),
            Some("jpeg" | "jpg")
        );
        let mut args: Vec<String> = Vec::new();
        if let Some(wid) = window_id {
            let win = self
                .list_windows(true)
                .await?
                .into_iter()
                .find(|w| w.id == wid)
                .filter(|w| w.bounds.width >= 1.0 && w.bounds.height >= 1.0)
                .ok_or_else(|| format!("window-scoped capture bounds unavailable for '{wid}'"))?;
            let (x, y) = (win.bounds.x.round() as i64, win.bounds.y.round() as i64);
            let (w, h) = (
                win.bounds.width.round() as i64,
                win.bounds.height.round() as i64,
            );
            args.push("-g".into());
            args.push(format!("{x},{y} {w}x{h}"));
        } else if let Some(did) = display_id {
            let trimmed = did.trim();
            if trimmed.is_empty()
                || trimmed.starts_with('-')
                || !trimmed
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            {
                return Err("invalid wlroots display identifier".into());
            }
            args.push("-o".into());
            args.push(trimmed.to_string());
        }
        args.push("-t".into());
        args.push(if use_jpeg { "jpeg" } else { "png" }.into());
        args.push("-".into());

        let env = self.wlroots_env();
        let bytes = self.runner.run("grim", &args, &env, CMD_TIMEOUT).await?;
        let img = image::load_from_memory(&bytes)
            .map_err(|e| format!("failed to decode captured wlroots frame: {e}"))?;
        Ok(CapturedFrame {
            mime_type: if use_jpeg { "image/jpeg" } else { "image/png" }.into(),
            width: img.width(),
            height: img.height(),
            data_base64: BASE64_STANDARD.encode(bytes),
            display_id: display_id.map(str::to_owned),
            window_id: window_id.map(str::to_owned),
        })
    }

    async fn launch_app(&self, app_id: &str, args: &[String]) -> Result<Value, String> {
        self.require_enabled("open")?;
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
        let displays = if self.experimental_wlroots {
            self.list_displays().await.unwrap_or_default()
        } else {
            Vec::new()
        };
        let atspi_available = self.experimental_wlroots && self.atspi.probe_available().await;
        let evdev_snap = self.evdev.snapshot();
        let locked_window_id = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .locked_window_id
            .clone();
        Ok(DriverDiagnostics {
            platform: "linux".into(),
            driver_kind: self.driver_kind().into(),
            display_count: displays.len(),
            locked_window_id,
            held_modifiers: Vec::new(),
            permissions: json!({
                "experimental_wlroots": self.experimental_wlroots,
                "session_present": self.has_session(),
                "atspi_available": atspi_available,
                "evdev_monitor_active": evdev_snap.active_devices > 0,
                "evdev_physical_devices": evdev_snap.active_devices,
                "evdev_escape_presses": evdev_snap.escape_presses,
                "permitted_operations": if self.experimental_wlroots {
                    json!(["scroll", "copy_region", "screenshot", "open", "label"])
                } else {
                    json!([])
                },
                "restricted_operations": [
                    "mouse_move", "mouse_click", "mouse_drag", "type_text", "key_press", "key_combo"
                ],
            }),
            notes: vec![format!(
                "Experimental {} backend (local-only subset; fail-closed unless experimental_wlroots=true)",
                self.driver_kind()
            )],
        })
    }
}

#[cfg(test)]
#[path = "driver_wlroots_experimental_tests.rs"]
mod tests;
