//! macOS native input synthesis (`CGEventPost(kCGHIDEventTap)` with synthetic
//! user-data marker) and background `CGEventTap` physical provenance monitor.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::driver::{CursorPoint, HardwareActivityCounters};

#[path = "driver_macos_keymap.rs"]
mod keymap;
#[cfg(target_os = "macos")]
#[path = "driver_macos_input_native.rs"]
mod native;
#[cfg(target_os = "macos")]
#[path = "driver_macos_tap_native.rs"]
mod tap_native;

pub use keymap::{
    macos_keycode_for_token, macos_modifier_flag_for_keycode, macos_modifier_flags_from_tokens,
};
#[cfg(target_os = "macos")]
use native::{
    native_cursor_location, native_key_combo, native_key_press, native_mouse_click,
    native_mouse_drag, native_mouse_move, native_mouse_scroll, native_release_all_modifiers,
    native_type_text,
};
#[cfg(target_os = "macos")]
pub(crate) use tap_native::start_event_tap_if_permitted;

/// Upper-32-bit magic tag stamped into `kCGEventSourceUserData` on every
/// synthetic event posted by this driver (`"AGIS"`), combined with the host PID
/// so our `CGEventTap` listener cleanly ignores our own injected events.
pub const MACOS_SYNTHETIC_EVENT_MAGIC: i64 = 0x4147_4953_0000_0000;

/// CoreGraphics event type emitted when macOS temporarily disables an event
/// tap due to callback timeout (for example across sleep/wake).
pub const MACOS_CG_EVENT_TAP_DISABLED_TIMEOUT: u32 = 0xFFFF_FFFE;
/// CoreGraphics event type emitted when the system or user disables an event tap.
pub const MACOS_CG_EVENT_TAP_DISABLED_USER: u32 = 0xFFFF_FFFF;

/// Lifecycle action taken by the macOS `CGEventTap` callback for a `CGEventType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacOsTapEventAction {
    /// Re-enable the tap port via `CGEventTapEnable(port, true)` and stay alive.
    ReenableTap,
    /// Exit only the current tap thread so future calls may retry if permitted.
    StopCurrentThread,
    /// Classify and record a regular HID event.
    ProcessEvent,
}

/// Classifies an incoming `CGEventTap` `event_type` into its lifecycle action.
pub const fn classify_macos_tap_event_action(event_type: u32) -> MacOsTapEventAction {
    match event_type {
        MACOS_CG_EVENT_TAP_DISABLED_TIMEOUT => MacOsTapEventAction::ReenableTap,
        MACOS_CG_EVENT_TAP_DISABLED_USER => MacOsTapEventAction::StopCurrentThread,
        _ => MacOsTapEventAction::ProcessEvent,
    }
}

/// Returns the process-scoped `kCGEventSourceUserData` marker stamped onto
/// every synthetic `CGEvent` posted by this process.
pub fn macos_synthetic_event_marker() -> i64 {
    MACOS_SYNTHETIC_EVENT_MAGIC | i64::from(std::process::id())
}

/// Input event provenance determined by the macOS `CGEventTap` monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacOsEventProvenance {
    /// Synthetic event posted by this host process (matched our marker).
    Synthetic,
    /// Physical hardware HID event (`kCGEventSourceUnixProcessID == 0`).
    Physical,
    /// Injected by another local process (non-zero PID, non-matching marker).
    ExternalInjected,
}

/// Classifies a `CGEvent` from its `kCGEventSourceUnixProcessID` and
/// `kCGEventSourceUserData` integer fields against `our_marker`.
pub fn classify_macos_event_provenance(
    source_pid: i64,
    user_data: i64,
    our_marker: i64,
) -> MacOsEventProvenance {
    if user_data == our_marker {
        MacOsEventProvenance::Synthetic
    } else if source_pid == 0 {
        MacOsEventProvenance::Physical
    } else {
        MacOsEventProvenance::ExternalInjected
    }
}

/// Returns `true` strictly for physical user hardware events that count toward
/// human takeover detection.
pub const fn is_physical_takeover_event(provenance: MacOsEventProvenance) -> bool {
    matches!(provenance, MacOsEventProvenance::Physical)
}

/// Lock-free physical input activity counters updated by the macOS `CGEventTap`
/// background runloop thread.
pub struct MacOsEventTapCounters {
    mouse_events: AtomicU64,
    key_events: AtomicU64,
    cursor_x_bits: AtomicU64,
    cursor_y_bits: AtomicU64,
    has_cursor: AtomicBool,
    tap_running: AtomicBool,
    tap_active: AtomicBool,
    stop_requested: AtomicBool,
}

impl Default for MacOsEventTapCounters {
    fn default() -> Self {
        Self::new()
    }
}

impl MacOsEventTapCounters {
    pub fn new() -> Self {
        Self {
            mouse_events: AtomicU64::new(0),
            key_events: AtomicU64::new(0),
            cursor_x_bits: AtomicU64::new(0.0f64.to_bits()),
            cursor_y_bits: AtomicU64::new(0.0f64.to_bits()),
            has_cursor: AtomicBool::new(false),
            tap_running: AtomicBool::new(false),
            tap_active: AtomicBool::new(false),
            stop_requested: AtomicBool::new(false),
        }
    }

    /// Records a classified event. Synthetic events never increment physical
    /// mouse/key takeover counters.
    pub fn record_event(
        &self,
        provenance: MacOsEventProvenance,
        is_key: bool,
        is_mouse: bool,
        cursor: Option<CursorPoint>,
    ) {
        if let Some(pt) = cursor {
            if pt.x.is_finite() && pt.y.is_finite() {
                self.cursor_x_bits.store(pt.x.to_bits(), Ordering::Relaxed);
                self.cursor_y_bits.store(pt.y.to_bits(), Ordering::Relaxed);
                self.has_cursor.store(true, Ordering::Release);
            }
        }
        if !is_physical_takeover_event(provenance) {
            return;
        }
        if is_mouse {
            self.mouse_events.fetch_add(1, Ordering::Relaxed);
        }
        if is_key {
            self.key_events.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Snapshots physical `mouse_events` / `key_events` alongside the freshest
    /// cursor coordinate. Always prefers finite `live_cursor` queried directly
    /// from CoreGraphics over the asynchronous `CGEventTap` cache so cursor
    /// borrows and in-place clicks never see stale pointer coordinates; falls
    /// back to the cached tap cursor only when `live_cursor` is unavailable,
    /// then `fallback_cursor`.
    pub fn snapshot(
        &self,
        live_cursor: Option<CursorPoint>,
        fallback_cursor: CursorPoint,
    ) -> HardwareActivityCounters {
        let cursor = live_cursor
            .filter(|pt| pt.x.is_finite() && pt.y.is_finite())
            .or_else(|| {
                self.has_cursor
                    .load(Ordering::Acquire)
                    .then(|| CursorPoint {
                        x: f64::from_bits(self.cursor_x_bits.load(Ordering::Relaxed)),
                        y: f64::from_bits(self.cursor_y_bits.load(Ordering::Relaxed)),
                    })
            })
            .unwrap_or(fallback_cursor);
        HardwareActivityCounters {
            mouse_events: self.mouse_events.load(Ordering::Relaxed),
            key_events: self.key_events.load(Ordering::Relaxed),
            cursor,
        }
    }

    /// Atomically claims the background `CGEventTap` thread slot if the driver
    /// has not been permanently stopped and no tap thread is currently running.
    pub fn try_claim_tap_thread(&self) -> bool {
        if self.stop_requested.load(Ordering::Acquire) {
            return false;
        }
        if self
            .tap_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        if self.stop_requested.load(Ordering::Acquire) {
            self.tap_running.store(false, Ordering::Release);
            return false;
        }
        true
    }

    /// Releases the background `CGEventTap` thread slot and clears `tap_active`
    /// so later calls can retry if Input Monitoring is granted afterwards.
    pub fn release_tap_thread(&self) {
        self.tap_active.store(false, Ordering::Release);
        self.tap_running.store(false, Ordering::Release);
    }

    pub fn is_tap_running(&self) -> bool {
        self.tap_running.load(Ordering::Acquire)
    }

    pub fn is_tap_active(&self) -> bool {
        self.tap_active.load(Ordering::Acquire)
    }

    pub fn request_stop(&self) {
        self.stop_requested.store(true, Ordering::Release);
    }

    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn set_tap_active(&self, active: bool) {
        self.tap_active.store(active, Ordering::Release);
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn stop_requested(&self) -> bool {
        self.stop_requested.load(Ordering::Acquire)
    }
}

pub(crate) async fn dispatch_mouse_move(x: f64, y: f64) -> Result<(), String> {
    if !x.is_finite() || !y.is_finite() {
        return Err("mouse_move coordinates must be finite".into());
    }
    #[cfg(target_os = "macos")]
    {
        tokio::task::spawn_blocking(move || native_mouse_move(x, y))
            .await
            .map_err(|e| format!("macOS mouse_move task failed: {e}"))?
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("macOS CGEvent mouse synthesis unavailable on non-macOS host".into())
    }
}

pub(crate) async fn dispatch_mouse_click(
    x: f64,
    y: f64,
    button: agistack_runtime::DesktopMouseButton,
    clicks: u8,
    modifiers: &[String],
) -> Result<(), String> {
    if !x.is_finite() || !y.is_finite() {
        return Err("mouse_click coordinates must be finite".into());
    }
    let _ = macos_modifier_flags_from_tokens(modifiers)?;
    #[cfg(target_os = "macos")]
    {
        let mods = modifiers.to_vec();
        tokio::task::spawn_blocking(move || native_mouse_click(x, y, button, clicks, &mods))
            .await
            .map_err(|e| format!("macOS mouse_click task failed: {e}"))?
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (button, clicks);
        Err("macOS CGEvent mouse click unavailable on non-macOS host".into())
    }
}

pub(crate) async fn dispatch_mouse_drag(
    from_x: f64,
    from_y: f64,
    to_x: f64,
    to_y: f64,
    button: agistack_runtime::DesktopMouseButton,
    duration_ms: Option<u64>,
) -> Result<(), String> {
    if !from_x.is_finite() || !from_y.is_finite() || !to_x.is_finite() || !to_y.is_finite() {
        return Err("mouse_drag coordinates must be finite".into());
    }
    #[cfg(target_os = "macos")]
    {
        tokio::task::spawn_blocking(move || {
            native_mouse_drag(from_x, from_y, to_x, to_y, button, duration_ms)
        })
        .await
        .map_err(|e| format!("macOS mouse_drag task failed: {e}"))?
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (button, duration_ms);
        Err("macOS CGEvent mouse drag unavailable on non-macOS host".into())
    }
}

pub(crate) async fn dispatch_mouse_scroll(
    x: f64,
    y: f64,
    delta_x: f64,
    delta_y: f64,
) -> Result<(), String> {
    if !x.is_finite() || !y.is_finite() || !delta_x.is_finite() || !delta_y.is_finite() {
        return Err("mouse_scroll values must be finite".into());
    }
    #[cfg(target_os = "macos")]
    {
        tokio::task::spawn_blocking(move || native_mouse_scroll(x, y, delta_x, delta_y))
            .await
            .map_err(|e| format!("macOS mouse_scroll task failed: {e}"))?
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("macOS CGEvent mouse scroll unavailable on non-macOS host".into())
    }
}

pub(crate) async fn dispatch_type_text(text: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let owned = text.to_owned();
        tokio::task::spawn_blocking(move || native_type_text(&owned))
            .await
            .map_err(|e| format!("macOS type_text task failed: {e}"))?
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = text;
        Err("macOS CGEvent keyboard synthesis unavailable on non-macOS host".into())
    }
}

pub(crate) async fn dispatch_key_press(key: &str, modifiers: &[String]) -> Result<(), String> {
    let _ = macos_keycode_for_token(key)?;
    let _ = macos_modifier_flags_from_tokens(modifiers)?;
    #[cfg(target_os = "macos")]
    {
        let k = key.to_owned();
        let mods = modifiers.to_vec();
        tokio::task::spawn_blocking(move || native_key_press(&k, &mods))
            .await
            .map_err(|e| format!("macOS key_press task failed: {e}"))?
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("macOS CGEvent key press unavailable on non-macOS host".into())
    }
}

pub(crate) async fn dispatch_key_combo(keys: &[String]) -> Result<(), String> {
    if keys.is_empty() {
        return Err("key_combo requires at least one key".into());
    }
    for token in keys {
        let _ = macos_keycode_for_token(token)?;
    }
    #[cfg(target_os = "macos")]
    {
        let owned = keys.to_vec();
        tokio::task::spawn_blocking(move || native_key_combo(&owned))
            .await
            .map_err(|e| format!("macOS key_combo task failed: {e}"))?
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("macOS CGEvent key combo unavailable on non-macOS host".into())
    }
}

pub(crate) async fn dispatch_release_all_modifiers() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        tokio::task::spawn_blocking(native_release_all_modifiers)
            .await
            .map_err(|e| format!("macOS release_all_modifiers task failed: {e}"))?
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(())
    }
}

pub(crate) async fn dispatch_hardware_activity_counters(
    counters: &MacOsEventTapCounters,
    fallback_cursor: CursorPoint,
) -> Result<HardwareActivityCounters, String> {
    #[cfg(target_os = "macos")]
    let live_cursor = tokio::task::spawn_blocking(native_cursor_location)
        .await
        .ok()
        .flatten();
    #[cfg(not(target_os = "macos"))]
    let live_cursor = None;
    Ok(counters.snapshot(live_cursor, fallback_cursor))
}
