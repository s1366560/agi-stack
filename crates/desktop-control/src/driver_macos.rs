//! macOS native desktop driver (`#[cfg(any(target_os = "macos", test))]`).
//!
//! Coordinates weak-linked `ScreenCaptureKit` (`SCContentFilter` HUD exclusion
//! with Quartz fallback), `CGEventPost` + `CGEventTap` physical provenance,
//! bounded `AXUIElement` + `Vision` OCR + `IsSecureEventInputEnabled()`, and
//! real TCC / System Settings launchers with zero shell execution and zero OS
//! keychain dependencies.

#[path = "driver_macos_ax.rs"]
pub mod ax;
#[path = "driver_macos_capture.rs"]
pub mod capture;
#[cfg(target_os = "macos")]
#[path = "driver_macos_cf.rs"]
pub(crate) mod cf;
#[path = "driver_macos_input.rs"]
pub mod input;
#[path = "driver_macos_perms.rs"]
pub mod perms;

use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use agistack_runtime::DesktopMouseButton;
use async_trait::async_trait;
use serde_json::{json, Value};

use crate::clipboard::ClipboardSnapshot;
use crate::driver::{
    spawn_allowlisted_app, AppLaunchAllowlist, CapturedFrame, CursorPoint, DesktopControlNode,
    DesktopNativeDriver, DisplayInfo, DriverCapabilities, DriverDiagnostics,
    ForegroundWindowIdentity, HardwareActivityCounters, WindowInfo, WindowLockState,
};
use crate::hud_exclusion::HudExclusionRegistry;
use crate::process_guard::{run_clean_command_output, run_clean_command_with_stdin};
use crate::protected_entry::ProtectedEntryState;

pub use self::capture::{build_screencapture_args, resolve_macos_capture_window};

const PBCOPY_BIN: &str = "/usr/bin/pbcopy";
const PBPASTE_BIN: &str = "/usr/bin/pbpaste";
const CLIPBOARD_CMD_TIMEOUT: Duration = Duration::from_secs(2);

struct MacOsState {
    locked_window_id: Option<String>,
    held_modifiers: Vec<String>,
    last_cursor: CursorPoint,
    last_marker: Option<(String, String)>,
    allowlist: AppLaunchAllowlist,
}

/// macOS native desktop driver behind [`DesktopNativeDriver`].
pub struct MacOsDesktopDriver {
    state: StdMutex<MacOsState>,
    hud_exclusion: StdMutex<Option<Arc<HudExclusionRegistry>>>,
    event_tap_counters: Arc<input::MacOsEventTapCounters>,
    #[cfg(test)]
    capture_fixture: Option<(ProtectedEntryState, Vec<capture::RawMacDisplay>)>,
}

impl Drop for MacOsDesktopDriver {
    fn drop(&mut self) {
        self.event_tap_counters.request_stop();
    }
}

impl Default for MacOsDesktopDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl MacOsDesktopDriver {
    pub fn new() -> Self {
        Self::with_allowlist(AppLaunchAllowlist::default_platform())
    }

    pub fn with_allowlist(allowlist: AppLaunchAllowlist) -> Self {
        Self {
            state: StdMutex::new(MacOsState {
                locked_window_id: None,
                held_modifiers: Vec::new(),
                last_cursor: CursorPoint::default(),
                last_marker: None,
                allowlist,
            }),
            hud_exclusion: StdMutex::new(None),
            event_tap_counters: Arc::new(input::MacOsEventTapCounters::new()),
            #[cfg(test)]
            capture_fixture: None,
        }
    }

    /// Returns the deduplicated, sorted non-zero macOS `CGWindowID`s currently
    /// registered in the attached [`HudExclusionRegistry`].
    pub fn excluded_hud_window_ids(&self) -> Vec<u32> {
        let registry = self
            .hud_exclusion
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        registry
            .as_deref()
            .map(capture::build_sc_exclusion_window_ids)
            .unwrap_or_default()
    }

    fn ensure_event_tap_started(&self) {
        #[cfg(target_os = "macos")]
        input::start_event_tap_if_permitted(Arc::clone(&self.event_tap_counters));
    }
}

#[async_trait]
impl DesktopNativeDriver for MacOsDesktopDriver {
    fn platform(&self) -> &'static str {
        "macos"
    }

    fn driver_kind(&self) -> &'static str {
        "macos"
    }

    fn attach_hud_exclusion(&self, registry: Arc<HudExclusionRegistry>) {
        *self.hud_exclusion.lock().unwrap_or_else(|e| e.into_inner()) = Some(registry);
    }

    async fn protected_entry_state(&self) -> ProtectedEntryState {
        #[cfg(test)]
        if let Some((state, _)) = &self.capture_fixture {
            return *state;
        }
        ax::dispatch_protected_entry_state().await
    }

    #[cfg(target_os = "macos")]
    async fn permission_status(&self) -> Result<Value, String> {
        let snap = tokio::task::spawn_blocking(perms::probe_permissions)
            .await
            .map_err(|e| format!("macOS permission preflight failed: {e}"))?;
        Ok(json!({
            "accessibility": snap.accessibility,
            "input": snap.post_event,
            "screen": if snap.screen_capture { "granted" } else { "denied" },
            "microphone": snap.microphone.as_str(),
            "listen_event": snap.listen_event,
        }))
    }

    #[cfg(target_os = "macos")]
    async fn request_permission(&self, permission: &str) -> Result<bool, String> {
        let permission = permission.to_owned();
        tokio::task::spawn_blocking(move || perms::request_permission(&permission))
            .await
            .map_err(|e| format!("macOS permission request failed: {e}"))
    }

    async fn open_permission_settings(&self, permission: &str) -> Result<bool, String> {
        perms::open_macos_permission_settings(permission).await
    }

    async fn mouse_move(&self, x: f64, y: f64) -> Result<(), String> {
        if x.is_finite() && y.is_finite() {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.last_cursor = CursorPoint { x, y };
        }
        self.ensure_event_tap_started();
        input::dispatch_mouse_move(x, y).await
    }

    async fn mouse_click(
        &self,
        x: f64,
        y: f64,
        button: DesktopMouseButton,
        clicks: u8,
        modifiers: &[String],
    ) -> Result<(), String> {
        self.ensure_event_tap_started();
        input::dispatch_mouse_click(x, y, button, clicks, modifiers).await?;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.last_cursor = CursorPoint { x, y };
        Ok(())
    }

    async fn mouse_drag(
        &self,
        from_x: f64,
        from_y: f64,
        to_x: f64,
        to_y: f64,
        button: DesktopMouseButton,
        duration_ms: Option<u64>,
    ) -> Result<(), String> {
        self.ensure_event_tap_started();
        input::dispatch_mouse_drag(from_x, from_y, to_x, to_y, button, duration_ms).await?;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.last_cursor = CursorPoint { x: to_x, y: to_y };
        Ok(())
    }

    async fn mouse_scroll(&self, x: f64, y: f64, delta_x: f64, delta_y: f64) -> Result<(), String> {
        self.ensure_event_tap_started();
        input::dispatch_mouse_scroll(x, y, delta_x, delta_y).await
    }

    async fn type_text(&self, text: &str) -> Result<(), String> {
        self.ensure_event_tap_started();
        input::dispatch_type_text(text).await
    }

    async fn key_press(&self, key: &str, modifiers: &[String]) -> Result<(), String> {
        self.ensure_event_tap_started();
        input::dispatch_key_press(key, modifiers).await
    }

    async fn key_combo(&self, keys: &[String]) -> Result<(), String> {
        self.ensure_event_tap_started();
        input::dispatch_key_combo(keys).await
    }

    async fn release_all_modifiers(&self) -> Result<(), String> {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.held_modifiers.clear();
        }
        input::dispatch_release_all_modifiers().await
    }

    async fn hardware_activity_counters(&self) -> Result<HardwareActivityCounters, String> {
        let fallback_cursor = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_cursor;
        self.ensure_event_tap_started();
        input::dispatch_hardware_activity_counters(&self.event_tap_counters, fallback_cursor).await
    }

    async fn clipboard_read_snapshot(&self) -> Result<ClipboardSnapshot, String> {
        let path = Path::new(PBPASTE_BIN);
        if !tokio::fs::metadata(path)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            return Err("pbpaste unavailable".into());
        }
        let output = run_clean_command_output(path, &[]).await?;
        let text = String::from_utf8_lossy(&output.stdout).to_string();
        let ownership_marker = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.last_marker
                .as_ref()
                .filter(|(saved_text, _)| saved_text == &text)
                .map(|(_, marker)| marker.clone())
        };
        Ok(ClipboardSnapshot {
            text: (!text.is_empty()).then_some(text),
            ownership_marker,
        })
    }

    async fn clipboard_write_with_marker(
        &self,
        text: &str,
        marker: Option<&str>,
    ) -> Result<(), String> {
        let path = Path::new(PBCOPY_BIN);
        if !tokio::fs::metadata(path)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            return Err("pbcopy unavailable".into());
        }
        run_clean_command_with_stdin(path, &[], text.as_bytes(), CLIPBOARD_CMD_TIMEOUT).await?;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.last_marker = marker.map(|m| (text.to_string(), m.to_string()));
        Ok(())
    }

    async fn clipboard_clear(&self) -> Result<(), String> {
        self.clipboard_write_with_marker("", None).await
    }

    async fn capabilities(&self) -> Result<DriverCapabilities, String> {
        #[cfg(target_os = "macos")]
        let (input_available, accessibility_available, capture_available) = {
            let snap = tokio::task::spawn_blocking(perms::probe_permissions)
                .await
                .map_err(|e| format!("macOS permissions probe failed: {e}"))?;
            (snap.post_event, snap.accessibility, snap.screen_capture)
        };
        #[cfg(not(target_os = "macos"))]
        let (input_available, accessibility_available, capture_available) = {
            let sc_bin = tokio::fs::metadata(capture::SCREENCAPTURE_BIN)
                .await
                .map(|m| m.is_file())
                .unwrap_or(false);
            (false, false, sc_bin)
        };
        Ok(DriverCapabilities {
            platform: "macos".into(),
            driver_kind: "macos".into(),
            input_available,
            accessibility_available,
            capture_available,
            window_lock_supported: true,
            app_launcher_supported: true,
        })
    }

    async fn list_displays(&self) -> Result<Vec<DisplayInfo>, String> {
        capture::dispatch_list_displays().await
    }

    async fn list_windows(&self, include_minimized: bool) -> Result<Vec<WindowInfo>, String> {
        capture::dispatch_list_windows(self.excluded_hud_window_ids(), include_minimized).await
    }

    async fn active_controls(
        &self,
        window_id: Option<&str>,
        max_depth: Option<u32>,
    ) -> Result<Vec<DesktopControlNode>, String> {
        ax::dispatch_active_controls(window_id, max_depth, self.excluded_hud_window_ids()).await
    }

    async fn background_controls(
        &self,
        window_id: &str,
        max_depth: Option<u32>,
    ) -> Result<Vec<DesktopControlNode>, String> {
        self.active_controls(Some(window_id), max_depth).await
    }

    async fn foreground_identity(&self) -> Result<ForegroundWindowIdentity, String> {
        capture::dispatch_foreground_identity(self.excluded_hud_window_ids()).await
    }

    async fn direct_invoke(
        &self,
        control_id: &str,
        action: &str,
        _window_id: Option<&str>,
        value: Option<Value>,
    ) -> Result<Value, String> {
        ax::dispatch_direct_invoke(control_id, action, value).await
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
        let locked_window_id = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .locked_window_id
            .clone();
        let effective_window_id =
            resolve_macos_capture_window(locked_window_id.as_deref(), window_id)?;
        #[cfg(test)]
        if let Some((_, displays)) = &self.capture_fixture {
            capture::resolve_macos_capture_target(
                display_id,
                effective_window_id.as_deref(),
                displays,
            )?;
            panic!("bridge fallback fixture unexpectedly resolved a native capture target");
        }
        capture::dispatch_capture_frame(
            display_id,
            effective_window_id,
            max_width,
            format,
            self.excluded_hud_window_ids(),
        )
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
        let (locked_window_id, held_modifiers) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (st.locked_window_id.clone(), st.held_modifiers.clone())
        };
        let (display_count, permissions, sc_kit) = tokio::task::spawn_blocking(|| {
            let sc_bin = Path::new(capture::SCREENCAPTURE_BIN).is_file();
            let pbcopy_bin = Path::new(PBCOPY_BIN).is_file();
            let pbpaste_bin = Path::new(PBPASTE_BIN).is_file();
            #[cfg(target_os = "macos")]
            {
                let disp_count = capture::native_list_displays().map_or(0, |d| d.len());
                let snap = perms::probe_permissions();
                let sck = capture::screen_capture_kit_available();
                (
                    disp_count,
                    snap.to_diagnostics_json(sc_bin, pbcopy_bin, pbpaste_bin, sck),
                    sck,
                )
            }
            #[cfg(not(target_os = "macos"))]
            {
                (
                    0usize,
                    json!({
                        "screencapture": sc_bin,
                        "pbcopy": pbcopy_bin,
                        "pbpaste": pbpaste_bin,
                    }),
                    false,
                )
            }
        })
        .await
        .map_err(|e| format!("macOS diagnostics probe failed: {e}"))?;
        let tap_active = self.event_tap_counters.is_tap_active();
        Ok(DriverDiagnostics {
            platform: "macos".into(),
            driver_kind: "macos".into(),
            display_count,
            locked_window_id,
            held_modifiers,
            permissions,
            notes: vec![format!(
                "macOS native driver (ScreenCaptureKit={sc_kit}, CGEventTap={tap_active}, env_clear, zero shell, zero keychain)"
            )],
        })
    }
}

#[cfg(test)]
#[path = "driver_macos_tests.rs"]
mod tests;
