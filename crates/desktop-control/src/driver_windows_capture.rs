//! Windows display/window discovery (`EnumDisplayMonitors`, `GetDpiForMonitor`,
//! `DWMWA_EXTENDED_FRAME_BOUNDS`), verified `WDA_EXCLUDEFROMCAPTURE` capture
//! exclusion policy (auto-hide fallback on virtual adapters), WGC/GDI selection,
//! and async capture dispatch.

use agistack_desktop_surface_protocol::CaptureExclusionMode;

use crate::driver::{ControlBounds, DisplayInfo, ForegroundWindowIdentity, WindowInfo};
use crate::hud_exclusion::HudExclusionRegistry;

#[path = "driver_windows_capture_codec.rs"]
mod codec;
#[cfg(target_os = "windows")]
#[path = "driver_windows_enum_native.rs"]
pub(crate) mod enum_native;
#[cfg(target_os = "windows")]
#[path = "driver_windows_capture_native.rs"]
mod native;
#[cfg(target_os = "windows")]
#[path = "driver_windows_wgc_com.rs"]
pub(crate) mod wgc_com;
#[cfg(target_os = "windows")]
#[path = "driver_windows_wgc_native.rs"]
pub(crate) mod wgc_native;

pub use codec::encode_rgba_captured_frame;
pub(crate) use codec::{
    dispatch_capture_frame, dispatch_foreground_identity, dispatch_list_displays,
    dispatch_list_windows,
};
#[cfg(target_os = "windows")]
pub(crate) use enum_native::{
    native_foreground_identity, native_list_displays, native_list_windows,
};
#[cfg(target_os = "windows")]
pub(crate) use native::{native_capture_frame, probe_capture_ready};

/// `DISPLAY_DEVICE_MIRRORING_DRIVER` bit from Win32 `DISPLAY_DEVICEW::StateFlags`.
pub const DISPLAY_DEVICE_MIRRORING_FLAG: u32 = 0x0000_0008;
/// `DISPLAY_DEVICE_REMOTE` bit from Win32 `DISPLAY_DEVICEW::StateFlags`.
pub const DISPLAY_DEVICE_REMOTE_FLAG: u32 = 0x0400_0000;

/// Selected Windows frame capture backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsCaptureBackend {
    /// Windows Graphics Capture (D3D11/WinRT) on hardware-backed single displays.
    Wgc,
    /// GDI `BitBlt` fallback for windows, multi-display, virtual adapters, or pre-WGC systems.
    Gdi,
}

/// HUD exclusion action required prior to reading desktop pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsHudCaptureAction {
    /// Zero companion HUD windows are registered.
    NoHudWindows,
    /// All HUD windows verified `WDA_EXCLUDEFROMCAPTURE` on a non-virtual adapter.
    NativeExcluded,
    /// Temporarily hide HUD windows + `DwmFlush()` around capture and restore in Drop.
    HideFallback,
}

/// Combined Windows capture backend and HUD exclusion decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowsCapturePlan {
    pub backend: WindowsCaptureBackend,
    pub hud_action: WindowsHudCaptureAction,
}

/// Returns `true` when the Win32 display adapter is a virtual, software,
/// mirroring, or remote adapter where `WDA_EXCLUDEFROMCAPTURE` or WGC cannot be
/// relied upon without HideFallback + GDI.
pub fn is_virtual_display_adapter(device_string: &str, device_id: &str, state_flags: u32) -> bool {
    if state_flags & (DISPLAY_DEVICE_MIRRORING_FLAG | DISPLAY_DEVICE_REMOTE_FLAG) != 0 {
        return true;
    }
    let name = device_string.to_ascii_lowercase();
    let id = device_id.to_ascii_lowercase();
    const VIRTUAL_NAMES: &[&str] = &[
        "basic display",
        "basic render",
        "basicdisplay",
        "kvm",
        "remote display",
        "virtual display",
        "virtio",
        "qemu",
        "qxl",
        "vmware",
        "virtualbox",
        "hyper-v",
        "parallels",
    ];
    const VIRTUAL_IDS: &[&str] = &[
        "ven_1af4",
        "ven_1b36",
        "ven_1234&dev_1111",
        "ven_15ad",
        "ven_80ee",
    ];
    VIRTUAL_NAMES.iter().any(|part| name.contains(part))
        || VIRTUAL_IDS.iter().any(|part| id.contains(part))
}

/// Chooses WGC vs GDI and `WDA_EXCLUDEFROMCAPTURE` vs `HideFallback`.
pub fn select_windows_capture_plan(
    target_is_single_display: bool,
    virtual_adapter: bool,
    wgc_supported: bool,
    hud_window_count: usize,
    all_hud_wda_verified: bool,
    registry_mode: CaptureExclusionMode,
) -> WindowsCapturePlan {
    let backend = if target_is_single_display && !virtual_adapter && wgc_supported {
        WindowsCaptureBackend::Wgc
    } else {
        WindowsCaptureBackend::Gdi
    };
    let hud_action = if hud_window_count == 0 {
        WindowsHudCaptureAction::NoHudWindows
    } else if !virtual_adapter
        && all_hud_wda_verified
        && registry_mode == CaptureExclusionMode::NativeVerified
    {
        WindowsHudCaptureAction::NativeExcluded
    } else {
        WindowsHudCaptureAction::HideFallback
    };
    WindowsCapturePlan {
        backend,
        hud_action,
    }
}

/// Returns `true` when an HRESULT represents a missing/unsupported WGC feature
/// that safely falls back to GDI (rather than access denied or protected content).
pub fn is_wgc_unsupported_hresult(hr: i32) -> bool {
    matches!(
        hr as u32,
        0x8000_4001 | 0x8000_4002 | 0x8004_0154 | 0x8007_0032 | 0x887a_0004
    )
}

/// Extracts deduplicated, sorted non-zero Win32 `HWND` numeric IDs from
/// [`HudExclusionRegistry`].
pub fn build_hud_exclusion_hwnds(hud: &HudExclusionRegistry) -> Vec<u64> {
    let mut ids: Vec<u64> = hud
        .window_ids()
        .into_iter()
        .filter(|&hwnd| hwnd != 0)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Parses a non-zero Win32 `HWND` encoded as hex (`0x...`) or unsigned decimal.
pub fn parse_windows_hwnd(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        u64::from_str_radix(hex, 16).ok()?
    } else if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        trimmed.parse::<u64>().ok()?
    } else {
        return None;
    };
    (parsed != 0).then_some(parsed)
}

/// Canonical hex formatting for Win32 `HWND` identifiers (`0x...`).
pub fn format_windows_hwnd(hwnd: u64) -> String {
    format!("0x{hwnd:x}")
}

/// Resolves the effective capture window against any active `WindowLockState`.
pub fn resolve_windows_capture_window(
    locked_window_id: Option<&str>,
    requested_window_id: Option<&str>,
) -> Result<Option<String>, String> {
    let locked = locked_window_id.map(str::trim).filter(|s| !s.is_empty());
    let requested = match requested_window_id {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("invalid empty Windows window_id".into());
            }
            Some(trimmed)
        }
        None => None,
    };
    match (locked, requested) {
        (Some(lock_id), Some(req_id)) => {
            let same = match (parse_windows_hwnd(lock_id), parse_windows_hwnd(req_id)) {
                (Some(a), Some(b)) => a == b,
                _ => lock_id.eq_ignore_ascii_case(req_id),
            };
            if !same {
                return Err(format!(
                    "window_lock_violation: requested Windows capture window '{req_id}' does not match locked window '{lock_id}'"
                ));
            }
            Ok(Some(lock_id.to_owned()))
        }
        (Some(lock_id), None) => Ok(Some(lock_id.to_owned())),
        (None, Some(req_id)) => Ok(Some(req_id.to_owned())),
        (None, None) => Ok(None),
    }
}

/// Raw Win32 monitor geometry before [`DisplayInfo`] normalization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawWindowsDisplay {
    pub device_name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
    pub primary: bool,
}

/// Normalizes Win32 monitor records into sorted [`DisplayInfo`] entries
/// (primary display first, then lexicographical device name).
pub fn map_raw_displays(raw: &[RawWindowsDisplay]) -> Vec<DisplayInfo> {
    let mut displays: Vec<DisplayInfo> = raw
        .iter()
        .filter(|d| d.width > 0 && d.height > 0)
        .enumerate()
        .map(|(idx, d)| {
            let clean_id = d
                .device_name
                .trim()
                .trim_start_matches(r"\\.\")
                .trim()
                .to_string();
            let id = if clean_id.is_empty() {
                format!("DISPLAY{}", idx + 1)
            } else {
                clean_id
            };
            let scale_factor = if d.dpi > 0 {
                (f64::from(d.dpi) / 96.0).max(1.0)
            } else {
                1.0
            };
            let name = if d.primary {
                format!("{id} (Primary)")
            } else {
                id.clone()
            };
            DisplayInfo {
                id,
                name,
                x: d.x,
                y: d.y,
                width: d.width,
                height: d.height,
                scale_factor,
                primary: d.primary,
            }
        })
        .collect();
    displays.sort_by(|a, b| {
        (!a.primary)
            .cmp(&(!b.primary))
            .then_with(|| a.id.cmp(&b.id))
    });
    displays
}

/// Raw Win32 top-level window entry prior to cloaked/HUD filtering and mapping.
#[derive(Debug, Clone, PartialEq)]
pub struct RawWindowsWindow {
    pub hwnd: u64,
    pub pid: u32,
    pub title: String,
    pub app_id: String,
    pub outer_bounds: ControlBounds,
    /// Drop-shadow-free bounds from `DwmGetWindowAttribute(DWMWA_EXTENDED_FRAME_BOUNDS)`.
    pub extended_frame_bounds: Option<ControlBounds>,
    pub minimized: bool,
    pub cloaked: bool,
}

fn find_display_for_bounds(bounds: &ControlBounds, displays: &[DisplayInfo]) -> Option<String> {
    let cx = bounds.x + bounds.width * 0.5;
    let cy = bounds.y + bounds.height * 0.5;
    displays
        .iter()
        .find(|d| {
            let x0 = f64::from(d.x);
            let y0 = f64::from(d.y);
            cx >= x0 && cx < x0 + f64::from(d.width) && cy >= y0 && cy < y0 + f64::from(d.height)
        })
        .or_else(|| displays.iter().find(|d| d.primary))
        .or_else(|| displays.first())
        .map(|d| d.id.clone())
}

/// Filters cloaked, minimized (when excluded), zero-area, and companion HUD HWNDs,
/// preferring `DWMWA_EXTENDED_FRAME_BOUNDS` over outer `GetWindowRect`.
pub fn filter_and_map_windows(
    raw: Vec<RawWindowsWindow>,
    excluded_hud_hwnds: &[u64],
    include_minimized: bool,
    displays: &[DisplayInfo],
) -> Vec<WindowInfo> {
    let mut out = Vec::new();
    for w in raw {
        if w.hwnd == 0
            || w.pid == 0
            || w.cloaked
            || (!include_minimized && w.minimized)
            || excluded_hud_hwnds.contains(&w.hwnd)
        {
            continue;
        }
        let bounds = w
            .extended_frame_bounds
            .filter(|b| b.width > 0.0 && b.height > 0.0)
            .unwrap_or(w.outer_bounds);
        if !w.minimized && (bounds.width <= 0.0 || bounds.height <= 0.0) {
            continue;
        }
        let display_id = find_display_for_bounds(&bounds, displays);
        out.push(WindowInfo {
            id: format_windows_hwnd(w.hwnd),
            title: w.title,
            app_id: if w.app_id.trim().is_empty() {
                "unknown.exe".into()
            } else {
                w.app_id
            },
            pid: w.pid,
            bounds,
            minimized: w.minimized,
            display_id,
        });
    }
    out
}

/// Selects the active non-HUD [`ForegroundWindowIdentity`] from the enumerated
/// window list, preferring `foreground_hwnd` if present.
pub fn select_foreground_identity(
    foreground_hwnd: Option<u64>,
    filtered_windows: &[WindowInfo],
) -> Result<ForegroundWindowIdentity, String> {
    if let Some(fg_hwnd) = foreground_hwnd.filter(|&h| h != 0) {
        let fg_id = format_windows_hwnd(fg_hwnd);
        if let Some(win) = filtered_windows.iter().find(|w| w.id == fg_id) {
            return Ok(ForegroundWindowIdentity::new(
                win.id.clone(),
                win.app_id.clone(),
                win.title.clone(),
                win.pid,
            ));
        }
    }
    let fallback = filtered_windows
        .iter()
        .find(|w| !w.minimized)
        .ok_or_else(|| "no visible non-HUD foreground window found on Windows".to_string())?;
    Ok(ForegroundWindowIdentity::new(
        fallback.id.clone(),
        fallback.app_id.clone(),
        fallback.title.clone(),
        fallback.pid,
    ))
}
