//! `XComposite` HUD-excluded top-level window reconstruction and pure rectangle
//! geometry helpers for the Linux X11 native driver.

/// Signed integer rectangle used for X11 window and capture region planning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IntRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl IntRect {
    pub fn from_xywh(x: i32, y: i32, width: u32, height: u32) -> Option<Self> {
        if width == 0 || height == 0 {
            return None;
        }
        let _ = x.checked_add(i32::try_from(width).ok()?)?;
        let _ = y.checked_add(i32::try_from(height).ok()?)?;
        Some(Self {
            x,
            y,
            width,
            height,
        })
    }

    pub fn from_ltrb(left: i32, top: i32, right: i32, bottom: i32) -> Option<Self> {
        if right <= left || bottom <= top {
            return None;
        }
        let width = u32::try_from(right.checked_sub(left)?).ok()?;
        let height = u32::try_from(bottom.checked_sub(top)?).ok()?;
        Some(Self {
            x: left,
            y: top,
            width,
            height,
        })
    }

    pub const fn left(self) -> i32 {
        self.x
    }

    pub const fn top(self) -> i32 {
        self.y
    }

    pub fn right(self) -> i32 {
        self.x.saturating_add(self.width as i32)
    }

    pub fn bottom(self) -> i32 {
        self.y.saturating_add(self.height as i32)
    }

    pub fn intersect(self, other: Self) -> Option<Self> {
        let left = self.left().max(other.left());
        let top = self.top().max(other.top());
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        Self::from_ltrb(left, top, right, bottom)
    }
}

/// Subtracts an opaque rectangle from a list of uncovered gap rectangles.
pub fn subtract_rect_from_gaps(gaps: &mut Vec<IntRect>, opaque: IntRect) {
    for i in (0..gaps.len()).rev() {
        let gap = gaps[i];
        if let Some(r) = gap.intersect(opaque) {
            gaps.swap_remove(i);
            gaps.extend(
                [
                    IntRect::from_ltrb(gap.left(), gap.top(), gap.right(), r.top()),
                    IntRect::from_ltrb(gap.left(), r.bottom(), gap.right(), gap.bottom()),
                    IntRect::from_ltrb(gap.left(), r.top(), r.left(), r.bottom()),
                    IntRect::from_ltrb(r.right(), r.top(), gap.right(), r.bottom()),
                ]
                .into_iter()
                .flatten(),
            );
        }
    }
}

/// Removes excluded HUD window IDs from a stacking-ordered X11 window list.
pub fn filter_excluded_x11_windows(children: Vec<u32>, excluded_ids: &[u64]) -> Vec<u32> {
    if excluded_ids.is_empty() {
        return children;
    }
    children
        .into_iter()
        .filter(|&w| !excluded_ids.contains(&u64::from(w)))
        .collect()
}

/// Expands `excluded_ids` to include every raw excluded XID plus its ancestor
/// chain up to the immediate child of `root` (the WM reparenting frame).
pub fn expand_excluded_with_parent_fn(
    root: u32,
    excluded_ids: &[u64],
    mut parent_of: impl FnMut(u32) -> Option<u32>,
) -> Vec<u64> {
    let mut expanded = Vec::with_capacity(excluded_ids.len() * 2);
    let mut push_unique = |id: u64| {
        if !expanded.contains(&id) {
            expanded.push(id);
        }
    };
    for &raw_id in excluded_ids {
        push_unique(raw_id);
        let Ok(win) = u32::try_from(raw_id) else {
            continue;
        };
        if win == 0 || win == root {
            continue;
        }
        let mut cursor = win;
        for _ in 0..32 {
            let Some(parent) = parent_of(cursor) else {
                break;
            };
            if parent == 0 || parent == cursor {
                break;
            }
            if parent == root {
                push_unique(u64::from(cursor));
                break;
            }
            push_unique(u64::from(parent));
            cursor = parent;
        }
    }
    expanded
}

/// Clips `XShape` bounding rectangles against a window's outer `area`, capture
/// `region`, and remaining uncovered `gaps`. Returns an empty vector whenever
/// the window has an empty shape or is fully occluded by higher layers.
pub fn clip_shape_rectangles(
    raw_rects: &[(i16, i16, u16, u16)],
    area: IntRect,
    border_width: u16,
    region: IntRect,
    gaps: &[IntRect],
) -> Vec<IntRect> {
    raw_rects
        .iter()
        .filter_map(|&(rx, ry, rw, rh)| {
            IntRect::from_xywh(
                area.x + i32::from(border_width) + i32::from(rx),
                area.y + i32::from(border_width) + i32::from(ry),
                u32::from(rw),
                u32::from(rh),
            )?
            .intersect(area)?
            .intersect(region)
        })
        .filter(|rect| gaps.iter().any(|gap| gap.intersect(*rect).is_some()))
        .collect()
}

#[cfg(target_os = "linux")]
pub(crate) use linux_composite::{
    expand_excluded_x11_windows, top_level_ancestor, CompositeState, ScreenCompositeSpec,
};

#[cfg(target_os = "linux")]
mod linux_composite {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::composite::{self, ConnectionExt as _};
    use x11rb::protocol::render::{
        self, ConnectionExt as _, PictOp, PictType, Pictformat, PictureWrapper,
    };
    use x11rb::protocol::shape::{ConnectionExt as _, SK};
    use x11rb::protocol::xproto::{
        self, Atom, ClipOrdering, ConnectionExt as _, CreateGCAux, GcontextWrapper, MapState,
        Pixmap, PixmapWrapper, Rectangle, Visualid, Window, WindowClass,
    };
    use x11rb::rust_connection::RustConnection;

    use super::{
        clip_shape_rectangles, expand_excluded_with_parent_fn, filter_excluded_x11_windows,
        subtract_rect_from_gaps, IntRect,
    };

    pub(crate) fn expand_excluded_x11_windows(
        conn: &RustConnection,
        root: Window,
        excluded_ids: &[u64],
    ) -> Vec<u64> {
        expand_excluded_with_parent_fn(root, excluded_ids, |w| {
            conn.query_tree(w).ok()?.reply().ok().map(|r| r.parent)
        })
    }

    pub(crate) fn top_level_ancestor(
        conn: &RustConnection,
        root: Window,
        win: Window,
    ) -> Option<Window> {
        if win == 0 || win == root {
            return None;
        }
        let mut cursor = win;
        for _ in 0..32 {
            let tree = conn.query_tree(cursor).ok()?.reply().ok()?;
            if tree.parent == root {
                return Some(cursor);
            }
            if tree.parent == 0 || tree.parent == cursor {
                return None;
            }
            cursor = tree.parent;
        }
        None
    }

    #[derive(Clone, Copy)]
    pub(crate) struct ScreenCompositeSpec {
        pub(crate) root: Window,
        pub(crate) root_depth: u8,
        pub(crate) root_visual: Visualid,
        pub(crate) black_pixel: u32,
    }

    pub(crate) struct CompositeState {
        cm_atom: Atom,
        root_format: Option<Pictformat>,
        argb_formats: Vec<(Visualid, Pictformat)>,
        has_shape: bool,
        auto_redirected_root: bool,
    }

    struct LayerSpec {
        window: Window,
        area: IntRect,
        shape: Vec<IntRect>,
        depth: u8,
        argb: Option<Pictformat>,
    }

    impl CompositeState {
        pub(crate) fn init(
            conn: &RustConnection,
            screen: usize,
            root: Window,
            pict_formats: Option<&render::QueryPictFormatsReply>,
            root_format: Option<Pictformat>,
        ) -> Option<Self> {
            let ver = conn.composite_query_version(0, 4).ok()?.reply().ok()?;
            if (ver.major_version, ver.minor_version) < (0, 2) {
                return None;
            }
            let has_shape = conn
                .shape_query_version()
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some();
            let mut argb_formats = Vec::new();
            if let Some(formats) = pict_formats {
                if let Some(scr) = formats.screens.get(screen) {
                    for v in scr.depths.iter().flat_map(|d| &d.visuals) {
                        if let Some(f) = formats
                            .formats
                            .iter()
                            .find(|f| f.id == v.format && f.type_ == PictType::DIRECT)
                        {
                            let d = f.direct;
                            if f.depth == 32
                                && (d.red_shift, d.green_shift, d.blue_shift, d.alpha_shift)
                                    == (16, 8, 0, 24)
                                && (d.red_mask, d.green_mask, d.blue_mask, d.alpha_mask)
                                    == (255, 255, 255, 255)
                            {
                                argb_formats.push((v.visual, f.id));
                            }
                        }
                    }
                }
            }
            let cm_atom = conn
                .intern_atom(false, format!("_NET_WM_CM_S{screen}").as_bytes())
                .ok()?
                .reply()
                .ok()?
                .atom;
            let has_cm = conn
                .get_selection_owner(cm_atom)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|r| r.owner != x11rb::NONE);
            let auto_redirected_root = if has_cm {
                false
            } else {
                conn.composite_redirect_subwindows(root, composite::Redirect::AUTOMATIC)
                    .ok()
                    .and_then(|c| c.check().ok())
                    .is_some()
            };
            Some(Self {
                cm_atom,
                root_format,
                argb_formats,
                has_shape,
                auto_redirected_root,
            })
        }

        pub(crate) fn name_window_pixmap<'a>(
            &self,
            conn: &'a RustConnection,
            window: Window,
        ) -> Result<PixmapWrapper<&'a RustConnection>, String> {
            let pixmap = conn
                .generate_id()
                .map_err(|e| format!("generate_id failed: {e}"))?;
            conn.composite_name_window_pixmap(window, pixmap)
                .map_err(|e| format!("composite_name_window_pixmap send failed: {e}"))?
                .check()
                .map_err(|e| format!("composite_name_window_pixmap failed: {e}"))?;
            Ok(PixmapWrapper::for_pixmap(conn, pixmap))
        }

        pub(crate) fn any_excluded_window_visible(
            conn: &RustConnection,
            root: Window,
            region: IntRect,
            excluded_ids: &[u64],
        ) -> Result<bool, String> {
            if excluded_ids.is_empty() {
                return Ok(false);
            }
            let expanded = expand_excluded_x11_windows(conn, root, excluded_ids);
            let children = conn
                .query_tree(root)
                .map_err(|e| format!("X11 query_tree failed: {e}"))?
                .reply()
                .map_err(|e| format!("X11 query_tree reply failed: {e}"))?
                .children;
            for w in children {
                if !expanded.contains(&u64::from(w)) {
                    continue;
                }
                let Ok(Ok(attrs)) = conn.get_window_attributes(w).map(|c| c.reply()) else {
                    continue;
                };
                if attrs.class != WindowClass::INPUT_OUTPUT || attrs.map_state != MapState::VIEWABLE
                {
                    continue;
                }
                if let Ok(Ok(g)) = conn.get_geometry(w).map(|c| c.reply()) {
                    if let Some(area) = window_outer_rect(&g) {
                        if region.intersect(area).is_some() {
                            return Ok(true);
                        }
                    }
                }
            }
            Ok(false)
        }

        /// Reconstructs `region` onto a freshly allocated offscreen `Pixmap`
        /// excluding every window in `excluded_ids` (and its reparenting WM
        /// frame ancestor).
        pub(crate) fn reconstruct_excluding<'a>(
            &self,
            conn: &'a RustConnection,
            spec: ScreenCompositeSpec,
            region: IntRect,
            excluded_ids: &[u64],
        ) -> Result<PixmapWrapper<&'a RustConnection>, String> {
            let has_cm = conn
                .get_selection_owner(self.cm_atom)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|r| r.owner != x11rb::NONE);
            if !has_cm && !self.auto_redirected_root {
                let _ =
                    conn.composite_redirect_subwindows(spec.root, composite::Redirect::AUTOMATIC);
            }

            let expanded = expand_excluded_x11_windows(conn, spec.root, excluded_ids);
            let tree = conn
                .query_tree(spec.root)
                .map_err(|e| format!("X11 query_tree failed: {e}"))?
                .reply()
                .map_err(|e| format!("X11 query_tree reply failed: {e}"))?;

            let mut excluded_rects = Vec::new();
            for &w in &tree.children {
                if !expanded.contains(&u64::from(w)) {
                    continue;
                }
                let Ok(Ok(attrs)) = conn.get_window_attributes(w).map(|c| c.reply()) else {
                    continue;
                };
                if attrs.class != WindowClass::INPUT_OUTPUT || attrs.map_state != MapState::VIEWABLE
                {
                    continue;
                }
                if let Ok(Ok(g)) = conn.get_geometry(w).map(|c| c.reply()) {
                    if let Some(area) = window_outer_rect(&g).and_then(|a| a.intersect(region)) {
                        excluded_rects.push(area);
                    }
                }
            }

            let non_excluded = filter_excluded_x11_windows(tree.children, &expanded);
            let layers = self.collect_visible_layers(conn, spec, region, non_excluded);

            let w_u16 = u16::try_from(region.width).map_err(|_| "scratch width overflow")?;
            let h_u16 = u16::try_from(region.height).map_err(|_| "scratch height overflow")?;
            let (scratch, alloc) = PixmapWrapper::create_pixmap_and_get_cookie(
                conn,
                spec.root_depth,
                spec.root,
                w_u16,
                h_u16,
            )
            .map_err(|e| format!("create_pixmap failed: {e}"))?;
            alloc
                .check()
                .map_err(|e| format!("create_pixmap check failed: {e}"))?;

            let (gc, gc_cookie) = GcontextWrapper::create_gc_and_get_cookie(
                conn,
                scratch.pixmap(),
                &CreateGCAux::new()
                    .graphics_exposures(0)
                    .foreground(spec.black_pixel),
            )
            .map_err(|e| format!("create_gc failed: {e}"))?;
            gc_cookie
                .check()
                .map_err(|e| format!("create_gc check failed: {e}"))?;

            conn.poly_fill_rectangle(
                scratch.pixmap(),
                gc.gcontext(),
                &[Rectangle {
                    x: 0,
                    y: 0,
                    width: w_u16,
                    height: h_u16,
                }],
            )
            .map_err(|e| format!("poly_fill_rectangle failed: {e}"))?
            .check()
            .map_err(|e| format!("poly_fill_rectangle check failed: {e}"))?;

            // Copy non-HUD root background pixels outside excluded bounds first,
            // leaving excluded HUD rectangles cleared to black before painting
            // redirected non-HUD windows underneath.
            let mut safe_root_rects = vec![region];
            for hud_rect in &excluded_rects {
                subtract_rect_from_gaps(&mut safe_root_rects, *hud_rect);
            }
            for rect in safe_root_rects {
                if let (Ok(sx), Ok(sy), Ok(dx), Ok(dy), Ok(rw), Ok(rh)) = (
                    i16::try_from(rect.x),
                    i16::try_from(rect.y),
                    i16::try_from(rect.x - region.x),
                    i16::try_from(rect.y - region.y),
                    u16::try_from(rect.width),
                    u16::try_from(rect.height),
                ) {
                    let _ = conn
                        .copy_area(
                            spec.root,
                            scratch.pixmap(),
                            gc.gcontext(),
                            sx,
                            sy,
                            dx,
                            dy,
                            rw,
                            rh,
                        )
                        .map(|c| c.check());
                }
            }

            let target_picture = self.root_format.and_then(|fmt| {
                let (pic, ck) = PictureWrapper::create_picture_and_get_cookie(
                    conn,
                    scratch.pixmap(),
                    fmt,
                    &render::CreatePictureAux::new(),
                )
                .ok()?;
                ck.check().ok()?;
                Some(pic)
            });

            let target = PaintTarget {
                root_depth: spec.root_depth,
                scratch: scratch.pixmap(),
                gc: gc.gcontext(),
                picture: target_picture.as_ref().map(PictureWrapper::picture),
                region,
            };
            for layer in layers.iter().rev() {
                let Ok(named) = self.name_window_pixmap(conn, layer.window) else {
                    continue;
                };
                if let Ok(Ok(g)) = conn.get_geometry(named.pixmap()).map(|c| c.reply()) {
                    if g.root != spec.root
                        || g.depth != layer.depth
                        || u32::from(g.width) != layer.area.width
                        || u32::from(g.height) != layer.area.height
                    {
                        continue;
                    }
                }
                let _ = paint_layer(conn, &target, layer, named.pixmap());
            }

            Ok(scratch)
        }

        fn collect_visible_layers(
            &self,
            conn: &RustConnection,
            spec: ScreenCompositeSpec,
            region: IntRect,
            children_bottom_to_top: Vec<Window>,
        ) -> Vec<LayerSpec> {
            let mut pending = Vec::with_capacity(children_bottom_to_top.len());
            for w in children_bottom_to_top.into_iter().rev() {
                if let (Ok(attrs), Ok(geom)) = (conn.get_window_attributes(w), conn.get_geometry(w))
                {
                    pending.push((w, attrs, geom));
                }
            }
            let mut layers = Vec::new();
            let mut gaps = vec![region];
            for (window, attrs_ck, geom_ck) in pending {
                let Ok(attrs) = attrs_ck.reply() else {
                    continue;
                };
                if attrs.class != WindowClass::INPUT_OUTPUT || attrs.map_state != MapState::VIEWABLE
                {
                    continue;
                }
                let Ok(g) = geom_ck.reply() else {
                    continue;
                };
                let Some(area) = window_outer_rect(&g) else {
                    continue;
                };
                if !gaps.iter().any(|gap| gap.intersect(area).is_some()) {
                    continue;
                }
                let shape = self.window_shape_rects(conn, window, &g, area, region, &gaps);
                if shape.is_empty() {
                    continue;
                }
                let argb = if attrs.visual == spec.root_visual && g.depth == spec.root_depth {
                    for rect in &shape {
                        subtract_rect_from_gaps(&mut gaps, *rect);
                    }
                    None
                } else if g.depth == 32 {
                    let Some((_, fmt)) = self.argb_formats.iter().find(|(v, _)| *v == attrs.visual)
                    else {
                        continue;
                    };
                    Some(*fmt)
                } else {
                    continue;
                };
                layers.push(LayerSpec {
                    window,
                    area,
                    shape,
                    depth: g.depth,
                    argb,
                });
                if gaps.is_empty() {
                    break;
                }
            }
            layers
        }

        fn window_shape_rects(
            &self,
            conn: &RustConnection,
            window: Window,
            g: &xproto::GetGeometryReply,
            area: IntRect,
            region: IntRect,
            gaps: &[IntRect],
        ) -> Vec<IntRect> {
            if self.has_shape {
                if let Ok(Ok(reply)) = conn
                    .shape_get_rectangles(window, SK::BOUNDING)
                    .map(|c| c.reply())
                {
                    let raw: Vec<(i16, i16, u16, u16)> = reply
                        .rectangles
                        .into_iter()
                        .map(|r| (r.x, r.y, r.width, r.height))
                        .collect();
                    return clip_shape_rectangles(&raw, area, g.border_width, region, gaps);
                }
            }
            area.intersect(region).into_iter().collect()
        }
    }

    struct PaintTarget {
        root_depth: u8,
        scratch: Pixmap,
        gc: xproto::Gcontext,
        picture: Option<render::Picture>,
        region: IntRect,
    }

    fn paint_layer(
        conn: &RustConnection,
        target: &PaintTarget,
        layer: &LayerSpec,
        src_pixmap: Pixmap,
    ) -> Result<(), String> {
        let rect = target
            .region
            .intersect(layer.area)
            .ok_or_else(|| "layer outside region".to_string())?;
        let src = rect_relative_to(rect, layer.area)?;
        let dst = rect_relative_to(rect, target.region)?;
        let clip: Vec<Rectangle> = layer
            .shape
            .iter()
            .filter_map(|r| rect_relative_to(*r, target.region).ok())
            .collect();
        if clip.is_empty() {
            return Ok(());
        }
        if let (Some(fmt), Some(dst_pic)) = (layer.argb, target.picture) {
            let (picture, ck) = PictureWrapper::create_picture_and_get_cookie(
                conn,
                src_pixmap,
                fmt,
                &render::CreatePictureAux::new(),
            )
            .map_err(|e| format!("render_create_picture failed: {e}"))?;
            ck.check()
                .map_err(|e| format!("render_create_picture check failed: {e}"))?;
            conn.render_set_picture_clip_rectangles(dst_pic, 0, 0, &clip)
                .map_err(|e| format!("render clip failed: {e}"))?
                .check()
                .map_err(|e| format!("render clip check failed: {e}"))?;
            conn.render_composite(
                PictOp::OVER,
                picture.picture(),
                x11rb::NONE,
                dst_pic,
                src.x,
                src.y,
                0,
                0,
                dst.x,
                dst.y,
                dst.width,
                dst.height,
            )
            .map_err(|e| format!("render_composite failed: {e}"))?
            .check()
            .map_err(|e| format!("render_composite check failed: {e}"))?;
        } else if layer.depth == target.root_depth {
            conn.set_clip_rectangles(ClipOrdering::UNSORTED, target.gc, 0, 0, &clip)
                .map_err(|e| format!("set_clip_rectangles failed: {e}"))?
                .check()
                .map_err(|e| format!("set_clip_rectangles check failed: {e}"))?;
            conn.copy_area(
                src_pixmap,
                target.scratch,
                target.gc,
                src.x,
                src.y,
                dst.x,
                dst.y,
                dst.width,
                dst.height,
            )
            .map_err(|e| format!("copy_area failed: {e}"))?
            .check()
            .map_err(|e| format!("copy_area check failed: {e}"))?;
        }
        Ok(())
    }

    fn window_outer_rect(g: &xproto::GetGeometryReply) -> Option<IntRect> {
        let border = u32::from(g.border_width);
        IntRect::from_xywh(
            i32::from(g.x),
            i32::from(g.y),
            u32::from(g.width).saturating_add(2 * border),
            u32::from(g.height).saturating_add(2 * border),
        )
    }

    fn rect_relative_to(rect: IntRect, origin: IntRect) -> Result<Rectangle, String> {
        Ok(Rectangle {
            x: i16::try_from(rect.x - origin.x).map_err(|_| "rect x overflow")?,
            y: i16::try_from(rect.y - origin.y).map_err(|_| "rect y overflow")?,
            width: u16::try_from(rect.width).map_err(|_| "rect width overflow")?,
            height: u16::try_from(rect.height).map_err(|_| "rect height overflow")?,
        })
    }
}
