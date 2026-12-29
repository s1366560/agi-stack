//! Windows input synthesis policy (`SendInput` marker `0x4444_5645`),
//! `WH_MOUSE_LL` / `WH_KEYBOARD_LL` physical provenance classification,
//! virtual-desktop coordinate normalization, Win32 virtual-key mapping,
//! strict `ms-settings:` URI allowlist, and async dispatchers.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use agistack_runtime::DesktopMouseButton;

use crate::clipboard::ClipboardSnapshot;
use crate::driver::{CursorPoint, HardwareActivityCounters};

#[cfg(target_os = "windows")]
#[path = "driver_windows_hooks_native.rs"]
pub(crate) mod hooks_native;
#[cfg(target_os = "windows")]
#[path = "driver_windows_input_native.rs"]
pub(crate) mod native;

/// Synthetic `SendInput` `dwExtraInfo` provenance tag (`0x4444_5645`, matching DeskDive).
pub const WINDOWS_SYNTHETIC_INPUT_MARKER: usize = 0x4444_5645;
/// `LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED` mask for `MSLLHOOKSTRUCT::flags`.
pub const WINDOWS_LLMHF_INJECTED_MASK: u32 = 0x0000_0001 | 0x0000_0002;
/// `LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED` mask for `KBDLLHOOKSTRUCT::flags`.
pub const WINDOWS_LLKHF_INJECTED_MASK: u32 = 0x0000_0010 | 0x0000_0002;

/// Strict allowlist of Windows Settings URIs opened via `ShellExecuteExW`.
pub const WINDOWS_SETTINGS_MICROPHONE: &str = "ms-settings:privacy-microphone";
pub const WINDOWS_SETTINGS_ACCESSIBILITY: &str = "ms-settings:easeofaccess";
pub const WINDOWS_SETTINGS_SCREEN: &str = "ms-settings:privacy";
pub const WINDOWS_SETTINGS_AUTOMATION: &str = "ms-settings:privacy";

/// Classification of an event observed by `WH_MOUSE_LL` or `WH_KEYBOARD_LL`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsInputProvenance {
    /// Genuine hardware HID event from the physical user.
    Physical,
    /// Synthetic event injected by AGI Stack (`dwExtraInfo == WINDOWS_SYNTHETIC_INPUT_MARKER`).
    Synthetic,
    /// Synthetic event injected by another process (`*_INJECTED` bit set without our marker).
    ExternalInjected,
}

/// Classifies a Win32 low-level hook event by its injected bitmask and `dwExtraInfo`.
pub fn classify_windows_input_provenance(
    flags: u32,
    injected_mask: u32,
    extra_info: usize,
) -> WindowsInputProvenance {
    if extra_info == WINDOWS_SYNTHETIC_INPUT_MARKER {
        WindowsInputProvenance::Synthetic
    } else if flags & injected_mask != 0 {
        WindowsInputProvenance::ExternalInjected
    } else {
        WindowsInputProvenance::Physical
    }
}

/// Returns `true` only for genuine hardware HID events that indicate human takeover.
pub fn is_physical_takeover_event(provenance: WindowsInputProvenance) -> bool {
    provenance == WindowsInputProvenance::Physical
}

/// Wait-free atomic counters populated by `WH_MOUSE_LL`/`WH_KEYBOARD_LL` hooks
/// (and unit tests on non-Windows targets).
#[derive(Debug, Default)]
pub struct WindowsHookCounters {
    mouse_events: AtomicU64,
    key_events: AtomicU64,
    cursor_x_bits: AtomicU64,
    cursor_y_bits: AtomicU64,
    has_cursor: AtomicBool,
}

impl WindowsHookCounters {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_mouse(
        &self,
        provenance: WindowsInputProvenance,
        is_takeover_action: bool,
        cursor: Option<CursorPoint>,
    ) {
        if !is_physical_takeover_event(provenance) {
            return;
        }
        if is_takeover_action {
            self.mouse_events.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(pt) = cursor {
            if pt.x.is_finite() && pt.y.is_finite() {
                self.cursor_x_bits.store(pt.x.to_bits(), Ordering::Relaxed);
                self.cursor_y_bits.store(pt.y.to_bits(), Ordering::Relaxed);
                self.has_cursor.store(true, Ordering::Relaxed);
            }
        }
    }

    pub fn record_key(&self, provenance: WindowsInputProvenance) {
        if is_physical_takeover_event(provenance) {
            self.key_events.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Reads current counters, preferring `live_cursor` (from `GetPhysicalCursorPos`)
    /// over cached hook coordinates, falling back to `fallback_cursor`.
    pub fn snapshot(
        &self,
        live_cursor: Option<CursorPoint>,
        fallback_cursor: CursorPoint,
    ) -> HardwareActivityCounters {
        let cursor = live_cursor.unwrap_or_else(|| {
            if self.has_cursor.load(Ordering::Relaxed) {
                CursorPoint {
                    x: f64::from_bits(self.cursor_x_bits.load(Ordering::Relaxed)),
                    y: f64::from_bits(self.cursor_y_bits.load(Ordering::Relaxed)),
                }
            } else {
                fallback_cursor
            }
        });
        HardwareActivityCounters {
            mouse_events: self.mouse_events.load(Ordering::Relaxed),
            key_events: self.key_events.load(Ordering::Relaxed),
            cursor,
        }
    }
}

/// Normalizes a virtual-desktop physical pixel coordinate into the `[0, 65535]`
/// space expected by `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`.
pub fn normalize_virtual_desktop_coord(coord: i32, origin: i32, span: i32) -> Result<i32, String> {
    if span <= 0 {
        return Err("Windows virtual desktop span must be positive".into());
    }
    let clamped = (i64::from(coord) - i64::from(origin)).clamp(0, i64::from(span - 1));
    if span == 1 {
        return Ok(0);
    }
    let denom = i64::from(span - 1);
    Ok(((clamped * 65_535 + denom / 2) / denom) as i32)
}

/// Maps canonical key tokens into Win32 `VIRTUAL_KEY` codes (`u16`).
pub fn windows_vk_for_token(token: &str) -> Result<u16, String> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Err("empty Windows key token".into());
    }
    let lower = trimmed.to_ascii_lowercase();
    let vk: u16 = match lower.as_str() {
        "return" | "enter" => 0x0D,
        "tab" => 0x09,
        "space" => 0x20,
        "backspace" | "delete_backward" => 0x08,
        "delete" | "del" | "forwarddelete" => 0x2E,
        "escape" | "esc" => 0x1B,
        "left" | "arrowleft" => 0x25,
        "up" | "arrowup" => 0x26,
        "right" | "arrowright" => 0x27,
        "down" | "arrowdown" => 0x28,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "page_up" => 0x21,
        "pagedown" | "page_down" => 0x22,
        "insert" => 0x2D,
        "capslock" | "caps_lock" => 0x14,
        "shift" | "lshift" | "shift_l" => 0xA0,
        "rshift" | "shift_r" => 0xA1,
        "ctrl" | "control" | "lctrl" | "control_l" => 0xA2,
        "rctrl" | "control_r" => 0xA3,
        "alt" | "option" | "lalt" | "alt_l" => 0xA4,
        "ralt" | "alt_r" => 0xA5,
        "meta" | "super" | "cmd" | "command" | "win" | "lwin" | "super_l" => 0x5B,
        "rwin" | "super_r" => 0x5C,
        "f1" => 0x70,
        "f2" => 0x71,
        "f3" => 0x72,
        "f4" => 0x73,
        "f5" => 0x74,
        "f6" => 0x75,
        "f7" => 0x76,
        "f8" => 0x77,
        "f9" => 0x78,
        "f10" => 0x79,
        "f11" => 0x7A,
        "f12" => 0x7B,
        "-" | "minus" => 0xBD,
        "=" | "equal" | "plus" => 0xBB,
        "[" | "bracketleft" => 0xDB,
        "]" | "bracketright" => 0xDD,
        "\\" | "backslash" => 0xDC,
        ";" | "semicolon" => 0xBA,
        "'" | "quote" | "apostrophe" => 0xDE,
        "," | "comma" => 0xBC,
        "." | "period" => 0xBE,
        "/" | "slash" => 0xBF,
        "`" | "grave" => 0xC0,
        _ => {
            let mut chars = trimmed.chars();
            if let (Some(ch), None) = (chars.next(), chars.next()) {
                let upper = ch.to_ascii_uppercase();
                if upper.is_ascii_alphanumeric() {
                    return Ok(upper as u16);
                }
            }
            return Err(format!("unsupported Windows virtual key token '{token}'"));
        }
    };
    Ok(vk)
}

/// Returns `true` when `vk` / extended scan code requires `KEYEVENTF_EXTENDEDKEY`.
pub fn is_extended_vk(vk: u16, scan_ex: u32) -> bool {
    let prefix = (scan_ex >> 8) & 0xFF;
    if prefix == 0xE0 || prefix == 0xE1 {
        return true;
    }
    matches!(
        vk,
        0x21..=0x28 // PageUp, PageDown, End, Home, Left, Up, Right, Down
            | 0x2D  // Insert
            | 0x2E  // Delete
            | 0x5B  // LWin
            | 0x5C  // RWin
            | 0xA3  // RControl
            | 0xA5 // RMenu
    )
}

/// Resolves a logical permission name strictly to a fixed `ms-settings:` URI.
/// Rejects raw URIs, shell executables, or unknown tokens.
pub fn resolve_windows_settings_uri(permission: &str) -> Result<&'static str, String> {
    match permission.trim().to_ascii_lowercase().as_str() {
        "microphone" | "mic" => Ok(WINDOWS_SETTINGS_MICROPHONE),
        "accessibility" | "input" | "uia" => Ok(WINDOWS_SETTINGS_ACCESSIBILITY),
        "screen" | "screen_recording" | "capture" => Ok(WINDOWS_SETTINGS_SCREEN),
        "automation" => Ok(WINDOWS_SETTINGS_AUTOMATION),
        other => Err(format!(
            "unsupported Windows permission settings target '{other}'"
        )),
    }
}

pub(crate) async fn dispatch_mouse_move(x: f64, y: f64) -> Result<(), String> {
    if !x.is_finite() || !y.is_finite() {
        return Err("Windows mouse_move coordinates must be finite".into());
    }
    #[cfg(target_os = "windows")]
    {
        tokio::task::spawn_blocking(move || native::native_mouse_move(x, y))
            .await
            .map_err(|e| format!("Windows mouse_move task failed: {e}"))?
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (x, y);
        Err("Windows mouse_move unavailable on non-Windows target".into())
    }
}

pub(crate) async fn dispatch_mouse_click(
    x: Option<f64>,
    y: Option<f64>,
    button: DesktopMouseButton,
    clicks: u8,
    modifiers: Vec<String>,
) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        tokio::task::spawn_blocking(move || {
            native::native_mouse_click(x, y, button, clicks, &modifiers)
        })
        .await
        .map_err(|e| format!("Windows mouse_click task failed: {e}"))?
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (x, y, button, clicks, modifiers);
        Err("Windows mouse_click unavailable on non-Windows target".into())
    }
}

pub(crate) async fn dispatch_mouse_drag(
    from_x: f64,
    from_y: f64,
    to_x: f64,
    to_y: f64,
    button: DesktopMouseButton,
    duration_ms: Option<u64>,
) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        tokio::task::spawn_blocking(move || {
            native::native_mouse_drag(from_x, from_y, to_x, to_y, button, duration_ms)
        })
        .await
        .map_err(|e| format!("Windows mouse_drag task failed: {e}"))?
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (from_x, from_y, to_x, to_y, button, duration_ms);
        Err("Windows mouse_drag unavailable on non-Windows target".into())
    }
}

pub(crate) async fn dispatch_mouse_scroll(
    x: Option<f64>,
    y: Option<f64>,
    delta_x: f64,
    delta_y: f64,
) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        tokio::task::spawn_blocking(move || native::native_mouse_scroll(x, y, delta_x, delta_y))
            .await
            .map_err(|e| format!("Windows mouse_scroll task failed: {e}"))?
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (x, y, delta_x, delta_y);
        Err("Windows mouse_scroll unavailable on non-Windows target".into())
    }
}

pub(crate) async fn dispatch_type_text(text: String) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        tokio::task::spawn_blocking(move || native::native_type_text(&text))
            .await
            .map_err(|e| format!("Windows type_text task failed: {e}"))?
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = text;
        Err("Windows type_text unavailable on non-Windows target".into())
    }
}

pub(crate) async fn dispatch_key_press(key: String, modifiers: Vec<String>) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        tokio::task::spawn_blocking(move || native::native_key_press(&key, &modifiers))
            .await
            .map_err(|e| format!("Windows key_press task failed: {e}"))?
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (key, modifiers);
        Err("Windows key_press unavailable on non-Windows target".into())
    }
}

pub(crate) async fn dispatch_key_combo(keys: Vec<String>) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        tokio::task::spawn_blocking(move || native::native_key_combo(&keys))
            .await
            .map_err(|e| format!("Windows key_combo task failed: {e}"))?
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = keys;
        Err("Windows key_combo unavailable on non-Windows target".into())
    }
}

pub(crate) async fn dispatch_release_all_modifiers() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        tokio::task::spawn_blocking(native::native_release_all_modifiers)
            .await
            .map_err(|e| format!("Windows release_all_modifiers task failed: {e}"))?
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(())
    }
}

pub(crate) async fn dispatch_clipboard_read() -> Result<ClipboardSnapshot, String> {
    #[cfg(target_os = "windows")]
    {
        tokio::task::spawn_blocking(hooks_native::native_clipboard_read)
            .await
            .map_err(|e| format!("Windows clipboard read task failed: {e}"))?
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err("Windows clipboard unavailable on non-Windows target".into())
    }
}

pub(crate) async fn dispatch_clipboard_write(
    text: String,
    marker: Option<String>,
) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        tokio::task::spawn_blocking(move || {
            hooks_native::native_clipboard_write(&text, marker.as_deref())
        })
        .await
        .map_err(|e| format!("Windows clipboard write task failed: {e}"))?
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (text, marker);
        Err("Windows clipboard unavailable on non-Windows target".into())
    }
}

pub(crate) async fn dispatch_clipboard_clear() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        tokio::task::spawn_blocking(hooks_native::native_clipboard_clear)
            .await
            .map_err(|e| format!("Windows clipboard clear task failed: {e}"))?
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err("Windows clipboard unavailable on non-Windows target".into())
    }
}

pub(crate) async fn dispatch_open_permission_settings(permission: &str) -> Result<bool, String> {
    let uri = resolve_windows_settings_uri(permission)?;
    #[cfg(target_os = "windows")]
    {
        tokio::task::spawn_blocking(move || native::native_open_settings_uri(uri))
            .await
            .map_err(|e| format!("Windows settings launcher task failed: {e}"))?
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = uri;
        Ok(false)
    }
}
