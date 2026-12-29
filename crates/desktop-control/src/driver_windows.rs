//! Windows native desktop driver (`WGC`/GDI capture with verified
//! `WDA_EXCLUDEFROMCAPTURE` + virtual-adapter HideFallback, `SendInput` +
//! `WH_*_LL` physical provenance, out-of-process Job-Object UIA helper,
//! Win32 Clipboard with marker, and `ShellExecuteExW` `ms-settings:` launcher).

use std::sync::{Arc, Mutex as StdMutex};

use agistack_desktop_surface_protocol::CaptureExclusionMode;
use agistack_runtime::DesktopMouseButton;
use async_trait::async_trait;
use serde_json::{json, Value};

use crate::clipboard::ClipboardSnapshot;
#[cfg(not(target_os = "windows"))]
use crate::driver::CursorPoint;
use crate::driver::{
    spawn_allowlisted_app, AppLaunchAllowlist, CapturedFrame, DesktopControlNode,
    DesktopNativeDriver, DisplayInfo, DriverCapabilities, DriverDiagnostics,
    ForegroundWindowIdentity, HardwareActivityCounters, WindowInfo, WindowLockState,
};
use crate::hud_exclusion::HudExclusionRegistry;
use crate::protected_entry::ProtectedEntryState;

#[path = "driver_windows_capture.rs"]
pub mod capture;
#[path = "driver_windows_input.rs"]
pub mod input;
#[path = "driver_windows_uia.rs"]
pub mod uia;

#[cfg(test)]
#[path = "driver_windows_policy_tests.rs"]
mod policy_tests;
#[cfg(test)]
#[path = "driver_windows_tests.rs"]
mod tests;

#[cfg(target_os = "windows")]
pub use uia::run_uia_helper_stdio;
pub use uia::UIA_HELPER_ARG;

/// Production Windows native driver implementing [`DesktopNativeDriver`].
pub struct WindowsDesktopDriver {
    locked_window: StdMutex<Option<String>>,
    allowlist: AppLaunchAllowlist,
    hud_exclusion: StdMutex<Option<Arc<HudExclusionRegistry>>>,
    #[cfg(not(target_os = "windows"))]
    hook_counters: Arc<input::WindowsHookCounters>,
    #[cfg(target_os = "windows")]
    native_hooks: StdMutex<Option<input::hooks_native::NativeHookGuard>>,
}

impl WindowsDesktopDriver {
    pub fn new() -> Self {
        Self {
            locked_window: StdMutex::new(None),
            allowlist: AppLaunchAllowlist::default_platform(),
            hud_exclusion: StdMutex::new(None),
            #[cfg(not(target_os = "windows"))]
            hook_counters: Arc::new(input::WindowsHookCounters::new()),
            #[cfg(target_os = "windows")]
            native_hooks: StdMutex::new(None),
        }
    }

    pub fn with_allowlist(mut self, allowlist: AppLaunchAllowlist) -> Self {
        self.allowlist = allowlist;
        self
    }

    /// Returns deduplicated, sorted non-zero companion HUD `HWND` IDs from the
    /// attached [`HudExclusionRegistry`].
    pub fn excluded_hud_hwnds(&self) -> Vec<u64> {
        let guard = self.hud_exclusion.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .as_deref()
            .map(capture::build_hud_exclusion_hwnds)
            .unwrap_or_default()
    }

    /// Returns the companion-reported [`CaptureExclusionMode`] (or `Unavailable`).
    pub fn hud_exclusion_mode(&self) -> CaptureExclusionMode {
        let guard = self.hud_exclusion.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .as_deref()
            .map(HudExclusionRegistry::capture_exclusion_mode)
            .unwrap_or(CaptureExclusionMode::Unavailable)
    }

    fn current_locked_window(&self) -> Option<String> {
        self.locked_window
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    #[cfg(target_os = "windows")]
    fn ensure_native_hooks(&self) {
        let mut guard = self.native_hooks.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            if let Ok(hooks) = input::hooks_native::NativeHookGuard::start() {
                *guard = Some(hooks);
            }
        }
    }
}

impl Default for WindowsDesktopDriver {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl DesktopNativeDriver for WindowsDesktopDriver {
    fn platform(&self) -> &'static str {
        "windows"
    }

    fn driver_kind(&self) -> &'static str {
        "windows_wgc_sendinput_uia"
    }

    fn attach_hud_exclusion(&self, registry: Arc<HudExclusionRegistry>) {
        *self.hud_exclusion.lock().unwrap_or_else(|e| e.into_inner()) = Some(registry);
    }

    async fn protected_entry_state(&self) -> ProtectedEntryState {
        uia::dispatch_protected_entry_state(self.excluded_hud_hwnds()).await
    }

    async fn open_permission_settings(&self, permission: &str) -> Result<bool, String> {
        input::dispatch_open_permission_settings(permission).await
    }

    async fn mouse_move(&self, x: f64, y: f64) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        self.ensure_native_hooks();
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
        #[cfg(target_os = "windows")]
        self.ensure_native_hooks();
        input::dispatch_mouse_click(Some(x), Some(y), button, clicks, modifiers.to_vec()).await
    }

    async fn mouse_click_in_place(
        &self,
        button: DesktopMouseButton,
        clicks: u8,
        modifiers: &[String],
    ) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        self.ensure_native_hooks();
        input::dispatch_mouse_click(None, None, button, clicks, modifiers.to_vec()).await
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
        #[cfg(target_os = "windows")]
        self.ensure_native_hooks();
        input::dispatch_mouse_drag(from_x, from_y, to_x, to_y, button, duration_ms).await
    }

    async fn mouse_scroll(&self, x: f64, y: f64, delta_x: f64, delta_y: f64) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        self.ensure_native_hooks();
        input::dispatch_mouse_scroll(Some(x), Some(y), delta_x, delta_y).await
    }

    async fn mouse_scroll_in_place(&self, delta_x: f64, delta_y: f64) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        self.ensure_native_hooks();
        input::dispatch_mouse_scroll(None, None, delta_x, delta_y).await
    }

    async fn type_text(&self, text: &str) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        self.ensure_native_hooks();
        input::dispatch_type_text(text.to_owned()).await
    }

    async fn key_press(&self, key: &str, modifiers: &[String]) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        self.ensure_native_hooks();
        input::dispatch_key_press(key.to_owned(), modifiers.to_vec()).await
    }

    async fn key_combo(&self, keys: &[String]) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        self.ensure_native_hooks();
        input::dispatch_key_combo(keys.to_vec()).await
    }

    async fn release_all_modifiers(&self) -> Result<(), String> {
        input::dispatch_release_all_modifiers().await
    }

    async fn hardware_activity_counters(&self) -> Result<HardwareActivityCounters, String> {
        #[cfg(target_os = "windows")]
        {
            self.ensure_native_hooks();
            tokio::task::spawn_blocking(input::hooks_native::native_hardware_counters)
                .await
                .map_err(|e| format!("Windows hardware counter read failed: {e}"))
        }
        #[cfg(not(target_os = "windows"))]
        {
            Ok(self.hook_counters.snapshot(None, CursorPoint::default()))
        }
    }

    async fn clipboard_read_snapshot(&self) -> Result<ClipboardSnapshot, String> {
        input::dispatch_clipboard_read().await
    }

    async fn clipboard_write_with_marker(
        &self,
        text: &str,
        marker: Option<&str>,
    ) -> Result<(), String> {
        input::dispatch_clipboard_write(text.to_owned(), marker.map(str::to_owned)).await
    }

    async fn clipboard_clear(&self) -> Result<(), String> {
        input::dispatch_clipboard_clear().await
    }

    async fn capabilities(&self) -> Result<DriverCapabilities, String> {
        #[cfg(target_os = "windows")]
        let capture_available = tokio::task::spawn_blocking(capture::probe_capture_ready)
            .await
            .map(|(ready, _)| ready)
            .unwrap_or(false);
        #[cfg(not(target_os = "windows"))]
        let capture_available = false;

        Ok(DriverCapabilities {
            platform: self.platform().into(),
            driver_kind: self.driver_kind().into(),
            input_available: cfg!(target_os = "windows"),
            accessibility_available: cfg!(target_os = "windows"),
            capture_available,
            window_lock_supported: true,
            app_launcher_supported: true,
        })
    }

    async fn list_displays(&self) -> Result<Vec<DisplayInfo>, String> {
        capture::dispatch_list_displays().await
    }

    async fn list_windows(&self, include_minimized: bool) -> Result<Vec<WindowInfo>, String> {
        capture::dispatch_list_windows(self.excluded_hud_hwnds(), include_minimized).await
    }

    async fn active_controls(
        &self,
        window_id: Option<&str>,
        max_depth: Option<u32>,
    ) -> Result<Vec<DesktopControlNode>, String> {
        let locked = self.current_locked_window();
        let effective = capture::resolve_windows_capture_window(locked.as_deref(), window_id)?;
        uia::dispatch_active_controls(effective.as_deref(), max_depth, self.excluded_hud_hwnds())
            .await
    }

    async fn background_controls(
        &self,
        window_id: &str,
        max_depth: Option<u32>,
    ) -> Result<Vec<DesktopControlNode>, String> {
        let locked = self.current_locked_window();
        let effective =
            capture::resolve_windows_capture_window(locked.as_deref(), Some(window_id))?;
        uia::dispatch_active_controls(effective.as_deref(), max_depth, self.excluded_hud_hwnds())
            .await
    }

    async fn foreground_identity(&self) -> Result<ForegroundWindowIdentity, String> {
        capture::dispatch_foreground_identity(self.excluded_hud_hwnds()).await
    }

    async fn direct_invoke(
        &self,
        control_id: &str,
        action: &str,
        window_id: Option<&str>,
        value: Option<Value>,
    ) -> Result<Value, String> {
        let locked = self.current_locked_window();
        let effective = capture::resolve_windows_capture_window(locked.as_deref(), window_id)?;
        uia::dispatch_direct_invoke(
            control_id,
            action,
            effective.as_deref(),
            value,
            self.excluded_hud_hwnds(),
        )
        .await
    }

    async fn set_window_lock(&self, window_id: Option<&str>) -> Result<WindowLockState, String> {
        let normalized = match window_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => {
                let parsed = capture::parse_windows_hwnd(raw)
                    .ok_or_else(|| format!("invalid Windows HWND '{raw}' for window_lock"))?;
                Some(capture::format_windows_hwnd(parsed))
            }
            None => None,
        };
        let mut guard = self.locked_window.lock().unwrap_or_else(|e| e.into_inner());
        *guard = normalized.clone();
        Ok(WindowLockState {
            locked_window_id: normalized,
        })
    }

    async fn window_lock_state(&self) -> Result<WindowLockState, String> {
        Ok(WindowLockState {
            locked_window_id: self.current_locked_window(),
        })
    }

    async fn capture_frame(
        &self,
        display_id: Option<&str>,
        window_id: Option<&str>,
        max_width: Option<u32>,
        format: Option<&str>,
    ) -> Result<CapturedFrame, String> {
        let locked = self.current_locked_window();
        let effective_window =
            capture::resolve_windows_capture_window(locked.as_deref(), window_id)?;
        capture::dispatch_capture_frame(
            display_id,
            effective_window,
            max_width,
            format,
            self.excluded_hud_hwnds(),
            self.hud_exclusion_mode(),
        )
        .await
    }

    async fn launch_app(&self, app_id: &str, args: &[String]) -> Result<Value, String> {
        let validated = self.allowlist.validate(app_id, args)?;
        let pid = spawn_allowlisted_app(&validated)?;
        Ok(json!({
            "ok": true,
            "app_id": validated.app_id,
            "executable": validated.executable.to_string_lossy(),
            "pid": pid,
            "platform": "windows",
        }))
    }

    async fn diagnostics(&self) -> Result<DriverDiagnostics, String> {
        let displays = self.list_displays().await.unwrap_or_default();
        let hud_count = self.excluded_hud_hwnds().len();
        let hud_mode = self.hud_exclusion_mode();
        #[cfg(target_os = "windows")]
        let (capture_ready, wgc_ready) = tokio::task::spawn_blocking(capture::probe_capture_ready)
            .await
            .unwrap_or((false, false));
        #[cfg(not(target_os = "windows"))]
        let (capture_ready, wgc_ready) = (false, false);

        Ok(DriverDiagnostics {
            platform: self.platform().into(),
            driver_kind: self.driver_kind().into(),
            display_count: displays.len(),
            locked_window_id: self.current_locked_window(),
            held_modifiers: Vec::new(),
            permissions: json!({
                "capture_ready": capture_ready,
                "wgc_available": wgc_ready,
                "input_available": cfg!(target_os = "windows"),
                "uia_helper_mode": UIA_HELPER_ARG,
                "hud_exclusion_windows": hud_count,
                "hud_exclusion_mode": format!("{hud_mode:?}"),
                "settings_uris": {
                    "microphone": input::WINDOWS_SETTINGS_MICROPHONE,
                    "accessibility": input::WINDOWS_SETTINGS_ACCESSIBILITY,
                    "screen": input::WINDOWS_SETTINGS_SCREEN,
                    "automation": input::WINDOWS_SETTINGS_AUTOMATION,
                },
            }),
            notes: vec![
                "WGC + GDI capture with WDA_EXCLUDEFROMCAPTURE verification and virtual-adapter HideFallback".into(),
                "SendInput (dwExtraInfo 0x44445645) + WH_MOUSE_LL/WH_KEYBOARD_LL physical provenance".into(),
                "Out-of-process Job-Object UIA helper (--agistack-uia-helper) with ES_PASSWORD/IsPassword filtering".into(),
            ],
        })
    }
}
