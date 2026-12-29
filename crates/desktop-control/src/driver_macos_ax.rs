//! macOS Accessibility (`AXUIElement`) bounded tree walker, `IsSecureEventInputEnabled`
//! protected-entry classifier, password-control stripping, `AXPress` direct invocation,
//! and optional `Vision` (`VNRecognizeTextRequest`) OCR fallback for unlabeled surfaces.

use serde::Deserialize;

use crate::driver::{
    filter_password_controls, ControlBounds, DesktopControlNode, DisplayInfo, WindowInfo,
};
use crate::driver_macos::capture::parse_macos_cg_window_id;
use crate::protected_entry::ProtectedEntryState;

#[cfg(target_os = "macos")]
#[path = "driver_macos_ax_native.rs"]
mod native;

#[cfg(target_os = "macos")]
use native::{
    native_ax_perform_action, native_protected_entry_state, native_vision_ocr, native_walk_ax_tree,
};

/// Returns `true` when a macOS AX role or subrole represents a password or
/// secure-entry control (`AXSecureTextField` and equivalents).
pub fn is_macos_secure_role(role: Option<&str>, subrole: Option<&str>) -> bool {
    let matches_secure = |raw: &str| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "axsecuretextfield"
                | "securetextfield"
                | "secure_text_field"
                | "password"
                | "passwordtext"
                | "password_text"
                | "passwordbox"
        )
    };
    role.is_some_and(matches_secure) || subrole.is_some_and(matches_secure)
}

/// Classifies macOS protected-entry state from Carbon `IsSecureEventInputEnabled()`,
/// focused AX role/subrole, and Accessibility trust.
///
/// Fails closed to [`ProtectedEntryState::Protected`] whenever Secure Input is
/// active (even without AX trust) or the focused element is `AXSecureTextField`.
pub fn classify_macos_protected_entry(
    secure_input_enabled: bool,
    focused_role: Option<&str>,
    focused_subrole: Option<&str>,
    ax_trusted: bool,
) -> ProtectedEntryState {
    if secure_input_enabled || is_macos_secure_role(focused_role, focused_subrole) {
        return ProtectedEntryState::Protected;
    }
    if !ax_trusted {
        return ProtectedEntryState::Unavailable;
    }
    if focused_role.is_some_and(|r| !r.trim().is_empty()) {
        ProtectedEntryState::Clear
    } else {
        ProtectedEntryState::UnknownFocus
    }
}

/// Applies [`filter_password_controls`] and strips any residual macOS secure text
/// field nodes so password values and controls never escape to callers.
pub fn sanitize_macos_ax_nodes(nodes: Vec<DesktopControlNode>) -> Vec<DesktopControlNode> {
    filter_password_controls(nodes)
        .into_iter()
        .filter(|node| !is_macos_secure_role(Some(&node.role), None))
        .collect()
}

/// Resolved target for macOS AX inspection and Vision OCR coordinate projection.
#[derive(Debug, Clone, PartialEq)]
pub struct MacOsAxTarget {
    /// Specific owner PID to inspect (`None` means frontmost application).
    pub pid: Option<i32>,
    /// Logical desktop bounds (`x, y, width, height` in points) matching the
    /// captured window or primary display for Vision OCR projection.
    pub ocr_bounds: Option<ControlBounds>,
}

/// Resolves an optional requested `window_id` against HUD-filtered macOS
/// windows and active displays.
///
/// Fails closed whenever an explicit `window_id` is empty, missing, or
/// excluded (for example a companion HUD window), never silently falling back
/// to inspecting the frontmost application.
pub fn resolve_macos_ax_target(
    requested_window_id: Option<&str>,
    filtered_windows: &[WindowInfo],
    displays: &[DisplayInfo],
) -> Result<MacOsAxTarget, String> {
    if let Some(raw_wid) = requested_window_id {
        let trimmed = raw_wid.trim();
        if trimmed.is_empty() {
            return Err("invalid empty macOS window_id".into());
        }
        let canonical = parse_macos_cg_window_id(trimmed).map(|id| id.to_string());
        let matched = filtered_windows
            .iter()
            .find(|w| w.id == trimmed || canonical.as_deref() == Some(w.id.as_str()))
            .ok_or_else(|| {
                format!("macOS target window '{trimmed}' not found or excluded from inspection")
            })?;
        let pid = i32::try_from(matched.pid)
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| format!("macOS target window '{trimmed}' has invalid pid"))?;
        let ocr_bounds = (matched.bounds.x.is_finite()
            && matched.bounds.y.is_finite()
            && matched.bounds.width.is_finite()
            && matched.bounds.height.is_finite()
            && matched.bounds.width > 0.0
            && matched.bounds.height > 0.0)
            .then(|| matched.bounds.clone());
        return Ok(MacOsAxTarget {
            pid: Some(pid),
            ocr_bounds,
        });
    }

    let primary_bounds = displays
        .iter()
        .find(|d| d.primary)
        .or_else(|| displays.first())
        .filter(|d| d.width > 0 && d.height > 0)
        .map(|d| ControlBounds {
            x: f64::from(d.x),
            y: f64::from(d.y),
            width: f64::from(d.width),
            height: f64::from(d.height),
        });
    Ok(MacOsAxTarget {
        pid: None,
        ocr_bounds: primary_bounds,
    })
}

/// Recognized OCR text line projected into top-left desktop coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct MacOsOcrLine {
    pub text: String,
    pub bounds: ControlBounds,
}

#[derive(Debug, Deserialize)]
struct VisionOcrPayload {
    width: f64,
    height: f64,
    rows: Vec<VisionOcrRow>,
}

#[derive(Debug, Deserialize)]
struct VisionOcrRow {
    text: String,
    bounds: [f64; 4],
}

fn project_vision_ocr_payload(
    payload: VisionOcrPayload,
    bounds: ControlBounds,
) -> Result<Vec<MacOsOcrLine>, String> {
    if !payload.width.is_finite()
        || !payload.height.is_finite()
        || payload.width <= 0.0
        || payload.height <= 0.0
        || !bounds.x.is_finite()
        || !bounds.y.is_finite()
        || !bounds.width.is_finite()
        || !bounds.height.is_finite()
        || bounds.width <= 0.0
        || bounds.height <= 0.0
    {
        return Err("Vision OCR payload or target bounds contain invalid dimensions".into());
    }

    const EDGE_TOL: f64 = 1e-6;
    let mut lines = Vec::with_capacity(payload.rows.len());
    for row in payload.rows {
        let trimmed = row.text.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
            continue;
        }
        let [nx, ny, nw, nh] = row.bounds;
        if !nx.is_finite() || !ny.is_finite() || !nw.is_finite() || !nh.is_finite() {
            continue;
        }
        let right = nx + nw;
        let top = ny + nh;
        if nx < -EDGE_TOL
            || ny < -EDGE_TOL
            || right > 1.0 + EDGE_TOL
            || top > 1.0 + EDGE_TOL
            || nw <= 0.0
            || nh <= 0.0
        {
            continue;
        }
        let clamped_x = nx.clamp(0.0, 1.0);
        let clamped_top = top.clamp(0.0, 1.0);
        let clamped_w = (right.clamp(0.0, 1.0) - clamped_x).max(0.0);
        let clamped_h = (clamped_top - ny.clamp(0.0, 1.0)).max(0.0);
        if clamped_w <= 0.0 || clamped_h <= 0.0 {
            continue;
        }
        lines.push(MacOsOcrLine {
            text: trimmed.to_string(),
            bounds: ControlBounds {
                x: bounds.x + clamped_x * bounds.width,
                y: bounds.y + (1.0 - clamped_top) * bounds.height,
                width: clamped_w * bounds.width,
                height: clamped_h * bounds.height,
            },
        });
    }
    Ok(lines)
}

/// Parses JSON emitted by `agistack_macos_vision_ocr` and projects Vision's
/// bottom-left normalized `[x, y, w, h]` bounding boxes into logical top-left
/// desktop coordinates defined by `target_bounds` (cancelling Retina scale and
/// `max_width` downscaling). Falls back to the payload frame size at `(0, 0)`
/// when `target_bounds` is `None`.
pub fn parse_vision_ocr_json_into_bounds(
    json_bytes: &[u8],
    target_bounds: Option<ControlBounds>,
) -> Result<Vec<MacOsOcrLine>, String> {
    let payload: VisionOcrPayload = serde_json::from_slice(json_bytes)
        .map_err(|e| format!("invalid Vision OCR JSON payload: {e}"))?;
    let bounds = target_bounds.unwrap_or(ControlBounds {
        x: 0.0,
        y: 0.0,
        width: payload.width,
        height: payload.height,
    });
    project_vision_ocr_payload(payload, bounds)
}

/// Parses JSON emitted by `agistack_macos_vision_ocr` and projects Vision's
/// bottom-left normalized `[x, y, w, h]` bounding boxes into top-left desktop
/// coordinates using the payload dimensions offset by `(origin_x, origin_y)`.
pub fn parse_vision_ocr_json(
    json_bytes: &[u8],
    origin_x: f64,
    origin_y: f64,
) -> Result<Vec<MacOsOcrLine>, String> {
    let payload: VisionOcrPayload = serde_json::from_slice(json_bytes)
        .map_err(|e| format!("invalid Vision OCR JSON payload: {e}"))?;
    let bounds = ControlBounds {
        x: origin_x,
        y: origin_y,
        width: payload.width,
        height: payload.height,
    };
    project_vision_ocr_payload(payload, bounds)
}

/// Converts recognized [`MacOsOcrLine`] entries into read-only [`DesktopControlNode`]s.
pub fn ocr_lines_to_control_nodes(lines: Vec<MacOsOcrLine>) -> Vec<DesktopControlNode> {
    lines
        .into_iter()
        .enumerate()
        .map(|(idx, line)| DesktopControlNode {
            id: format!("ocr:{idx}"),
            role: "ocr_text".into(),
            name: line.text,
            value: None,
            bounds: line.bounds,
            enabled: true,
            focused: false,
            is_password: false,
            actions: Vec::new(),
        })
        .collect()
}

/// Parses a deterministic macOS AX control path ID (`ax:<pid>:<idx0>.<idx1>...`).
pub fn parse_macos_ax_control_id(control_id: &str) -> Result<(i32, Vec<usize>), String> {
    let rest = control_id
        .strip_prefix("ax:")
        .ok_or_else(|| format!("unsupported macOS AX control_id '{control_id}'"))?;
    let (pid_str, path_str) = rest
        .split_once(':')
        .ok_or_else(|| format!("malformed macOS AX control_id '{control_id}'"))?;
    let pid = pid_str
        .parse::<i32>()
        .ok()
        .filter(|&p| p > 0)
        .ok_or_else(|| format!("invalid pid in macOS AX control_id '{control_id}'"))?;
    if path_str.is_empty() {
        return Ok((pid, Vec::new()));
    }
    let mut path = Vec::new();
    for seg in path_str.split('.') {
        let idx = seg
            .parse::<usize>()
            .map_err(|_| format!("invalid child index '{seg}' in control_id '{control_id}'"))?;
        path.push(idx);
    }
    if path.len() > 16 {
        return Err("macOS AX control path exceeds maximum depth".into());
    }
    Ok((pid, path))
}

pub(crate) async fn dispatch_protected_entry_state() -> ProtectedEntryState {
    #[cfg(target_os = "macos")]
    {
        tokio::task::spawn_blocking(native_protected_entry_state)
            .await
            .unwrap_or(ProtectedEntryState::Unavailable)
    }
    #[cfg(not(target_os = "macos"))]
    {
        ProtectedEntryState::Unavailable
    }
}

pub(crate) async fn dispatch_direct_invoke(
    control_id: &str,
    action: &str,
    value: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let _ = parse_macos_ax_control_id(control_id)?;
    #[cfg(target_os = "macos")]
    {
        let cid = control_id.to_owned();
        let act = action.to_owned();
        tokio::task::spawn_blocking(move || native_ax_perform_action(&cid, &act, value))
            .await
            .map_err(|e| format!("macOS AX direct_invoke task failed: {e}"))?
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (action, value);
        Err("macOS AX direct invoke unavailable on non-macOS host".into())
    }
}

pub(crate) async fn dispatch_active_controls(
    window_id: Option<&str>,
    max_depth: Option<u32>,
    excluded_hud_ids: Vec<u32>,
) -> Result<Vec<DesktopControlNode>, String> {
    #[cfg(target_os = "macos")]
    {
        use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
        use base64::Engine as _;

        let target_wid = window_id.map(str::to_owned);
        let target_wid_resolve = target_wid.clone();
        let excl_for_list = excluded_hud_ids.clone();
        let target = tokio::task::spawn_blocking(move || -> Result<MacOsAxTarget, String> {
            let displays = crate::driver_macos::capture::native_list_displays().unwrap_or_default();
            let windows = if target_wid_resolve.is_some() {
                crate::driver_macos::capture::native_list_windows(&excl_for_list, true)?
            } else {
                Vec::new()
            };
            resolve_macos_ax_target(target_wid_resolve.as_deref(), &windows, &displays)
        })
        .await
        .map_err(|e| format!("macOS AX target resolution task failed: {e}"))??;

        let target_pid = target.pid;
        let nodes = tokio::task::spawn_blocking(move || native_walk_ax_tree(target_pid, max_depth))
            .await
            .map_err(|e| format!("macOS AX walk task failed: {e}"))?
            .unwrap_or_default();
        if !nodes.is_empty() || dispatch_protected_entry_state().await.is_protected() {
            return Ok(nodes);
        }
        // Optional Vision OCR enrichment for unlabeled surfaces when AX yields no controls.
        let wid_cap = target_wid;
        if let Ok(Ok(frame)) = tokio::task::spawn_blocking(move || {
            crate::driver_macos::capture::native_capture_frame(
                None,
                wid_cap.as_deref(),
                Some(1280),
                Some("jpeg"),
                &excluded_hud_ids,
            )
        })
        .await
        {
            if let Ok(raw) = BASE64_STANDARD.decode(frame.data_base64.trim()) {
                let (w, h) = (frame.width, frame.height);
                let ocr_bounds = target.ocr_bounds;
                if let Ok(Ok(lines)) =
                    tokio::task::spawn_blocking(move || native_vision_ocr(&raw, w, h, ocr_bounds))
                        .await
                {
                    return Ok(ocr_lines_to_control_nodes(lines));
                }
            }
        }
        Ok(nodes)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (window_id, max_depth, excluded_hud_ids);
        Ok(Vec::new())
    }
}
