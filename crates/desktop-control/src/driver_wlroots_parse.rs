//! Pure JSON parsers for experimental `niri` and `swaymsg` outputs, windows, and focused trees.

use serde_json::Value;

use crate::driver::{ControlBounds, DisplayInfo, ForegroundWindowIdentity, WindowInfo};

pub(super) fn parse_niri_outputs(raw: &[u8]) -> Result<Vec<DisplayInfo>, String> {
    let parsed: Value =
        serde_json::from_slice(raw).map_err(|e| format!("invalid niri outputs JSON: {e}"))?;
    let Some(map) = parsed.as_object() else {
        return Ok(Vec::new());
    };
    let mut displays = Vec::with_capacity(map.len());
    for (name, item) in map {
        let logical = item.get("logical");
        displays.push(DisplayInfo {
            id: name.clone(),
            name: name.clone(),
            x: logical
                .and_then(|l| l.get("x"))
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32,
            y: logical
                .and_then(|l| l.get("y"))
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32,
            width: logical
                .and_then(|l| l.get("width"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32,
            height: logical
                .and_then(|l| l.get("height"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32,
            scale_factor: logical
                .and_then(|l| l.get("scale"))
                .and_then(Value::as_f64)
                .unwrap_or(1.0),
            primary: displays.is_empty(),
        });
    }
    Ok(displays)
}

pub(super) fn parse_sway_outputs(raw: &[u8]) -> Result<Vec<DisplayInfo>, String> {
    let parsed: Value =
        serde_json::from_slice(raw).map_err(|e| format!("invalid swaymsg outputs JSON: {e}"))?;
    let Some(arr) = parsed.as_array() else {
        return Ok(Vec::new());
    };
    let mut displays = Vec::with_capacity(arr.len());
    for item in arr {
        if !item.get("active").and_then(Value::as_bool).unwrap_or(true) {
            continue;
        }
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let rect = item.get("rect");
        displays.push(DisplayInfo {
            id: name.clone(),
            name,
            x: rect
                .and_then(|r| r.get("x"))
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32,
            y: rect
                .and_then(|r| r.get("y"))
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32,
            width: rect
                .and_then(|r| r.get("width"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32,
            height: rect
                .and_then(|r| r.get("height"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32,
            scale_factor: item.get("scale").and_then(Value::as_f64).unwrap_or(1.0),
            primary: item
                .get("focused")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        });
    }
    if !displays.is_empty() && !displays.iter().any(|d| d.primary) {
        displays[0].primary = true;
    }
    Ok(displays)
}

pub(super) fn parse_niri_windows(raw: &[u8]) -> Result<Vec<WindowInfo>, String> {
    let parsed: Value =
        serde_json::from_slice(raw).map_err(|e| format!("invalid niri windows JSON: {e}"))?;
    let Some(arr) = parsed.as_array() else {
        return Ok(Vec::new());
    };
    Ok(arr
        .iter()
        .filter_map(|w| {
            let id = w.get("id")?.as_u64()?.to_string();
            Some(WindowInfo {
                id,
                title: w
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .into(),
                app_id: w
                    .get("app_id")
                    .and_then(Value::as_str)
                    .unwrap_or("niri.window")
                    .into(),
                pid: w.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32,
                bounds: ControlBounds {
                    x: 0.0,
                    y: 0.0,
                    width: 0.0,
                    height: 0.0,
                },
                minimized: false,
                display_id: None,
            })
        })
        .collect())
}

pub(super) fn parse_niri_focused(raw: &[u8]) -> Result<ForegroundWindowIdentity, String> {
    let val: Value = serde_json::from_slice(raw)
        .map_err(|e| format!("invalid niri focused-window JSON: {e}"))?;
    let id = val
        .get("id")
        .and_then(Value::as_u64)
        .map(|n| n.to_string())
        .ok_or_else(|| "no focused niri window".to_string())?;
    let app_id = val
        .get("app_id")
        .and_then(Value::as_str)
        .unwrap_or("niri.window");
    let title = val.get("title").and_then(Value::as_str).unwrap_or_default();
    let pid = val.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
    Ok(ForegroundWindowIdentity::new(id, app_id, title, pid))
}

fn collect_sway_windows(node: &Value, out: &mut Vec<WindowInfo>) {
    if let Some(pid) = node.get("pid").and_then(Value::as_u64) {
        if pid > 0 {
            let id = node
                .get("id")
                .and_then(Value::as_i64)
                .map(|i| i.to_string())
                .unwrap_or_default();
            if !id.is_empty() {
                let rect = node.get("rect");
                let app_id = node
                    .get("app_id")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        node.get("window_properties")
                            .and_then(|p| p.get("class"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or("sway.window")
                    .to_string();
                out.push(WindowInfo {
                    id,
                    title: node
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    app_id,
                    pid: pid as u32,
                    bounds: ControlBounds {
                        x: rect
                            .and_then(|r| r.get("x"))
                            .and_then(Value::as_f64)
                            .unwrap_or(0.0),
                        y: rect
                            .and_then(|r| r.get("y"))
                            .and_then(Value::as_f64)
                            .unwrap_or(0.0),
                        width: rect
                            .and_then(|r| r.get("width"))
                            .and_then(Value::as_f64)
                            .unwrap_or(0.0),
                        height: rect
                            .and_then(|r| r.get("height"))
                            .and_then(Value::as_f64)
                            .unwrap_or(0.0),
                    },
                    minimized: !node.get("visible").and_then(Value::as_bool).unwrap_or(true),
                    display_id: None,
                });
            }
        }
    }
    for key in ["nodes", "floating_nodes"] {
        if let Some(children) = node.get(key).and_then(Value::as_array) {
            for child in children {
                collect_sway_windows(child, out);
            }
        }
    }
}

pub(super) fn parse_sway_windows(
    raw: &[u8],
    include_minimized: bool,
) -> Result<Vec<WindowInfo>, String> {
    let parsed: Value =
        serde_json::from_slice(raw).map_err(|e| format!("invalid swaymsg tree JSON: {e}"))?;
    let mut windows = Vec::new();
    collect_sway_windows(&parsed, &mut windows);
    if !include_minimized {
        windows.retain(|w| !w.minimized);
    }
    Ok(windows)
}

fn find_sway_focused(node: &Value) -> Option<ForegroundWindowIdentity> {
    if node.get("focused").and_then(Value::as_bool) == Some(true)
        && node.get("pid").and_then(Value::as_u64).unwrap_or(0) > 0
    {
        let id = node.get("id").and_then(Value::as_i64)?.to_string();
        let pid = node.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
        let title = node.get("name").and_then(Value::as_str).unwrap_or_default();
        let app_id = node
            .get("app_id")
            .and_then(Value::as_str)
            .unwrap_or("sway.window");
        return Some(ForegroundWindowIdentity::new(id, app_id, title, pid));
    }
    for key in ["nodes", "floating_nodes"] {
        if let Some(children) = node.get(key).and_then(Value::as_array) {
            for child in children {
                if let Some(found) = find_sway_focused(child) {
                    return Some(found);
                }
            }
        }
    }
    None
}

pub(super) fn parse_sway_focused(raw: &[u8]) -> Result<ForegroundWindowIdentity, String> {
    let val: Value =
        serde_json::from_slice(raw).map_err(|e| format!("invalid swaymsg tree JSON: {e}"))?;
    find_sway_focused(&val).ok_or_else(|| "no focused Sway window".into())
}
