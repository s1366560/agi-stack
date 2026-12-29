//! Native Linux X11 screen capture engine built on `x11rb`:
//! - Sealed `memfd_create` `MIT-SHM` zero-copy readback with `GetImage` fallback.
//! - Server-side `XRender` bilinear downscaling (`max_width`) with CPU fallback.
//! - Delegates HUD-excluded reconstruction to [`crate::driver_x11::composite`].

#[path = "driver_x11_shm.rs"]
mod shm_buf;

#[cfg(target_os = "linux")]
pub use self::shm_buf::create_sealed_shm_memfd;
pub use self::shm_buf::{compute_scaled_dimensions, encode_rgba_frame};

#[cfg(target_os = "linux")]
pub use linux_capture::{X11CaptureDiagnostics, X11CaptureEngine};

#[cfg(target_os = "linux")]
mod linux_capture {
    use std::borrow::Cow;
    use std::sync::Arc;

    use image::RgbaImage;
    use x11rb::connection::Connection as _;
    use x11rb::image::{Image, PixelLayout};
    use x11rb::protocol::render::{
        self, ConnectionExt as _, PictOp, PictType, Pictformat, PictureWrapper, Transform,
    };
    use x11rb::protocol::shm::ConnectionExt as _;
    use x11rb::protocol::xproto::{
        self, ConnectionExt as _, CreateGCAux, Drawable, GcontextWrapper, ImageFormat, ImageOrder,
        PixmapWrapper, SubwindowMode, Visualid, Visualtype, Window,
    };
    use x11rb::rust_connection::RustConnection;

    use super::compute_scaled_dimensions;
    use super::shm_buf::{ShmReadError, ShmSegment};
    use crate::driver_x11::composite::{
        expand_excluded_x11_windows, top_level_ancestor, CompositeState, IntRect,
        ScreenCompositeSpec,
    };

    #[derive(Debug, Clone, Copy)]
    pub struct X11CaptureDiagnostics {
        pub mit_shm: bool,
        pub xrender: bool,
        pub xcomposite: bool,
    }

    /// Stateful X11 screen capture engine owning an `x11rb` connection,
    /// reusable sealed `MIT-SHM` segment, `XRender` format info, and
    /// `XComposite` HUD-exclusion state.
    pub struct X11CaptureEngine {
        conn: Arc<RustConnection>,
        screen: usize,
        root: Window,
        root_depth: u8,
        root_visual: Visualid,
        black_pixel: u32,
        visual: Visualtype,
        pixmap_format: xproto::Format,
        segment: Option<ShmSegment>,
        shm_capable: bool,
        render_format: Option<Pictformat>,
        composite: Option<CompositeState>,
    }

    impl X11CaptureEngine {
        pub fn connect() -> Result<Self, String> {
            let (conn, screen) = RustConnection::connect(None)
                .map_err(|e| format!("X11 capture connect failed: {e}"))?;
            let conn = Arc::new(conn);
            let setup = conn.setup();
            let root_screen = setup
                .roots
                .get(screen)
                .ok_or_else(|| "missing X11 default screen".to_string())?;
            let root = root_screen.root;
            let root_depth = root_screen.root_depth;
            let root_visual = root_screen.root_visual;
            let black_pixel = root_screen.black_pixel;
            let root_w = root_screen.width_in_pixels;
            let root_h = root_screen.height_in_pixels;

            let visual = root_screen
                .allowed_depths
                .iter()
                .flat_map(|d| &d.visuals)
                .find(|v| v.visual_id == root_visual)
                .copied()
                .ok_or_else(|| "missing X11 root visual".to_string())?;
            let pixmap_format = setup
                .pixmap_formats
                .iter()
                .find(|f| f.depth == root_depth)
                .copied()
                .ok_or_else(|| "missing X11 root pixmap format".to_string())?;

            let shm_capable = conn
                .shm_query_version()
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|v| (v.major_version, v.minor_version) >= (1, 2));
            let initial_bytes = u32::from(root_w)
                .saturating_mul(u32::from(root_h))
                .saturating_mul(4)
                .max(4096);
            let segment = if shm_capable {
                ShmSegment::create(&conn, initial_bytes).ok()
            } else {
                None
            };

            let pict_formats = conn
                .render_query_version(0, 11)
                .ok()
                .and_then(|c| c.reply().ok())
                .and_then(|_| conn.render_query_pict_formats().ok()?.reply().ok());
            let render_format = pict_formats.as_ref().and_then(|formats| {
                let vis = formats
                    .screens
                    .get(screen)?
                    .depths
                    .iter()
                    .flat_map(|d| &d.visuals)
                    .find(|v| v.visual == root_visual)?;
                formats
                    .formats
                    .iter()
                    .find(|f| {
                        f.id == vis.format
                            && f.depth == root_depth
                            && f.type_ == PictType::DIRECT
                            && f.direct.alpha_mask == 0
                    })
                    .map(|f| f.id)
            });

            let composite =
                CompositeState::init(&conn, screen, root, pict_formats.as_ref(), render_format);

            Ok(Self {
                conn,
                screen,
                root,
                root_depth,
                root_visual,
                black_pixel,
                visual,
                pixmap_format,
                shm_capable: segment.is_some(),
                segment,
                render_format,
                composite,
            })
        }

        pub fn diagnostics(&self) -> X11CaptureDiagnostics {
            X11CaptureDiagnostics {
                mit_shm: self.segment.is_some(),
                xrender: self.render_format.is_some(),
                xcomposite: self.composite.is_some(),
            }
        }

        fn pixmap_format_for_depth(&self, depth: u8) -> xproto::Format {
            self.conn
                .setup()
                .pixmap_formats
                .iter()
                .find(|f| f.depth == depth)
                .copied()
                .unwrap_or(self.pixmap_format)
        }

        fn visual_for(&self, depth: u8, visual_id: Option<Visualid>) -> Visualtype {
            let Some(scr) = self.conn.setup().roots.get(self.screen) else {
                return self.visual;
            };
            if let Some(vid) = visual_id {
                if let Some(v) = scr
                    .allowed_depths
                    .iter()
                    .flat_map(|d| &d.visuals)
                    .find(|v| v.visual_id == vid)
                {
                    return *v;
                }
            }
            scr.allowed_depths
                .iter()
                .find(|d| d.depth == depth)
                .and_then(|d| d.visuals.first().copied())
                .unwrap_or(self.visual)
        }

        pub fn capture_region(
            &mut self,
            region: Option<IntRect>,
            target_window: Option<Window>,
            excluded_ids: &[u64],
            max_width: Option<u32>,
        ) -> Result<RgbaImage, String> {
            if let Some(win) = target_window {
                let expanded = if excluded_ids.is_empty() {
                    Vec::new()
                } else {
                    expand_excluded_x11_windows(self.conn.as_ref(), self.root, excluded_ids)
                };
                if expanded.contains(&u64::from(win))
                    || top_level_ancestor(self.conn.as_ref(), self.root, win)
                        .is_some_and(|anc| expanded.contains(&u64::from(anc)))
                {
                    return Err("refusing to capture excluded companion HUD window".into());
                }
                return self.capture_single_window(win, &expanded, max_width);
            }

            let root_geom = self
                .conn
                .get_geometry(self.root)
                .map_err(|e| format!("X11 root geometry send failed: {e}"))?
                .reply()
                .map_err(|e| format!("X11 root geometry failed: {e}"))?;
            let root_rect = IntRect::from_xywh(
                0,
                0,
                u32::from(root_geom.width),
                u32::from(root_geom.height),
            )
            .ok_or_else(|| "invalid X11 root geometry".to_string())?;
            let bounds = match region {
                Some(r) => root_rect
                    .intersect(r)
                    .ok_or_else(|| "requested display region lies outside X11 root".to_string())?,
                None => root_rect,
            };
            let output = compute_scaled_dimensions(bounds.width, bounds.height, max_width);

            if !excluded_ids.is_empty()
                && CompositeState::any_excluded_window_visible(
                    self.conn.as_ref(),
                    self.root,
                    bounds,
                    excluded_ids,
                )?
            {
                return self.capture_excluded_root_region(bounds, excluded_ids, output);
            }

            self.read_drawable(
                self.root,
                bounds,
                self.root_depth,
                Some(self.root_visual),
                output,
            )
        }

        fn capture_excluded_root_region(
            &mut self,
            bounds: IntRect,
            excluded_ids: &[u64],
            output: (u32, u32),
        ) -> Result<RgbaImage, String> {
            let spec = ScreenCompositeSpec {
                root: self.root,
                root_depth: self.root_depth,
                root_visual: self.root_visual,
                black_pixel: self.black_pixel,
            };
            let conn = Arc::clone(&self.conn);
            let scratch = {
                let comp = self.composite.as_ref().ok_or_else(|| {
                    "XComposite extension unavailable for HUD capture exclusion".to_string()
                })?;
                comp.reconstruct_excluding(conn.as_ref(), spec, bounds, excluded_ids)?
            };
            let scratch_id = scratch.pixmap();
            let local = IntRect {
                x: 0,
                y: 0,
                width: bounds.width,
                height: bounds.height,
            };
            let frame = self.read_drawable(
                scratch_id,
                local,
                self.root_depth,
                Some(self.root_visual),
                output,
            );
            drop(scratch);
            frame
        }

        fn capture_single_window(
            &mut self,
            win: Window,
            excluded_ids: &[u64],
            max_width: Option<u32>,
        ) -> Result<RgbaImage, String> {
            let geom = self
                .conn
                .get_geometry(win)
                .map_err(|e| format!("X11 window geometry send failed: {e}"))?
                .reply()
                .map_err(|e| format!("X11 window geometry failed: {e}"))?;
            let visual_id = self
                .conn
                .get_window_attributes(win)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|a| a.visual);
            let client = IntRect::from_xywh(0, 0, u32::from(geom.width), u32::from(geom.height))
                .ok_or_else(|| "invalid X11 target window geometry".to_string())?;
            let output = compute_scaled_dimensions(client.width, client.height, max_width);

            let conn = Arc::clone(&self.conn);
            let named_opt = self
                .composite
                .as_ref()
                .and_then(|comp| comp.name_window_pixmap(conn.as_ref(), win).ok());
            if let Some(named) = named_opt {
                let pm_id = named.pixmap();
                let (pm_depth, pm_bounds) = self
                    .conn
                    .get_geometry(pm_id)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|pg| {
                        let bw = u32::from(geom.border_width);
                        let inner = if u32::from(pg.width) >= client.width.saturating_add(2 * bw)
                            && u32::from(pg.height) >= client.height.saturating_add(2 * bw)
                        {
                            IntRect::from_xywh(
                                i32::from(geom.border_width),
                                i32::from(geom.border_width),
                                client.width,
                                client.height,
                            )
                        } else {
                            IntRect::from_xywh(
                                0,
                                0,
                                u32::from(pg.width).min(client.width),
                                u32::from(pg.height).min(client.height),
                            )
                        };
                        (pg.depth, inner.unwrap_or(client))
                    })
                    .unwrap_or((geom.depth, client));
                let result = self.read_drawable(pm_id, pm_bounds, pm_depth, visual_id, output);
                drop(named);
                if let Ok(img) = result {
                    return Ok(img);
                }
            }

            if !excluded_ids.is_empty() {
                if let Ok(Ok(pos)) = self
                    .conn
                    .translate_coordinates(win, self.root, 0, 0)
                    .map(|c| c.reply())
                {
                    if let Some(win_root_rect) = IntRect::from_xywh(
                        i32::from(pos.dst_x),
                        i32::from(pos.dst_y),
                        client.width,
                        client.height,
                    ) {
                        if CompositeState::any_excluded_window_visible(
                            self.conn.as_ref(),
                            self.root,
                            win_root_rect,
                            excluded_ids,
                        )? {
                            return self.capture_excluded_root_region(
                                win_root_rect,
                                excluded_ids,
                                output,
                            );
                        }
                    }
                }
            }

            self.read_drawable(win, client, geom.depth, visual_id, output)
        }

        fn read_drawable(
            &mut self,
            drawable: Drawable,
            bounds: IntRect,
            depth: u8,
            visual_id: Option<Visualid>,
            output: (u32, u32),
        ) -> Result<RgbaImage, String> {
            let format = self.pixmap_format_for_depth(depth);
            let visual = self.visual_for(depth, visual_id);
            if output == (bounds.width, bounds.height) {
                return self.read_pixels(drawable, bounds, format, visual);
            }
            if depth == self.root_depth {
                if let Some(render_fmt) = self.render_format {
                    if let Ok(scaled) =
                        self.read_scaled_xrender(drawable, bounds, output, render_fmt)
                    {
                        return Ok(scaled);
                    }
                }
            }
            let frame = self.read_pixels(drawable, bounds, format, visual)?;
            Ok(image::imageops::resize(
                &frame,
                output.0,
                output.1,
                image::imageops::FilterType::Triangle,
            ))
        }

        fn read_scaled_xrender(
            &mut self,
            drawable: Drawable,
            bounds: IntRect,
            (out_w, out_h): (u32, u32),
            format: Pictformat,
        ) -> Result<RgbaImage, String> {
            let conn = Arc::clone(&self.conn);
            let c = conn.as_ref();
            let geom = c
                .get_geometry(drawable)
                .map_err(|e| format!("get_geometry failed: {e}"))?
                .reply()
                .map_err(|e| format!("get_geometry reply failed: {e}"))?;
            if geom.depth != self.pixmap_format.depth
                || bounds.x < 0
                || bounds.y < 0
                || bounds.x as u64 + u64::from(bounds.width) > u64::from(geom.width)
                || bounds.y as u64 + u64::from(bounds.height) > u64::from(geom.height)
            {
                return Err("XRender source bounds mismatch".into());
            }
            let bw = u16::try_from(bounds.width).map_err(|_| "bw overflow")?;
            let bh = u16::try_from(bounds.height).map_err(|_| "bh overflow")?;
            let mut attrs = render::CreatePictureAux::new().repeat(render::Repeat::PAD);
            let bounded = if (bounds.x, bounds.y, bw, bh) == (0, 0, geom.width, geom.height) {
                attrs = attrs.subwindowmode(SubwindowMode::INCLUDE_INFERIORS);
                None
            } else {
                let (pm, alloc) =
                    PixmapWrapper::create_pixmap_and_get_cookie(c, geom.depth, drawable, bw, bh)
                        .map_err(|e| format!("crop pixmap failed: {e}"))?;
                let (gc, create_gc) = GcontextWrapper::create_gc_and_get_cookie(
                    c,
                    drawable,
                    &CreateGCAux::new()
                        .graphics_exposures(0)
                        .subwindow_mode(SubwindowMode::INCLUDE_INFERIORS),
                )
                .map_err(|e| format!("crop gc failed: {e}"))?;
                let copy = c
                    .copy_area(
                        drawable,
                        pm.pixmap(),
                        gc.gcontext(),
                        i16::try_from(bounds.x).map_err(|_| "bx overflow")?,
                        i16::try_from(bounds.y).map_err(|_| "by overflow")?,
                        0,
                        0,
                        bw,
                        bh,
                    )
                    .map_err(|e| format!("crop copy_area failed: {e}"))?;
                for ck in [alloc, create_gc, copy] {
                    ck.check().map_err(|e| format!("crop check failed: {e}"))?;
                }
                Some(pm)
            };

            let ratio = |n: u32, d: u32| -> Result<i32, String> {
                i32::try_from(((u64::from(n) << 16) + u64::from(d / 2)) / u64::from(d.max(1)))
                    .map_err(|_| "XRender ratio overflow".into())
            };
            let transform = Transform {
                matrix11: ratio(bounds.width, out_w)?,
                matrix22: ratio(bounds.height, out_h)?,
                matrix33: 1 << 16,
                ..Default::default()
            };
            let w_u16 = u16::try_from(out_w).map_err(|_| "out_w overflow")?;
            let h_u16 = u16::try_from(out_h).map_err(|_| "out_h overflow")?;
            let (dst_pm, alloc) =
                PixmapWrapper::create_pixmap_and_get_cookie(c, geom.depth, drawable, w_u16, h_u16)
                    .map_err(|e| format!("dst pixmap failed: {e}"))?;
            let (src_pic, src_ck) = PictureWrapper::create_picture_and_get_cookie(
                c,
                bounded.as_ref().map_or(drawable, PixmapWrapper::pixmap),
                format,
                &attrs,
            )
            .map_err(|e| format!("src picture failed: {e}"))?;
            let (dst_pic, dst_ck) = PictureWrapper::create_picture_and_get_cookie(
                c,
                dst_pm.pixmap(),
                format,
                &render::CreatePictureAux::new(),
            )
            .map_err(|e| format!("dst picture failed: {e}"))?;
            let mat_ck = c
                .render_set_picture_transform(src_pic.picture(), transform)
                .map_err(|e| format!("render transform failed: {e}"))?;
            let filt_ck = c
                .render_set_picture_filter(src_pic.picture(), b"bilinear", &[])
                .map_err(|e| format!("render filter failed: {e}"))?;
            let comp_ck = c
                .render_composite(
                    PictOp::SRC,
                    src_pic.picture(),
                    x11rb::NONE,
                    dst_pic.picture(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    w_u16,
                    h_u16,
                )
                .map_err(|e| format!("render composite failed: {e}"))?;
            for ck in [alloc, src_ck, dst_ck, mat_ck, filt_ck, comp_ck] {
                ck.check()
                    .map_err(|e| format!("XRender scale check failed: {e}"))?;
            }
            let dst_id = dst_pm.pixmap();
            let frame = self.read_pixels(
                dst_id,
                IntRect {
                    x: 0,
                    y: 0,
                    width: out_w,
                    height: out_h,
                },
                self.pixmap_format,
                self.visual,
            );
            drop(dst_pic);
            drop(src_pic);
            drop(dst_pm);
            drop(bounded);
            frame
        }

        fn ensure_shm_capacity(&mut self, needed_bytes: u32) {
            if !self.shm_capable {
                return;
            }
            let fits = self
                .segment
                .as_ref()
                .is_some_and(|s| s.bytes >= needed_bytes as usize);
            if !fits {
                self.segment = ShmSegment::create(&self.conn, needed_bytes).ok();
                if self.segment.is_none() {
                    self.shm_capable = false;
                }
            }
        }

        fn get_image_bytes(
            conn: &RustConnection,
            drawable: Drawable,
            x: i16,
            y: i16,
            w: u16,
            h: u16,
        ) -> Result<Vec<u8>, String> {
            Ok(conn
                .get_image(ImageFormat::Z_PIXMAP, drawable, x, y, w, h, !0)
                .map_err(|e| format!("get_image send failed: {e}"))?
                .reply()
                .map_err(|e| format!("get_image reply failed: {e}"))?
                .data)
        }

        fn read_pixels(
            &mut self,
            drawable: Drawable,
            bounds: IntRect,
            pixmap_format: xproto::Format,
            visual: Visualtype,
        ) -> Result<RgbaImage, String> {
            let bpp_bytes = u32::from(pixmap_format.bits_per_pixel).div_ceil(8).max(4);
            let needed = bounds
                .width
                .saturating_mul(bounds.height)
                .saturating_mul(bpp_bytes);
            self.ensure_shm_capacity(needed);

            let width_u16 = u16::try_from(bounds.width).map_err(|_| "width overflow")?;
            let height_u16 = u16::try_from(bounds.height).map_err(|_| "height overflow")?;
            let x_i16 = i16::try_from(bounds.x).map_err(|_| "x overflow")?;
            let y_i16 = i16::try_from(bounds.y).map_err(|_| "y overflow")?;

            let data = if let Some(seg) = self.segment.as_mut() {
                match seg.read(self.conn.as_ref(), drawable, bounds, pixmap_format) {
                    Ok(slice) => Cow::Borrowed(slice),
                    Err(ShmReadError::Mismatch) => Cow::Owned(Self::get_image_bytes(
                        self.conn.as_ref(),
                        drawable,
                        x_i16,
                        y_i16,
                        width_u16,
                        height_u16,
                    )?),
                    Err(ShmReadError::Transport) => {
                        self.segment = None;
                        Cow::Owned(Self::get_image_bytes(
                            self.conn.as_ref(),
                            drawable,
                            x_i16,
                            y_i16,
                            width_u16,
                            height_u16,
                        )?)
                    }
                }
            } else {
                Cow::Owned(Self::get_image_bytes(
                    self.conn.as_ref(),
                    drawable,
                    x_i16,
                    y_i16,
                    width_u16,
                    height_u16,
                )?)
            };

            let order = self.conn.setup().image_byte_order;
            if pixmap_format.bits_per_pixel == 32
                && order == ImageOrder::LSB_FIRST
                && (visual.red_mask, visual.green_mask, visual.blue_mask)
                    == (0xff_0000, 0xff00, 0xff)
            {
                let rgba_bytes = match data {
                    Cow::Borrowed(bytes) => bytes
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|&[b, g, r, _]| [r, g, b, 255])
                        .collect::<Vec<_>>()
                        .into_flattened(),
                    Cow::Owned(mut bytes) => {
                        for px in bytes.as_chunks_mut::<4>().0 {
                            px.swap(0, 2);
                            px[3] = 255;
                        }
                        bytes
                    }
                };
                return RgbaImage::from_raw(bounds.width, bounds.height, rgba_bytes)
                    .ok_or_else(|| "invalid X11 32-bit pixel buffer length".to_string());
            }

            let image = Image::new(
                width_u16,
                height_u16,
                pixmap_format
                    .scanline_pad
                    .try_into()
                    .map_err(|_| "unsupported scanline_pad")?,
                pixmap_format.depth,
                pixmap_format
                    .bits_per_pixel
                    .try_into()
                    .map_err(|_| "unsupported bits_per_pixel")?,
                order
                    .try_into()
                    .map_err(|_| "unsupported image byte order")?,
                data,
            )
            .map_err(|e| format!("x11rb Image decode failed: {e:?}"))?;
            let layout = PixelLayout::from_visual_type(visual)
                .map_err(|e| format!("unsupported X11 visual layout: {e:?}"))?;
            Ok(RgbaImage::from_fn(bounds.width, bounds.height, |x, y| {
                let (r, g, b) = layout.decode(image.get_pixel(x as u16, y as u16));
                image::Rgba([(r >> 8) as u8, (g >> 8) as u8, (b >> 8) as u8, 255])
            }))
        }
    }
}
