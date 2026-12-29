//! Pure JSON parsers for `hyprctl -j` monitor, client, activewindow, and cursorpos responses.

use serde_json::Value;

use crate::driver::{
    ControlBounds, CursorPoint, DisplayInfo, ForegroundWindowIdentity, WindowInfo,
};

pub(super) fn parse_hyprland_cursorpos(raw: &[u8]) -> Option<CursorPoint> {
    let val: Value = serde_json::from_slice(raw).ok()?;
    let cx = val.get("x").and_then(Value::as_f64)?;
    let cy = val.get("y").and_then(Value::as_f64)?;
    if cx.is_finite() && cy.is_finite() {
        Some(CursorPoint { x: cx, y: cy })
    } else {
        None
    }
}

pub(super) fn parse_hyprland_monitors(raw: &[u8]) -> Result<Vec<DisplayInfo>, String> {
    let parsed: Value =
        serde_json::from_slice(raw).map_err(|e| format!("invalid hyprctl monitors JSON: {e}"))?;
    let Some(arr) = parsed.as_array() else {
        return Ok(Vec::new());
    };
    let mut displays = Vec::with_capacity(arr.len());
    for m in arr {
        let name = m
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        displays.push(DisplayInfo {
            id: name.clone(),
            name,
            x: m.get("x").and_then(Value::as_i64).unwrap_or(0) as i32,
            y: m.get("y").and_then(Value::as_i64).unwrap_or(0) as i32,
            width: m.get("width").and_then(Value::as_u64).unwrap_or(0) as u32,
            height: m.get("height").and_then(Value::as_u64).unwrap_or(0) as u32,
            scale_factor: m.get("scale").and_then(Value::as_f64).unwrap_or(1.0),
            primary: m.get("focused").and_then(Value::as_bool).unwrap_or(false),
        });
    }
    if !displays.is_empty() && !displays.iter().any(|d| d.primary) {
        displays[0].primary = true;
    }
    Ok(displays)
}

pub(super) fn parse_hyprland_clients(
    raw: &[u8],
    include_minimized: bool,
) -> Result<Vec<WindowInfo>, String> {
    let parsed: Value =
        serde_json::from_slice(raw).map_err(|e| format!("invalid hyprctl clients JSON: {e}"))?;
    let Some(arr) = parsed.as_array() else {
        return Ok(Vec::new());
    };
    let mut windows = Vec::with_capacity(arr.len());
    for c in arr {
        let mapped = c.get("mapped").and_then(Value::as_bool).unwrap_or(true);
        let hidden = c.get("hidden").and_then(Value::as_bool).unwrap_or(false);
        let minimized = !mapped || hidden;
        if !include_minimized && minimized {
            continue;
        }
        let id = c
            .get("address")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if id.is_empty() {
            continue;
        }
        let at = c.get("at").and_then(Value::as_array);
        let size = c.get("size").and_then(Value::as_array);
        let x = at
            .and_then(|a| a.first())
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let y = at
            .and_then(|a| a.get(1))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let width = size
            .and_then(|a| a.first())
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let height = size
            .and_then(|a| a.get(1))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        windows.push(WindowInfo {
            id,
            title: c
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .into(),
            app_id: c
                .get("class")
                .and_then(Value::as_str)
                .unwrap_or("hyprland.window")
                .into(),
            pid: c.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32,
            bounds: ControlBounds {
                x,
                y,
                width,
                height,
            },
            minimized,
            display_id: c
                .get("monitor")
                .and_then(Value::as_i64)
                .map(|m| m.to_string()),
        });
    }
    Ok(windows)
}

pub(super) fn parse_hyprland_activewindow(raw: &[u8]) -> Result<ForegroundWindowIdentity, String> {
    let val: Value = serde_json::from_slice(raw)
        .map_err(|e| format!("invalid hyprctl activewindow JSON: {e}"))?;
    let id = val
        .get("address")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "no active Hyprland window".to_string())?;
    let app_id = val
        .get("class")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("hyprland.window");
    let title = val.get("title").and_then(Value::as_str).unwrap_or_default();
    let pid = val.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
    Ok(ForegroundWindowIdentity::new(id, app_id, title, pid))
}
