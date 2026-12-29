//! 32-bit ARGB override-redirect X11 window creation, server-side backing
//! pixmap upload, XShape input masking, RandR display enumeration, and
//! compositor/XComposite capture-exclusion probing.

use agistack_desktop_surface_protocol::{CaptureExclusionMode, DisplayRect};
use tiny_skia::Pixmap;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::composite::ConnectionExt as _;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::render::ConnectionExt as _;
use x11rb::protocol::shape::{ConnectionExt as _, SK, SO};
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ClipOrdering, ConfigureWindowAux, ConnectionExt as _,
    CreateWindowAux, EventMask, Gcontext, ImageFormat, ImageOrder, Pixmap as XPixmap, PropMode,
    StackMode, VisualClass, Visualid, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::shape::rounded_rect_scanlines;

/// Interned EWMH/ICCCM atoms used to keep overlay windows always-on-top and
/// non-focus-stealing.
#[derive(Debug, Clone, Copy)]
pub struct X11Atoms {
    pub wm_state: u32,
    pub wm_state_above: u32,
    pub wm_protocols: u32,
    pub cm_selection: u32,
}

impl X11Atoms {
    pub fn intern(conn: &RustConnection, screen_num: usize) -> Result<Self, String> {
        let intern = |name: &[u8]| -> Result<u32, String> {
            conn.intern_atom(false, name)
                .map_err(|e| format!("intern atom: {e}"))?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| format!("intern atom reply: {e}"))
        };
        let cm_name = format!("_NET_WM_CM_S{screen_num}");
        Ok(Self {
            wm_state: intern(b"_NET_WM_STATE")?,
            wm_state_above: intern(b"_NET_WM_STATE_ABOVE")?,
            wm_protocols: intern(b"WM_PROTOCOLS")?,
            cm_selection: intern(cm_name.as_bytes())?,
        })
    }
}

/// Finds a 32-bit ARGB TrueColor visual via XRender (with fallback to screen
/// depth-32 TrueColor visuals so minimal Xvfb servers succeed cleanly).
pub fn find_argb32_visual(conn: &RustConnection, screen_num: usize) -> Result<Visualid, String> {
    if let Ok(cookie) = conn.render_query_pict_formats() {
        if let Ok(formats) = cookie.reply() {
            if let Some(screen) = formats.screens.get(screen_num) {
                for visual in screen
                    .depths
                    .iter()
                    .filter(|d| d.depth == 32)
                    .flat_map(|d| &d.visuals)
                {
                    let matches = formats.formats.iter().any(|f| {
                        let d = &f.direct;
                        f.id == visual.format
                            && (d.red_shift, d.green_shift, d.blue_shift, d.alpha_shift)
                                == (16, 8, 0, 24)
                            && (d.red_mask, d.green_mask, d.blue_mask, d.alpha_mask)
                                == (255, 255, 255, 255)
                    });
                    if matches {
                        return Ok(visual.visual);
                    }
                }
            }
        }
    }

    let screen = conn
        .setup()
        .roots
        .get(screen_num)
        .ok_or_else(|| "invalid X11 screen index".to_owned())?;
    for depth in &screen.allowed_depths {
        if depth.depth == 32 {
            if let Some(v) = depth
                .visuals
                .iter()
                .find(|v| v.class == VisualClass::TRUE_COLOR)
            {
                return Ok(v.visual_id);
            }
        }
    }
    Err("X11 server lacks 32-bit ARGB TrueColor visual".into())
}

/// Detects honest capture-exclusion capability on X11 / XWayland.
pub fn detect_capture_exclusion(
    conn: &RustConnection,
    atoms: X11Atoms,
    via_xwayland: bool,
) -> CaptureExclusionMode {
    if via_xwayland {
        return CaptureExclusionMode::HideFallback;
    }
    let has_compositor = conn
        .get_selection_owner(atoms.cm_selection)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some_and(|r| r.owner != x11rb::NONE);
    let has_composite_ext = conn
        .composite_query_version(0, 4)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some_and(|v| (v.major_version, v.minor_version) >= (0, 2));
    if has_compositor && has_composite_ext {
        CaptureExclusionMode::Composite
    } else {
        CaptureExclusionMode::HideFallback
    }
}

/// Enumerates active monitors via RandR, falling back to the X11 root screen.
pub fn query_displays(conn: &RustConnection, screen_num: usize) -> Vec<DisplayRect> {
    let Some(screen) = conn.setup().roots.get(screen_num) else {
        return Vec::new();
    };
    let root = screen.root;
    let primary_output = conn
        .randr_get_output_primary(root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.output);

    if let Some(res) = conn
        .randr_get_screen_resources_current(root)
        .ok()
        .and_then(|c| c.reply().ok())
    {
        let mut out = Vec::new();
        for &output in &res.outputs {
            let Some(info) = conn
                .randr_get_output_info(output, res.config_timestamp)
                .ok()
                .and_then(|c| c.reply().ok())
            else {
                continue;
            };
            if info.crtc == 0 {
                continue;
            }
            let Some(crtc) = conn
                .randr_get_crtc_info(info.crtc, res.config_timestamp)
                .ok()
                .and_then(|c| c.reply().ok())
            else {
                continue;
            };
            if crtc.width == 0 || crtc.height == 0 {
                continue;
            }
            let name = String::from_utf8_lossy(&info.name).into_owned();
            let display_id = if name.is_empty() {
                format!("x11-output-{output}")
            } else {
                name
            };
            out.push(DisplayRect {
                display_id,
                x: i32::from(crtc.x),
                y: i32::from(crtc.y),
                width: u32::from(crtc.width),
                height: u32::from(crtc.height),
                scale_factor: 1.0,
                primary: primary_output == Some(output),
            });
        }
        if !out.is_empty() {
            if !out.iter().any(|d| d.primary) {
                out[0].primary = true;
            }
            return out;
        }
    }

    vec![DisplayRect {
        display_id: format!("x11-screen-{screen_num}"),
        x: 0,
        y: 0,
        width: u32::from(screen.width_in_pixels).max(1),
        height: u32::from(screen.height_in_pixels).max(1),
        scale_factor: 1.0,
        primary: true,
    }]
}

/// Shared screen resources needed to allocate 32-bit ARGB override-redirect windows.
#[derive(Debug, Clone, Copy)]
pub struct X11ScreenContext {
    pub root: Window,
    pub visual: Visualid,
    pub colormap: u32,
    pub atoms: X11Atoms,
}

/// Owned 32-bit ARGB override-redirect X11 window with retained backing pixmap.
pub struct X11LayerWindow {
    pub window: Window,
    pub display_id: Option<String>,
    backing_pixmap: Option<(XPixmap, u32, u32)>,
    pub mapped: bool,
    pub bounds: (i32, i32, u32, u32),
    click_through: bool,
}

impl X11LayerWindow {
    pub fn create(
        conn: &RustConnection,
        screen: X11ScreenContext,
        events: EventMask,
        click_through: bool,
        display_id: Option<String>,
    ) -> Result<Self, String> {
        let window = conn
            .generate_id()
            .map_err(|e| format!("generate window id: {e}"))?;
        let attrs = CreateWindowAux::new()
            .background_pixel(0)
            .border_pixel(0)
            .override_redirect(1)
            .colormap(screen.colormap)
            .event_mask(events | EventMask::EXPOSURE);
        conn.create_window(
            32,
            window,
            screen.root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.visual,
            &attrs,
        )
        .map_err(|e| format!("create_window: {e}"))?
        .check()
        .map_err(|e| format!("create_window check: {e}"))?;

        let _ = conn.change_property32(
            PropMode::REPLACE,
            window,
            screen.atoms.wm_state,
            AtomEnum::ATOM,
            &[screen.atoms.wm_state_above],
        );
        // ICCCM InputHint = false; do not advertise WM_TAKE_FOCUS.
        let _ = conn.change_property32(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_HINTS,
            AtomEnum::WM_HINTS,
            &[1, 0, 0, 0, 0, 0, 0, 0, 0],
        );
        let _ = conn.change_property32(
            PropMode::REPLACE,
            window,
            screen.atoms.wm_protocols,
            AtomEnum::ATOM,
            &[],
        );

        if click_through {
            let _ = conn.shape_rectangles(
                SO::SET,
                SK::INPUT,
                ClipOrdering::UNSORTED,
                window,
                0,
                0,
                &[],
            );
        }

        Ok(Self {
            window,
            display_id,
            backing_pixmap: None,
            mapped: false,
            bounds: (0, 0, 1, 1),
            click_through,
        })
    }

    pub fn present(
        &mut self,
        conn: &RustConnection,
        gc: Gcontext,
        pixmap: &Pixmap,
        x: i32,
        y: i32,
        corner_radius_px: f32,
    ) -> Result<(), String> {
        let w = pixmap.width().max(1);
        let h = pixmap.height().max(1);

        let needs_new_backing = self
            .backing_pixmap
            .is_none_or(|(_, bw, bh)| bw != w || bh != h);
        if needs_new_backing {
            if let Some((old_id, _, _)) = self.backing_pixmap.take() {
                let _ = conn.free_pixmap(old_id);
            }
            let pid = conn
                .generate_id()
                .map_err(|e| format!("generate pixmap id: {e}"))?;
            conn.create_pixmap(32, pid, self.window, w as u16, h as u16)
                .map_err(|e| format!("create_pixmap: {e}"))?
                .check()
                .map_err(|e| format!("create_pixmap check: {e}"))?;
            self.backing_pixmap = Some((pid, w, h));
        }

        let Some((pid, _, _)) = self.backing_pixmap else {
            return Ok(());
        };

        upload_argb32_pixmap(conn, pid, gc, pixmap)?;

        let _ = conn.change_window_attributes(
            self.window,
            &ChangeWindowAttributesAux::new().background_pixmap(pid),
        );

        let next_bounds = (x, y, w, h);
        if self.bounds != next_bounds {
            let _ = conn.configure_window(
                self.window,
                &ConfigureWindowAux::new()
                    .x(x)
                    .y(y)
                    .width(w)
                    .height(h)
                    .stack_mode(StackMode::ABOVE),
            );
            self.bounds = next_bounds;
        }

        if self.click_through {
            let _ = conn.shape_rectangles(
                SO::SET,
                SK::INPUT,
                ClipOrdering::UNSORTED,
                self.window,
                0,
                0,
                &[],
            );
        } else {
            let rects = rounded_rect_scanlines(w, h, corner_radius_px);
            let _ = conn.shape_rectangles(
                SO::SET,
                SK::INPUT,
                ClipOrdering::UNSORTED,
                self.window,
                0,
                0,
                &rects,
            );
        }

        if !self.mapped {
            let _ = conn.map_window(self.window);
            let _ = conn.configure_window(
                self.window,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            );
            self.mapped = true;
        }

        let _ = conn.copy_area(pid, self.window, gc, 0, 0, 0, 0, w as u16, h as u16);
        let _ = conn.flush();
        Ok(())
    }

    pub fn repair_expose(&self, conn: &RustConnection, gc: Gcontext) {
        if let Some((pid, w, h)) = self.backing_pixmap {
            let _ = conn.copy_area(pid, self.window, gc, 0, 0, 0, 0, w as u16, h as u16);
            let _ = conn.flush();
        }
    }

    pub fn unmap(&mut self, conn: &RustConnection) {
        if self.mapped {
            let _ = conn.unmap_window(self.window);
            self.mapped = false;
            let _ = conn.flush();
        }
    }

    pub fn destroy(&mut self, conn: &RustConnection) {
        if let Some((pid, _, _)) = self.backing_pixmap.take() {
            let _ = conn.free_pixmap(pid);
        }
        let _ = conn.destroy_window(self.window);
        self.mapped = false;
    }
}

/// Uploads premultiplied RGBA `tiny-skia` pixels to an X11 depth-32 pixmap in
/// chunked `PutImage` requests respecting `conn.maximum_request_bytes()`.
fn upload_argb32_pixmap(
    conn: &RustConnection,
    dst: XPixmap,
    gc: Gcontext,
    pixmap: &Pixmap,
) -> Result<(), String> {
    let w = pixmap.width() as usize;
    let h = pixmap.height() as usize;
    if w == 0 || h == 0 {
        return Ok(());
    }
    let little = conn.setup().image_byte_order == ImageOrder::LSB_FIRST;
    let row_bytes = w * 4;
    let max_payload = conn
        .maximum_request_bytes()
        .saturating_sub(64)
        .max(row_bytes);
    let rows_per_chunk = (max_payload / row_bytes).clamp(1, h);

    let src = pixmap.data();
    let mut chunk_buf = Vec::with_capacity(rows_per_chunk * row_bytes);
    let mut y = 0_usize;
    while y < h {
        let count = (h - y).min(rows_per_chunk);
        chunk_buf.clear();
        let start = y * row_bytes;
        let end = (y + count) * row_bytes;
        for &[r, g, b, a] in src[start..end].as_chunks::<4>().0 {
            if little {
                chunk_buf.extend_from_slice(&[b, g, r, a]);
            } else {
                chunk_buf.extend_from_slice(&[a, r, g, b]);
            }
        }
        conn.put_image(
            ImageFormat::Z_PIXMAP,
            dst,
            gc,
            w as u16,
            count as u16,
            0,
            y as i16,
            0,
            32,
            &chunk_buf,
        )
        .map_err(|e| format!("put_image: {e}"))?;
        y += count;
    }
    Ok(())
}
