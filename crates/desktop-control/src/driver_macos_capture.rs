//! macOS display/window discovery (`CGGetActiveDisplayList`,
//! `CGWindowListCopyWindowInfo`, `NSWorkspace` frontmost app), weak-linked
//! `ScreenCaptureKit` (`SCContentFilter` excluding [`HudExclusionRegistry`]
//! `CGWindowID`s), and Quartz `CGWindowListCreateImage` / `screencapture` fallback.

use crate::driver::{
    CapturedFrame, ControlBounds, DisplayInfo, ForegroundWindowIdentity, WindowInfo,
};
use crate::hud_exclusion::HudExclusionRegistry;

pub(crate) const SCREENCAPTURE_BIN: &str = "/usr/sbin/screencapture";

#[path = "driver_macos_capture_codec.rs"]
mod codec;
#[cfg(target_os = "macos")]
#[path = "driver_macos_capture_native.rs"]
mod native;

pub use codec::encode_rgba_captured_frame;
use codec::{capture_via_screencapture_cli, is_jpeg_format};

#[cfg(target_os = "macos")]
use native::native_foreground_identity;
#[cfg(target_os = "macos")]
pub(crate) use native::{
    native_capture_frame, native_list_displays, native_list_windows, screen_capture_kit_available,
};

/// Converts live companion HUD handles from [`HudExclusionRegistry`] into a
/// deduplicated, sorted list of valid non-zero macOS `CGWindowID` (`u32`) values
/// for `SCContentFilter` / Quartz window-list exclusion.
pub fn build_sc_exclusion_window_ids(hud: &HudExclusionRegistry) -> Vec<u32> {
    let mut ids: Vec<u32> = hud
        .window_ids()
        .into_iter()
        .filter_map(|raw| u32::try_from(raw).ok())
        .filter(|&wid| wid > 0)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Parses a positive ASCII decimal macOS `CGWindowID` (`> 0`).
pub fn parse_macos_cg_window_id(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    (!trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()))
        .then(|| trimmed.parse::<u32>().ok())
        .flatten()
        .filter(|&id| id > 0)
}

/// Parses a positive ASCII decimal macOS `CGDirectDisplayID` (`> 0`).
pub fn parse_macos_display_id(raw: &str) -> Option<u32> {
    parse_macos_cg_window_id(raw)
}

/// Resolves the effective capture window against any active window lock on macOS.
pub fn resolve_macos_capture_window(
    locked_window_id: Option<&str>,
    requested_window_id: Option<&str>,
) -> Result<Option<String>, String> {
    let locked = locked_window_id.map(str::trim).filter(|s| !s.is_empty());
    let requested = match requested_window_id {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("invalid empty macOS window_id".into());
            }
            Some(trimmed)
        }
        None => None,
    };
    match (locked, requested) {
        (Some(lock_id), Some(req_id)) if req_id != lock_id => Err(format!(
            "window_lock_violation: requested macOS capture window '{req_id}' does not match locked window '{lock_id}'"
        )),
        (Some(lock_id), _) => Ok(Some(lock_id.to_owned())),
        (None, Some(req_id)) => Ok(Some(req_id.to_owned())),
        (None, None) => Ok(None),
    }
}

/// Builds strict `/usr/sbin/screencapture` arguments honoring requested window
/// and display restrictions (fail-closed on non-numeric window IDs or opaque display IDs).
pub fn build_screencapture_args(
    display_id: Option<&str>,
    effective_window_id: Option<&str>,
    format: Option<&str>,
    output_path: &str,
) -> Result<Vec<String>, String> {
    let ext = if is_jpeg_format(format) { "jpg" } else { "png" };
    if let Some(raw_wid) = effective_window_id {
        let Some(wid) = parse_macos_cg_window_id(raw_wid) else {
            return Err(
                "macOS native screencapture requires numeric CGWindowID; delegate to scoped bridge"
                    .into(),
            );
        };
        let wid_s = wid.to_string();
        return Ok(["-x", "-o", "-l", &wid_s, "-t", ext, output_path]
            .into_iter()
            .map(str::to_owned)
            .collect());
    }
    if let Some(raw_did) = display_id {
        if raw_did.trim().is_empty() {
            return Err("invalid empty macOS display_id".into());
        }
        return Err(
            "macOS native screencapture cannot resolve opaque display_id; delegate to scoped bridge"
                .into(),
        );
    }
    Ok(["-x", "-t", ext, output_path]
        .into_iter()
        .map(str::to_owned)
        .collect())
}

/// Raw macOS CoreGraphics display geometry prior to [`DisplayInfo`] normalization.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RawMacDisplay {
    pub id: u32,
    pub x: f64,
    pub y: f64,
    pub width_pt: f64,
    pub height_pt: f64,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub primary: bool,
}

/// Normalizes CoreGraphics display records into sorted [`DisplayInfo`] entries
/// (primary display first, then ascending `CGDirectDisplayID`).
pub fn map_raw_displays(raw: &[RawMacDisplay]) -> Vec<DisplayInfo> {
    let mut displays: Vec<DisplayInfo> = raw
        .iter()
        .filter(|d| d.id > 0 && d.width_pt > 0.0 && d.height_pt > 0.0)
        .map(|d| {
            let scale_factor = if d.pixel_width > 0 && d.width_pt > 0.0 {
                (f64::from(d.pixel_width) / d.width_pt).max(1.0)
            } else {
                1.0
            };
            DisplayInfo {
                id: d.id.to_string(),
                name: if d.primary {
                    format!("Display {} (Primary)", d.id)
                } else {
                    format!("Display {}", d.id)
                },
                x: d.x.round() as i32,
                y: d.y.round() as i32,
                width: d.width_pt.round().max(1.0) as u32,
                height: d.height_pt.round().max(1.0) as u32,
                scale_factor,
                primary: d.primary,
            }
        })
        .collect();
    displays.sort_by_key(|d| (!d.primary, d.id.parse::<u32>().unwrap_or(u32::MAX)));
    displays
}

/// Raw macOS `CGWindowListCopyWindowInfo` record before HUD exclusion and mapping.
#[derive(Debug, Clone, PartialEq)]
pub struct RawMacWindow {
    pub window_id: u32,
    pub pid: u32,
    pub layer: i32,
    pub alpha: f64,
    pub on_screen: bool,
    pub owner_name: String,
    pub bundle_id: Option<String>,
    pub title: String,
    pub bounds: ControlBounds,
}

/// Filters out excluded companion HUD `CGWindowID`s, non-normal layers, invisible
/// surfaces, and system backdrop windows, mapping survivors into [`WindowInfo`].
pub fn filter_and_map_windows(
    raw: Vec<RawMacWindow>,
    excluded_hud_ids: &[u32],
    include_minimized: bool,
    displays: &[DisplayInfo],
) -> Vec<WindowInfo> {
    let mut out = Vec::new();
    for w in raw {
        if w.window_id == 0
            || w.pid == 0
            || w.layer != 0
            || !w.alpha.is_finite()
            || w.alpha <= 0.0
            || w.bounds.width <= 0.0
            || w.bounds.height <= 0.0
            || excluded_hud_ids.contains(&w.window_id)
            || matches!(
                w.bundle_id.as_deref(),
                Some("com.apple.dock" | "com.apple.wallpaper.agent")
            )
            || w.owner_name == "Window Server"
            || (!w.on_screen && !include_minimized)
        {
            continue;
        }
        let app_id = w
            .bundle_id
            .filter(|b| !b.trim().is_empty())
            .unwrap_or(w.owner_name);
        let (cx, cy) = (
            w.bounds.x + w.bounds.width * 0.5,
            w.bounds.y + w.bounds.height * 0.5,
        );
        let display_id = displays
            .iter()
            .find(|d| {
                let (dx, dy) = (f64::from(d.x), f64::from(d.y));
                cx >= dx
                    && cx < dx + f64::from(d.width)
                    && cy >= dy
                    && cy < dy + f64::from(d.height)
            })
            .or_else(|| displays.first())
            .map(|d| d.id.clone());
        out.push(WindowInfo {
            id: w.window_id.to_string(),
            title: w.title,
            app_id,
            pid: w.pid,
            bounds: w.bounds,
            minimized: !w.on_screen,
            display_id,
        });
    }
    out
}

/// Resolves the frontmost [`ForegroundWindowIdentity`] from `NSWorkspace`
/// frontmost application metadata and filtered visible [`WindowInfo`] entries.
pub fn select_foreground_identity(
    frontmost_pid: Option<u32>,
    frontmost_bundle: Option<&str>,
    frontmost_name: Option<&str>,
    windows: &[WindowInfo],
) -> Option<ForegroundWindowIdentity> {
    let fallback_app = frontmost_bundle
        .filter(|s| !s.trim().is_empty())
        .or(frontmost_name.filter(|s| !s.trim().is_empty()))
        .unwrap_or("unknown");
    let win = frontmost_pid
        .and_then(|pid| {
            windows
                .iter()
                .find(|w| !w.minimized && w.pid == pid && !w.title.trim().is_empty())
                .or_else(|| windows.iter().find(|w| !w.minimized && w.pid == pid))
        })
        .or_else(|| windows.iter().find(|w| !w.minimized));
    if let Some(w) = win {
        let app_id = if w.app_id.trim().is_empty() {
            fallback_app.to_string()
        } else {
            w.app_id.clone()
        };
        return Some(ForegroundWindowIdentity::new(
            w.id.clone(),
            app_id,
            w.title.clone(),
            w.pid,
        ));
    }
    let pid = frontmost_pid.filter(|&p| p > 0)?;
    Some(ForegroundWindowIdentity::new(
        format!("pid:{pid}"),
        fallback_app,
        frontmost_name.unwrap_or(fallback_app),
        pid,
    ))
}

/// Resolved macOS native capture target. Window capture takes precedence over
/// display selection so pairing a valid `CGWindowID` with an opaque `display_id`
/// never rejects the capture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MacOsCaptureTarget {
    Window(u32),
    Display(RawMacDisplay),
}

/// Resolves the macOS native capture target from optional `display_id` and
/// `effective_window_id`. Only parses or validates `display_id` when
/// `effective_window_id` is `None`.
pub fn resolve_macos_capture_target(
    display_id: Option<&str>,
    effective_window_id: Option<&str>,
    displays: &[RawMacDisplay],
) -> Result<MacOsCaptureTarget, String> {
    if let Some(raw_wid) = effective_window_id {
        let wid = parse_macos_cg_window_id(raw_wid).ok_or_else(|| {
            "macOS native capture requires numeric CGWindowID; delegate to scoped bridge"
                .to_string()
        })?;
        return Ok(MacOsCaptureTarget::Window(wid));
    }
    let display = match display_id {
        Some(raw) => {
            let did = parse_macos_display_id(raw).ok_or_else(|| {
                "macOS native capture cannot resolve opaque display_id; delegate to scoped bridge"
                    .to_string()
            })?;
            displays
                .iter()
                .copied()
                .find(|d| d.id == did)
                .ok_or_else(|| format!("macOS display '{did}' not found among active displays"))?
        }
        None => displays
            .iter()
            .copied()
            .find(|d| d.primary)
            .or_else(|| displays.first().copied())
            .ok_or_else(|| "no active macOS display".to_string())?,
    };
    Ok(MacOsCaptureTarget::Display(display))
}

pub(crate) async fn dispatch_list_displays() -> Result<Vec<DisplayInfo>, String> {
    #[cfg(target_os = "macos")]
    {
        tokio::task::spawn_blocking(native_list_displays)
            .await
            .map_err(|e| format!("macOS list_displays task failed: {e}"))?
    }
    #[cfg(not(target_os = "macos"))]
    Ok(Vec::new())
}

pub(crate) async fn dispatch_list_windows(
    excluded: Vec<u32>,
    include_minimized: bool,
) -> Result<Vec<WindowInfo>, String> {
    #[cfg(target_os = "macos")]
    {
        tokio::task::spawn_blocking(move || native_list_windows(&excluded, include_minimized))
            .await
            .map_err(|e| format!("macOS list_windows task failed: {e}"))?
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (excluded, include_minimized);
        Ok(Vec::new())
    }
}

pub(crate) async fn dispatch_foreground_identity(
    excluded: Vec<u32>,
) -> Result<ForegroundWindowIdentity, String> {
    #[cfg(target_os = "macos")]
    {
        tokio::task::spawn_blocking(move || native_foreground_identity(&excluded))
            .await
            .map_err(|e| format!("macOS foreground_identity task failed: {e}"))?
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = excluded;
        Err("macOS foreground identity unavailable on non-macOS host".into())
    }
}

pub(crate) async fn dispatch_capture_frame(
    display_id: Option<&str>,
    effective_window_id: Option<String>,
    max_width: Option<u32>,
    format: Option<&str>,
    excluded: Vec<u32>,
) -> Result<CapturedFrame, String> {
    #[cfg(target_os = "macos")]
    {
        let (did, wid, fmt, excl) = (
            display_id.map(str::to_owned),
            effective_window_id.clone(),
            format.map(str::to_owned),
            excluded.clone(),
        );
        let res = tokio::task::spawn_blocking(move || {
            native_capture_frame(
                did.as_deref(),
                wid.as_deref(),
                max_width,
                fmt.as_deref(),
                &excl,
            )
        })
        .await
        .map_err(|e| format!("macOS native capture task failed: {e}"))?;
        if res.is_ok()
            || res.as_ref().is_err_and(|err| {
                err.contains("delegate to scoped bridge")
                    || err.contains("Screen Recording permission")
                    || (!excluded.is_empty() && effective_window_id.is_none())
            })
        {
            return res;
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (max_width, excluded);
    capture_via_screencapture_cli(display_id, effective_window_id, format).await
}
