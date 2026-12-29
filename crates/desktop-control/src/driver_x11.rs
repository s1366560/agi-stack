//! Native Linux X11 desktop driver powered by pure-Rust `x11rb` and async `zbus`
//! AT-SPI2 (zero per-call `xdotool`/`xprop`/`import`/`xrandr`/`wmctrl`/`xclip`
//! subprocess spawning).

#[path = "driver_x11_capture.rs"]
pub mod capture;
#[path = "driver_x11_clipboard.rs"]
pub mod clipboard;
#[path = "driver_x11_composite.rs"]
pub mod composite;
#[path = "driver_x11_input.rs"]
pub mod input;
#[path = "driver_x11_ops.rs"]
mod ops;
#[path = "driver_x11_windows.rs"]
pub mod windows;
#[path = "driver_x11_xi2.rs"]
pub mod xi2;

use std::sync::{Arc, Mutex as StdMutex};

use agistack_runtime::DesktopMouseButton;
use async_trait::async_trait;
use serde_json::{json, Value};

use crate::atspi::AtspiClient;
use crate::clipboard::ClipboardSnapshot;
use crate::driver::{
    spawn_allowlisted_app, AppLaunchAllowlist, CapturedFrame, CursorPoint, DesktopControlNode,
    DesktopNativeDriver, DisplayInfo, DriverCapabilities, DriverDiagnostics,
    ForegroundWindowIdentity, HardwareActivityCounters, WindowInfo, WindowLockState,
};
use crate::hud_exclusion::HudExclusionRegistry;
use crate::protected_entry::ProtectedEntryState;

use self::input::x11_keysym_for_key_token;
#[cfg(target_os = "linux")]
use self::ops::X11NativeRuntime;
#[cfg(target_os = "linux")]
use self::windows::parse_x11_window_id_u32;
pub use self::windows::{build_x11_import_args, resolve_x11_capture_window};
use self::xi2::Xi2SharedCounters;

#[cfg(test)]
#[async_trait]
pub(crate) trait X11TestInputSink: Send + Sync {
    async fn mouse_move(&self, x: f64, y: f64) -> Result<(), String>;
    async fn button_down(&self, btn: u8) -> Result<(), String>;
    async fn button_up(&self, btn: u8) -> Result<(), String>;
    async fn button_click(&self, btn: u8, clicks: u8) -> Result<(), String>;
    async fn key_down(&self, token: &str) -> Result<(), String>;
    async fn key_up(&self, token: &str) -> Result<(), String>;
}

struct X11State {
    locked_window_id: Option<String>,
    held_modifiers: Vec<String>,
    held_keycodes: Vec<u8>,
    held_buttons: Vec<u8>,
    last_cursor: CursorPoint,
    clipboard_ownership: Option<(String, String)>,
    allowlist: AppLaunchAllowlist,
}

/// Native Linux X11 desktop driver backed by `x11rb` and async `zbus` AT-SPI2.
pub struct X11DesktopDriver {
    state: StdMutex<X11State>,
    hud_exclusion: StdMutex<Option<Arc<HudExclusionRegistry>>>,
    xi2_counters: Arc<Xi2SharedCounters>,
    atspi: AtspiClient,
    #[cfg(target_os = "linux")]
    runtime: Arc<StdMutex<Option<Arc<X11NativeRuntime>>>>,
    #[cfg(target_os = "linux")]
    runtime_init: Arc<StdMutex<()>>,
    #[cfg(test)]
    test_input_sink: Option<Arc<dyn X11TestInputSink>>,
}

impl Default for X11DesktopDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl X11DesktopDriver {
    pub fn new() -> Self {
        Self::with_allowlist(AppLaunchAllowlist::default_platform())
    }

    pub fn with_allowlist(allowlist: AppLaunchAllowlist) -> Self {
        Self {
            state: StdMutex::new(X11State {
                locked_window_id: None,
                held_modifiers: Vec::new(),
                held_keycodes: Vec::new(),
                held_buttons: Vec::new(),
                last_cursor: CursorPoint::default(),
                clipboard_ownership: None,
                allowlist,
            }),
            hud_exclusion: StdMutex::new(None),
            xi2_counters: Arc::new(Xi2SharedCounters::new()),
            atspi: AtspiClient::new(),
            #[cfg(target_os = "linux")]
            runtime: Arc::new(StdMutex::new(None)),
            #[cfg(target_os = "linux")]
            runtime_init: Arc::new(StdMutex::new(())),
            #[cfg(test)]
            test_input_sink: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_input_sink(sink: Arc<dyn X11TestInputSink>) -> Self {
        let mut drv = Self::new();
        drv.test_input_sink = Some(sink);
        drv
    }

    /// Exposes the shared XI 2.1 physical activity counters for diagnostics and
    /// deterministic takeover verification.
    pub fn xi2_counters(&self) -> &Arc<Xi2SharedCounters> {
        &self.xi2_counters
    }

    pub(super) fn has_display() -> bool {
        std::env::var_os("DISPLAY").is_some()
    }

    pub(super) fn excluded_window_ids(&self) -> Vec<u64> {
        self.hud_exclusion
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|reg| reg.window_ids())
            .unwrap_or_default()
    }

    pub(super) fn record_clipboard_ownership(&self, text: &str, marker: Option<&str>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.clipboard_ownership = marker.map(|m| (text.to_string(), m.to_string()));
    }

    pub(super) fn resolve_clipboard_ownership(&self, live_text: Option<&str>) -> Option<String> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let matched = correlate_clipboard_marker(live_text, st.clipboard_ownership.as_ref());
        if matched.is_none() {
            st.clipboard_ownership = None;
        }
        matched
    }

    pub(super) fn set_button_held(&self, btn: u8, held: bool) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if held {
            if !st.held_buttons.contains(&btn) {
                st.held_buttons.push(btn);
            }
        } else {
            st.held_buttons.retain(|&b| b != btn);
        }
    }

    #[cfg(target_os = "linux")]
    fn resolve_target_pid_for_window(window_id: Option<&str>) -> Option<u32> {
        let win = window_id.and_then(parse_x11_window_id_u32)?;
        let (conn, _) = x11rb::rust_connection::RustConnection::connect(None).ok()?;
        windows::window_pid_native(&conn, win)
    }
}

fn correlate_clipboard_marker(
    live_text: Option<&str>,
    ownership: Option<&(String, String)>,
) -> Option<String> {
    let (written_text, marker) = ownership?;
    if live_text == Some(written_text.as_str()) {
        Some(marker.clone())
    } else {
        None
    }
}

#[async_trait]
impl DesktopNativeDriver for X11DesktopDriver {
    fn platform(&self) -> &'static str {
        "linux"
    }

    fn driver_kind(&self) -> &'static str {
        "x11"
    }

    fn attach_hud_exclusion(&self, registry: Arc<HudExclusionRegistry>) {
        let mut guard = self.hud_exclusion.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(registry);
    }

    async fn protected_entry_state(&self) -> ProtectedEntryState {
        if !self.atspi.endpoint_likely_available() {
            return ProtectedEntryState::Unavailable;
        }
        #[cfg(target_os = "linux")]
        let active_pid = if Self::has_display() {
            tokio::task::spawn_blocking(|| {
                let (conn, screen) = x11rb::rust_connection::RustConnection::connect(None).ok()?;
                windows::active_window_pid_native(&conn, screen)
            })
            .await
            .ok()
            .flatten()
        } else {
            None
        };
        #[cfg(not(target_os = "linux"))]
        let active_pid = None;
        self.atspi
            .focused_protected_entry_state_for_pid(active_pid)
            .await
    }

    async fn mouse_move(&self, x: f64, y: f64) -> Result<(), String> {
        self.native_mouse_move(x, y).await
    }

    async fn mouse_click(
        &self,
        x: f64,
        y: f64,
        button: DesktopMouseButton,
        clicks: u8,
        modifiers: &[String],
    ) -> Result<(), String> {
        self.native_mouse_move(x, y).await?;
        self.native_mouse_click_in_place(button, clicks, modifiers)
            .await
    }

    async fn mouse_click_in_place(
        &self,
        button: DesktopMouseButton,
        clicks: u8,
        modifiers: &[String],
    ) -> Result<(), String> {
        self.native_mouse_click_in_place(button, clicks, modifiers)
            .await
    }

    async fn mouse_drag(
        &self,
        from_x: f64,
        from_y: f64,
        to_x: f64,
        to_y: f64,
        button: DesktopMouseButton,
        _duration_ms: Option<u64>,
    ) -> Result<(), String> {
        self.native_mouse_drag(from_x, from_y, to_x, to_y, button)
            .await
    }

    async fn mouse_scroll(&self, x: f64, y: f64, delta_x: f64, delta_y: f64) -> Result<(), String> {
        if !delta_x.is_finite() || !delta_y.is_finite() {
            return Err("scroll deltas must be finite".into());
        }
        self.native_mouse_move(x, y).await?;
        self.mouse_scroll_in_place(delta_x, delta_y).await
    }

    async fn mouse_scroll_in_place(&self, delta_x: f64, delta_y: f64) -> Result<(), String> {
        if !delta_x.is_finite() || !delta_y.is_finite() {
            return Err("scroll deltas must be finite".into());
        }
        #[cfg(target_os = "linux")]
        {
            self.run_blocking(move |rt| {
                let eng = rt.input.lock().unwrap_or_else(|e| e.into_inner());
                if delta_y.abs() >= 0.5 {
                    let btn = if delta_y > 0.0 { 5 } else { 4 };
                    eng.mouse_wheel(btn, delta_y.abs().round() as u32)?;
                }
                if delta_x.abs() >= 0.5 {
                    let btn = if delta_x > 0.0 { 7 } else { 6 };
                    eng.mouse_wheel(btn, delta_x.abs().round() as u32)?;
                }
                Ok(())
            })
            .await
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err("X11 native driver is only supported on Linux".into())
        }
    }

    async fn type_text(&self, text: &str) -> Result<(), String> {
        if text.is_empty() {
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        {
            let owned = text.to_string();
            self.run_blocking(move |rt| {
                let eng = rt.input.lock().unwrap_or_else(|e| e.into_inner());
                eng.type_text(&owned)
            })
            .await
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err("X11 native driver is only supported on Linux".into())
        }
    }

    async fn key_press(&self, key: &str, modifiers: &[String]) -> Result<(), String> {
        let mut chord = Vec::with_capacity(modifiers.len() + 1);
        for m in modifiers {
            let _ = x11_keysym_for_key_token(m)?;
            chord.push(m.clone());
        }
        let _ = x11_keysym_for_key_token(key)?;
        chord.push(key.to_string());
        #[cfg(target_os = "linux")]
        {
            self.run_blocking(move |rt| {
                let eng = rt.input.lock().unwrap_or_else(|e| e.into_inner());
                eng.press_chord(&chord)
            })
            .await
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = chord;
            Err("X11 native driver is only supported on Linux".into())
        }
    }

    async fn key_combo(&self, keys: &[String]) -> Result<(), String> {
        if keys.is_empty() {
            return Err("key_combo requires at least one key".into());
        }
        for k in keys {
            let _ = x11_keysym_for_key_token(k)?;
        }
        #[cfg(target_os = "linux")]
        {
            let chord = keys.to_vec();
            self.run_blocking(move |rt| {
                let eng = rt.input.lock().unwrap_or_else(|e| e.into_inner());
                eng.press_chord(&chord)
            })
            .await
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err("X11 native driver is only supported on Linux".into())
        }
    }

    async fn release_all_modifiers(&self) -> Result<(), String> {
        self.native_release_all_modifiers().await
    }

    async fn hardware_activity_counters(&self) -> Result<HardwareActivityCounters, String> {
        self.native_hardware_activity_counters().await
    }

    async fn clipboard_read_snapshot(&self) -> Result<ClipboardSnapshot, String> {
        self.native_clipboard_read_snapshot().await
    }

    async fn clipboard_write_with_marker(
        &self,
        text: &str,
        marker: Option<&str>,
    ) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        {
            let owned = text.to_string();
            self.run_blocking(move |rt| {
                let mut clip_guard = rt.clipboard.lock().unwrap_or_else(|e| e.into_inner());
                if clip_guard.is_none() {
                    *clip_guard = Some(clipboard::X11ClipboardEngine::start()?);
                }
                clip_guard.as_ref().unwrap().write_text(&owned)
            })
            .await?;
            self.record_clipboard_ownership(text, marker);
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (text, marker);
            Err("X11 native driver is only supported on Linux".into())
        }
    }

    async fn clipboard_clear(&self) -> Result<(), String> {
        self.record_clipboard_ownership("", None);
        #[cfg(target_os = "linux")]
        {
            self.run_blocking(|rt| {
                let mut clip_guard = rt.clipboard.lock().unwrap_or_else(|e| e.into_inner());
                if clip_guard.is_none() {
                    *clip_guard = Some(clipboard::X11ClipboardEngine::start()?);
                }
                clip_guard.as_ref().unwrap().clear()
            })
            .await
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err("X11 native driver is only supported on Linux".into())
        }
    }

    async fn capabilities(&self) -> Result<DriverCapabilities, String> {
        #[cfg(target_os = "linux")]
        let x11_ready = Self::has_display() && self.run_blocking(|_rt| Ok(())).await.is_ok();
        #[cfg(not(target_os = "linux"))]
        let x11_ready = false;
        let accessibility_available = self.atspi.probe_available().await;
        Ok(DriverCapabilities {
            platform: "linux".into(),
            driver_kind: "x11".into(),
            input_available: x11_ready,
            accessibility_available,
            capture_available: x11_ready,
            window_lock_supported: true,
            app_launcher_supported: true,
        })
    }

    async fn list_displays(&self) -> Result<Vec<DisplayInfo>, String> {
        #[cfg(target_os = "linux")]
        {
            if !Self::has_display() {
                return Ok(Vec::new());
            }
            tokio::task::spawn_blocking(|| {
                let (conn, screen) = x11rb::rust_connection::RustConnection::connect(None)
                    .map_err(|e| format!("X11 display query connect failed: {e}"))?;
                windows::list_displays_native(&conn, screen)
            })
            .await
            .map_err(|e| format!("X11 display query worker failed: {e}"))?
        }
        #[cfg(not(target_os = "linux"))]
        {
            Ok(Vec::new())
        }
    }

    async fn list_windows(&self, include_minimized: bool) -> Result<Vec<WindowInfo>, String> {
        #[cfg(target_os = "linux")]
        {
            if !Self::has_display() {
                return Ok(Vec::new());
            }
            let excluded = self.excluded_window_ids();
            tokio::task::spawn_blocking(move || {
                let (conn, screen) = x11rb::rust_connection::RustConnection::connect(None)
                    .map_err(|e| format!("X11 window query connect failed: {e}"))?;
                windows::list_windows_native(&conn, screen, include_minimized, &excluded)
            })
            .await
            .map_err(|e| format!("X11 window query worker failed: {e}"))?
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = include_minimized;
            Ok(Vec::new())
        }
    }

    async fn active_controls(
        &self,
        window_id: Option<&str>,
        max_depth: Option<u32>,
    ) -> Result<Vec<DesktopControlNode>, String> {
        #[cfg(target_os = "linux")]
        let target_pid = if let Some(wid) = window_id {
            let wid_owned = wid.to_string();
            tokio::task::spawn_blocking(move || {
                Self::resolve_target_pid_for_window(Some(&wid_owned))
            })
            .await
            .ok()
            .flatten()
        } else {
            None
        };
        #[cfg(not(target_os = "linux"))]
        let target_pid = None;
        self.atspi
            .active_controls(window_id, target_pid, max_depth)
            .await
    }

    async fn background_controls(
        &self,
        window_id: &str,
        max_depth: Option<u32>,
    ) -> Result<Vec<DesktopControlNode>, String> {
        #[cfg(target_os = "linux")]
        let target_pid = {
            let wid_owned = window_id.to_string();
            tokio::task::spawn_blocking(move || {
                Self::resolve_target_pid_for_window(Some(&wid_owned))
            })
            .await
            .ok()
            .flatten()
        };
        #[cfg(not(target_os = "linux"))]
        let target_pid = None;
        self.atspi
            .background_controls(window_id, target_pid, max_depth)
            .await
    }

    async fn foreground_identity(&self) -> Result<ForegroundWindowIdentity, String> {
        #[cfg(target_os = "linux")]
        {
            if !Self::has_display() {
                return Err("X11 DISPLAY unavailable".into());
            }
            tokio::task::spawn_blocking(|| {
                let (conn, screen) = x11rb::rust_connection::RustConnection::connect(None)
                    .map_err(|e| format!("X11 foreground connect failed: {e}"))?;
                windows::foreground_identity_native(&conn, screen)
            })
            .await
            .map_err(|e| format!("X11 foreground worker failed: {e}"))?
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err("X11 native driver is only supported on Linux".into())
        }
    }

    async fn direct_invoke(
        &self,
        control_id: &str,
        action: &str,
        _window_id: Option<&str>,
        value: Option<Value>,
    ) -> Result<Value, String> {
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
        self.native_capture_frame(display_id, window_id, max_width, format)
            .await
    }

    async fn launch_app(&self, app_id: &str, args: &[String]) -> Result<Value, String> {
        let validated = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.allowlist.validate(app_id, args)?
        };
        let pid = spawn_allowlisted_app(&validated)?;
        Ok(json!({
            "launched": true,
            "pid": pid,
            "app_id": validated.app_id,
            "executable": validated.executable.to_string_lossy(),
        }))
    }

    async fn diagnostics(&self) -> Result<DriverDiagnostics, String> {
        self.native_diagnostics().await
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(super) async fn lock_xvfb_display() -> tokio::sync::MutexGuard<'static, ()> {
    use std::sync::OnceLock;
    use x11rb::rust_connection::RustConnection;

    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    static KEEPALIVE: OnceLock<Option<RustConnection>> = OnceLock::new();

    let guard = LOCK.lock().await;
    if std::env::var_os("DISPLAY").is_some() {
        let _ = KEEPALIVE.get_or_init(|| {
            for _ in 0..5 {
                if let Ok((conn, _)) = RustConnection::connect(None) {
                    return Some(conn);
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            None
        });
    }
    guard
}

#[cfg(test)]
#[path = "driver_x11_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "driver_x11_native_tests.rs"]
mod native_tests;

#[cfg(test)]
#[path = "driver_x11_review_tests.rs"]
mod review_tests;
