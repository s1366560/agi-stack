//! Native Linux X11 display enumeration (`RandR`) and EWMH window/foreground
//! queries built on `x11rb` (zero `xrandr`/`wmctrl`/`xprop` subprocesses).

/// Parses a positive decimal or `0x`-prefixed hex X11 window identifier.
pub fn parse_x11_window_id_u32(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return None;
    }
    let val = if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        if hex.is_empty() || hex.len() > 8 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        u32::from_str_radix(hex, 16).ok()?
    } else {
        if !trimmed.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        trimmed.parse::<u32>().ok()?
    };
    (val > 0).then_some(val)
}

/// Parses an X11 `WM_CLASS` NUL-delimited byte slice (`instance\0class\0`) into
/// `(instance, class)`.
pub fn parse_wm_class_bytes(raw: &[u8]) -> (Option<String>, Option<String>) {
    let mut parts = raw.split(|&b| b == 0);
    let instance = parts
        .next()
        .and_then(|b| std::str::from_utf8(b).ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let class = parts
        .next()
        .and_then(|b| std::str::from_utf8(b).ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    (instance, class)
}

/// Estimates a display scale factor from pixel dimensions and physical size in mm.
pub fn estimate_display_scale(width_px: u32, width_mm: u32, height_px: u32, height_mm: u32) -> f64 {
    if width_mm == 0 || height_mm == 0 || width_px == 0 || height_px == 0 {
        return 1.0;
    }
    let dpi_x = (f64::from(width_px) * 25.4) / f64::from(width_mm);
    let dpi_y = (f64::from(height_px) * 25.4) / f64::from(height_mm);
    let dpi = (dpi_x + dpi_y) * 0.5;
    if !dpi.is_finite() || dpi < 144.0 {
        1.0
    } else {
        ((dpi / 96.0) * 4.0).round() / 4.0
    }
}

/// Resolves the effective capture window against any active window lock on X11.
pub fn resolve_x11_capture_window(
    locked_window_id: Option<&str>,
    requested_window_id: Option<&str>,
) -> Result<Option<String>, String> {
    let locked = locked_window_id.map(str::trim).filter(|s| !s.is_empty());
    let requested = match requested_window_id {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("invalid empty X11 window_id".into());
            }
            Some(trimmed)
        }
        None => None,
    };
    match (locked, requested) {
        (Some(lock_id), Some(req_id)) if req_id != lock_id => Err(format!(
            "window_lock_violation: requested X11 capture window '{req_id}' does not match locked window '{lock_id}'"
        )),
        (Some(lock_id), _) => Ok(Some(lock_id.to_owned())),
        (None, Some(req_id)) => Ok(Some(req_id.to_owned())),
        (None, None) => Ok(None),
    }
}

fn canonicalize_x11_window_id(raw: &str) -> Option<String> {
    let val = parse_x11_window_id_u32(raw)?;
    let trimmed = raw.trim();
    if trimmed.starts_with("0x") || trimmed.starts_with("0X") {
        Some(format!("0x{val:x}"))
    } else {
        Some(val.to_string())
    }
}

/// Compatibility helper validating scoped X11 capture arguments (positive
/// numeric/hex window IDs only; non-numeric IDs and bare `display_id` fail closed).
pub fn build_x11_import_args(
    display_id: Option<&str>,
    effective_window_id: Option<&str>,
    format: Option<&str>,
) -> Result<Vec<String>, String> {
    let out_arg = if matches!(
        format.map(str::to_ascii_lowercase).as_deref(),
        Some("jpeg" | "jpg")
    ) {
        "jpeg:-"
    } else {
        "png:-"
    };
    if let Some(raw_wid) = effective_window_id {
        let wid = canonicalize_x11_window_id(raw_wid).ok_or_else(|| {
            "X11 native import requires numeric/hex window_id; delegate to scoped bridge"
                .to_string()
        })?;
        return Ok(vec!["-window".into(), wid, out_arg.into()]);
    }
    if let Some(raw_did) = display_id {
        if raw_did.trim().is_empty() {
            return Err("invalid empty X11 display_id".into());
        }
        return Err("X11 native import cannot scope capture to display_id without a window target; delegate to scoped bridge".into());
    }
    Ok(vec!["-window".into(), "root".into(), out_arg.into()])
}

#[cfg(target_os = "linux")]
pub use linux_windows::{
    active_window_pid_native, foreground_identity_native, list_displays_native,
    list_windows_native, window_pid_native,
};

#[cfg(target_os = "linux")]
mod linux_windows {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::randr::{self, ConnectionExt as _};
    use x11rb::protocol::xproto::{
        Atom, AtomEnum, ConnectionExt as _, MapState, Window, WindowClass,
    };
    use x11rb::rust_connection::RustConnection;

    use super::{estimate_display_scale, parse_wm_class_bytes};
    use crate::driver::{ControlBounds, DisplayInfo, ForegroundWindowIdentity, WindowInfo};

    fn intern_opt(conn: &RustConnection, name: &[u8]) -> Atom {
        conn.intern_atom(true, name)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.atom)
            .unwrap_or(x11rb::NONE)
    }

    fn read_u32_prop(conn: &RustConnection, win: Window, atom: Atom, kind: AtomEnum) -> Vec<u32> {
        if atom == x11rb::NONE {
            return Vec::new();
        }
        let Ok(Ok(reply)) = conn
            .get_property(false, win, atom, kind, 0, 4096)
            .map(|c| c.reply())
        else {
            return Vec::new();
        };
        if reply.type_ != u32::from(kind) || reply.format != 32 {
            return Vec::new();
        }
        reply.value32().into_iter().flatten().collect()
    }

    fn read_text_prop(conn: &RustConnection, win: Window, atom: Atom) -> Option<String> {
        if atom == x11rb::NONE {
            return None;
        }
        let reply = conn
            .get_property(false, win, atom, AtomEnum::ANY, 0, 4096)
            .ok()?
            .reply()
            .ok()?;
        if reply.type_ == x11rb::NONE || reply.value.is_empty() {
            return None;
        }
        let text = String::from_utf8_lossy(&reply.value)
            .trim_end_matches('\0')
            .to_string();
        (!text.is_empty()).then_some(text)
    }

    fn read_wm_class(conn: &RustConnection, win: Window) -> (Option<String>, Option<String>) {
        let Ok(Ok(reply)) = conn
            .get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 4096)
            .map(|c| c.reply())
        else {
            return (None, None);
        };
        if reply.value.is_empty() {
            return (None, None);
        }
        parse_wm_class_bytes(&reply.value)
    }

    fn window_title(conn: &RustConnection, win: Window, net_wm_name: Atom) -> String {
        read_text_prop(conn, win, net_wm_name)
            .or_else(|| read_text_prop(conn, win, AtomEnum::WM_NAME.into()))
            .unwrap_or_default()
    }

    pub fn window_pid_native(conn: &RustConnection, win: Window) -> Option<u32> {
        let pid_atom = intern_opt(conn, b"_NET_WM_PID");
        read_u32_prop(conn, win, pid_atom, AtomEnum::CARDINAL)
            .into_iter()
            .next()
            .filter(|&p| p > 0)
    }

    /// Queries connected X11 displays using RandR 1.5 `GetMonitors`, falling
    /// back to RandR `GetScreenResourcesCurrent` and finally root geometry.
    pub fn list_displays_native(
        conn: &RustConnection,
        screen_num: usize,
    ) -> Result<Vec<DisplayInfo>, String> {
        let scr = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or_else(|| "missing X11 default screen".to_string())?;
        let root = scr.root;
        let mut displays = Vec::new();

        if let Ok(Ok(reply)) = conn.randr_get_monitors(root, true).map(|c| c.reply()) {
            for mon in reply.monitors {
                if mon.width == 0 || mon.height == 0 {
                    continue;
                }
                let name = conn
                    .get_atom_name(mon.name)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|r| String::from_utf8_lossy(&r.name).into_owned())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| format!("monitor-{}", mon.name));
                displays.push(DisplayInfo {
                    id: name.clone(),
                    name,
                    x: i32::from(mon.x),
                    y: i32::from(mon.y),
                    width: u32::from(mon.width),
                    height: u32::from(mon.height),
                    scale_factor: estimate_display_scale(
                        u32::from(mon.width),
                        mon.width_in_millimeters,
                        u32::from(mon.height),
                        mon.height_in_millimeters,
                    ),
                    primary: mon.primary,
                });
            }
        }

        if displays.is_empty() {
            if let Ok(Ok(res)) = conn
                .randr_get_screen_resources_current(root)
                .map(|c| c.reply())
            {
                let primary_out = conn
                    .randr_get_output_primary(root)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|r| r.output)
                    .unwrap_or(0);
                for output in res.outputs {
                    let Ok(Ok(info)) = conn
                        .randr_get_output_info(output, res.config_timestamp)
                        .map(|c| c.reply())
                    else {
                        continue;
                    };
                    if info.connection != randr::Connection::CONNECTED || info.crtc == 0 {
                        continue;
                    }
                    let Ok(Ok(crtc)) = conn
                        .randr_get_crtc_info(info.crtc, res.config_timestamp)
                        .map(|c| c.reply())
                    else {
                        continue;
                    };
                    if crtc.width == 0 || crtc.height == 0 {
                        continue;
                    }
                    let name = String::from_utf8_lossy(&info.name).into_owned();
                    displays.push(DisplayInfo {
                        id: name.clone(),
                        name,
                        x: i32::from(crtc.x),
                        y: i32::from(crtc.y),
                        width: u32::from(crtc.width),
                        height: u32::from(crtc.height),
                        scale_factor: estimate_display_scale(
                            u32::from(crtc.width),
                            info.mm_width,
                            u32::from(crtc.height),
                            info.mm_height,
                        ),
                        primary: output == primary_out,
                    });
                }
            }
        }

        if displays.is_empty() {
            let geom = conn
                .get_geometry(root)
                .map_err(|e| format!("X11 root geometry failed: {e}"))?
                .reply()
                .map_err(|e| format!("X11 root geometry reply failed: {e}"))?;
            displays.push(DisplayInfo {
                id: format!("screen-{screen_num}"),
                name: format!("X11 Screen {screen_num}"),
                x: 0,
                y: 0,
                width: u32::from(geom.width),
                height: u32::from(geom.height),
                scale_factor: estimate_display_scale(
                    u32::from(geom.width),
                    u32::from(scr.width_in_millimeters),
                    u32::from(geom.height),
                    u32::from(scr.height_in_millimeters),
                ),
                primary: true,
            });
        }

        if !displays.iter().any(|d| d.primary) {
            if let Some(first) = displays.first_mut() {
                first.primary = true;
            }
        }
        Ok(displays)
    }

    fn display_for_bounds(bounds: &ControlBounds, displays: &[DisplayInfo]) -> Option<String> {
        let cx = bounds.x + bounds.width * 0.5;
        let cy = bounds.y + bounds.height * 0.5;
        displays
            .iter()
            .find(|d| {
                cx >= f64::from(d.x)
                    && cy >= f64::from(d.y)
                    && cx < f64::from(d.x) + f64::from(d.width)
                    && cy < f64::from(d.y) + f64::from(d.height)
            })
            .or_else(|| displays.first())
            .map(|d| d.id.clone())
    }

    /// Enumerates top-level EWMH windows (or viewable root children on bare
    /// X11/Xvfb), strictly excluding any companion HUD window IDs.
    pub fn list_windows_native(
        conn: &RustConnection,
        screen_num: usize,
        include_minimized: bool,
        excluded_ids: &[u64],
    ) -> Result<Vec<WindowInfo>, String> {
        let scr = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or_else(|| "missing X11 default screen".to_string())?;
        let root = scr.root;
        let displays = list_displays_native(conn, screen_num).unwrap_or_default();

        let client_list_atom = intern_opt(conn, b"_NET_CLIENT_LIST");
        let net_wm_name = intern_opt(conn, b"_NET_WM_NAME");
        let net_wm_pid = intern_opt(conn, b"_NET_WM_PID");
        let net_wm_state = intern_opt(conn, b"_NET_WM_STATE");
        let state_hidden = intern_opt(conn, b"_NET_WM_STATE_HIDDEN");

        let managed = read_u32_prop(conn, root, client_list_atom, AtomEnum::WINDOW);
        let managed_empty = managed.is_empty();
        let candidates = if !managed_empty {
            managed
        } else {
            conn.query_tree(root)
                .map_err(|e| format!("X11 query_tree failed: {e}"))?
                .reply()
                .map_err(|e| format!("X11 query_tree reply failed: {e}"))?
                .children
        };

        let expanded_excluded = if excluded_ids.is_empty() {
            Vec::new()
        } else {
            crate::driver_x11::composite::expand_excluded_x11_windows(conn, root, excluded_ids)
        };
        let mut windows = Vec::new();
        for win in candidates {
            if !expanded_excluded.is_empty()
                && (expanded_excluded.contains(&u64::from(win))
                    || crate::driver_x11::composite::top_level_ancestor(conn, root, win)
                        .is_some_and(|anc| expanded_excluded.contains(&u64::from(anc))))
            {
                continue;
            }
            let Ok(Ok(attrs)) = conn.get_window_attributes(win).map(|c| c.reply()) else {
                continue;
            };
            if attrs.class != WindowClass::INPUT_OUTPUT {
                continue;
            }
            let state_atoms = read_u32_prop(conn, win, net_wm_state, AtomEnum::ATOM);
            let minimized = (state_hidden != x11rb::NONE && state_atoms.contains(&state_hidden))
                || attrs.map_state != MapState::VIEWABLE;
            if minimized && !include_minimized {
                continue;
            }
            let title = window_title(conn, win, net_wm_name);
            let (instance, class) = read_wm_class(conn, win);
            if managed_empty && title.is_empty() && class.is_none() && instance.is_none() {
                continue;
            }
            let Ok(Ok(geom)) = conn.get_geometry(win).map(|c| c.reply()) else {
                continue;
            };
            let Ok(Ok(pos)) = conn
                .translate_coordinates(win, root, 0, 0)
                .map(|c| c.reply())
            else {
                continue;
            };
            let bounds = ControlBounds {
                x: f64::from(pos.dst_x),
                y: f64::from(pos.dst_y),
                width: f64::from(geom.width),
                height: f64::from(geom.height),
            };
            let pid = read_u32_prop(conn, win, net_wm_pid, AtomEnum::CARDINAL)
                .into_iter()
                .next()
                .unwrap_or(0);
            let app_id = class.or(instance).unwrap_or_else(|| "x11.window".into());
            let display_id = display_for_bounds(&bounds, &displays);
            windows.push(WindowInfo {
                id: format!("0x{win:x}"),
                title,
                app_id,
                pid,
                bounds,
                minimized,
                display_id,
            });
        }
        Ok(windows)
    }

    /// Returns the `_NET_WM_PID` of the currently active foreground X11 window
    /// when known (used to scope AT-SPI2 protected-entry probes to the active app).
    pub fn active_window_pid_native(conn: &RustConnection, screen_num: usize) -> Option<u32> {
        foreground_identity_native(conn, screen_num)
            .ok()
            .filter(|id| id.pid > 0)
            .map(|id| id.pid)
    }

    /// Resolves the active foreground X11 window identity via `GetInputFocus`
    /// and `_NET_ACTIVE_WINDOW`, normalizing focused child widgets to their
    /// top-level client window.
    pub fn foreground_identity_native(
        conn: &RustConnection,
        screen_num: usize,
    ) -> Result<ForegroundWindowIdentity, String> {
        let scr = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or_else(|| "missing X11 default screen".to_string())?;
        let root = scr.root;
        let client_list_atom = intern_opt(conn, b"_NET_CLIENT_LIST");
        let active_atom = intern_opt(conn, b"_NET_ACTIVE_WINDOW");
        let net_wm_name = intern_opt(conn, b"_NET_WM_NAME");
        let net_wm_pid = intern_opt(conn, b"_NET_WM_PID");

        let focus = conn
            .get_input_focus()
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.focus)
            .filter(|&w| w > 1 && w != root);
        let mut target = focus
            .or_else(|| {
                read_u32_prop(conn, root, active_atom, AtomEnum::WINDOW)
                    .into_iter()
                    .next()
                    .filter(|&w| w > 1 && w != root)
            })
            .ok_or_else(|| "no active X11 foreground window".to_string())?;

        let managed = read_u32_prop(conn, root, client_list_atom, AtomEnum::WINDOW);
        if !managed.is_empty() {
            let mut cursor = target;
            for _ in 0..32 {
                if managed.contains(&cursor) {
                    target = cursor;
                    break;
                }
                let Ok(Ok(tree)) = conn.query_tree(cursor).map(|c| c.reply()) else {
                    break;
                };
                if tree.parent <= 1 || tree.parent == root || tree.parent == cursor {
                    break;
                }
                cursor = tree.parent;
            }
        } else {
            for _ in 0..32 {
                let (inst, cls) = read_wm_class(conn, target);
                let title = window_title(conn, target, net_wm_name);
                if cls.is_some() || inst.is_some() || !title.is_empty() {
                    break;
                }
                let Ok(Ok(tree)) = conn.query_tree(target).map(|c| c.reply()) else {
                    break;
                };
                if tree.parent <= 1 || tree.parent == root || tree.parent == target {
                    break;
                }
                target = tree.parent;
            }
        }

        let title = window_title(conn, target, net_wm_name);
        let (instance, class) = read_wm_class(conn, target);
        let app_id = class.or(instance).unwrap_or_else(|| "x11.window".into());
        let pid = read_u32_prop(conn, target, net_wm_pid, AtomEnum::CARDINAL)
            .into_iter()
            .next()
            .unwrap_or(0);
        Ok(ForegroundWindowIdentity::new(
            format!("0x{target:x}"),
            app_id,
            title,
            pid,
        ))
    }
}
