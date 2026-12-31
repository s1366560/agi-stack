//! Shared CPU rendering primitives (`tiny-skia` + `cosmic-text`), palette
//! tokens, and DPI helpers.

pub mod approval;
pub mod overlay;
pub mod panel;
pub mod pill;
mod text;

use std::sync::OnceLock;

use agistack_desktop_surface_protocol::HudMode;
use cosmic_text::{Color as TextColor, FontSystem, SwashCache};
use tiny_skia::{
    Color as SkiaColor, FillRule, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap, Stroke,
    Transform,
};

pub use text::{draw_text_single_line, draw_text_wrapped, TextStyle};

/// Logical or physical axis-aligned rectangle used for layout and hit-testing.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.x + self.width && py >= self.y && py < self.y + self.height
    }

    pub fn center(&self) -> (f32, f32) {
        (self.x + self.width * 0.5, self.y + self.height * 0.5)
    }

    pub fn inset(&self, dx: f32, dy: f32) -> Self {
        Self {
            x: self.x + dx,
            y: self.y + dy,
            width: (self.width - dx * 2.0).max(0.0),
            height: (self.height - dy * 2.0).max(0.0),
        }
    }
}

/// Straight RGBA color token converted into `tiny-skia` or `cosmic-text` colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorRgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl ColorRgba {
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    pub fn skia(self) -> SkiaColor {
        SkiaColor::from_rgba8(self.r, self.g, self.b, self.a)
    }

    pub fn text(self) -> TextColor {
        TextColor::rgba(self.r, self.g, self.b, self.a)
    }
}

/// Shared color tokens across Pill, Quick Panel, Overlay, and Approval Card.
pub struct Palette;

impl Palette {
    pub const SURFACE_BG: ColorRgba = ColorRgba::rgba(17, 21, 29, 242);
    pub const SURFACE_ELEVATED: ColorRgba = ColorRgba::rgba(28, 35, 48, 245);
    pub const SURFACE_INPUT: ColorRgba = ColorRgba::rgba(12, 16, 23, 245);
    pub const BORDER_SUBTLE: ColorRgba = ColorRgba::rgba(148, 163, 184, 72);
    pub const BORDER_AMBER: ColorRgba = ColorRgba::rgba(245, 158, 11, 200);
    pub const INK_PRIMARY: ColorRgba = ColorRgba::rgb(241, 245, 249);
    pub const INK_SECONDARY: ColorRgba = ColorRgba::rgb(148, 163, 184);
    pub const INK_MUTED: ColorRgba = ColorRgba::rgb(100, 116, 139);
    pub const ACCENT_GREEN: ColorRgba = ColorRgba::rgb(16, 185, 129);
    pub const ACCENT_GREEN_DIM: ColorRgba = ColorRgba::rgba(16, 185, 129, 56);
    pub const ACCENT_SKY: ColorRgba = ColorRgba::rgb(56, 189, 248);
    pub const ACCENT_SKY_DIM: ColorRgba = ColorRgba::rgba(56, 189, 248, 52);
    pub const ACCENT_AMBER: ColorRgba = ColorRgba::rgb(245, 158, 11);
    pub const ACCENT_AMBER_DIM: ColorRgba = ColorRgba::rgba(245, 158, 11, 56);
    pub const ACCENT_RED: ColorRgba = ColorRgba::rgb(239, 68, 68);
    pub const BUTTON_IDLE: ColorRgba = ColorRgba::rgba(51, 65, 85, 210);
    pub const BUTTON_DISABLED: ColorRgba = ColorRgba::rgba(30, 41, 59, 170);
}

/// Shared text shaping and glyph rasterization context.
pub struct RenderContext {
    pub fonts: FontSystem,
    pub cache: SwashCache,
}

impl Default for RenderContext {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderContext {
    pub fn new() -> Self {
        static FONT_DB: OnceLock<(String, cosmic_text::fontdb::Database)> = OnceLock::new();
        let (locale, db) = FONT_DB.get_or_init(|| {
            let (locale, mut db) = FontSystem::new().into_locale_and_db();
            let preferred = if cfg!(target_os = "windows") {
                ["Segoe UI", "Arial"]
            } else if cfg!(target_os = "macos") {
                [".AppleSystemUIFont", "Helvetica Neue"]
            } else {
                ["Noto Sans", "DejaVu Sans"]
            };
            for name in preferred {
                if db
                    .faces()
                    .any(|f| f.families.iter().any(|(family, _)| family == name))
                {
                    db.set_sans_serif_family(name);
                    break;
                }
            }
            (locale, db)
        });
        Self {
            fonts: FontSystem::new_with_locale_and_db(locale.clone(), db.clone()),
            cache: SwashCache::new(),
        }
    }
}

pub fn sanitize_scale(scale: f32) -> f32 {
    if scale.is_finite() && scale > 0.0 {
        scale.clamp(0.5, 4.0)
    } else {
        1.0
    }
}

pub fn status_dot_color(mode: HudMode, enabled: bool) -> ColorRgba {
    if !enabled {
        return Palette::INK_SECONDARY;
    }
    match mode {
        HudMode::Listening | HudMode::Acting => Palette::ACCENT_GREEN,
        HudMode::Reviewing | HudMode::Learning => Palette::ACCENT_AMBER,
        HudMode::Trouble => Palette::ACCENT_RED,
        HudMode::Reply => Palette::ACCENT_SKY,
        HudMode::Idle | HudMode::Standby => Palette::INK_SECONDARY,
    }
}

pub fn parse_hex_color(raw: &str) -> Option<ColorRgba> {
    let hex = raw.trim().strip_prefix('#')?;
    match hex.len() {
        3 => {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
            Some(ColorRgba::rgb(r, g, b))
        }
        6 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            Some(ColorRgba::rgb(r, g, b))
        }
        8 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            let a = u8::from_str_radix(&hex[6..8], 16).ok()?;
            Some(ColorRgba::rgba(r, g, b, a))
        }
        _ => None,
    }
}

/// Builds a rounded rectangle path whose four exterior corner pixels remain
/// strictly transparent (`alpha == 0`) when `radius > 0`.
pub fn rounded_rect_path(rect: Rect, radius: f32) -> Option<Path> {
    if rect.width <= 0.0 || rect.height <= 0.0 {
        return None;
    }
    let r = radius.clamp(0.0, (rect.width * 0.5).min(rect.height * 0.5));
    let k = r * 0.552_284_8;
    let (x0, y0, x1, y1) = (rect.x, rect.y, rect.x + rect.width, rect.y + rect.height);

    let mut pb = PathBuilder::new();
    pb.move_to(x0 + r, y0);
    pb.line_to(x1 - r, y0);
    if r > 0.0 {
        pb.cubic_to(x1 - r + k, y0, x1, y0 + r - k, x1, y0 + r);
    }
    pb.line_to(x1, y1 - r);
    if r > 0.0 {
        pb.cubic_to(x1, y1 - r + k, x1 - r + k, y1, x1 - r, y1);
    }
    pb.line_to(x0 + r, y1);
    if r > 0.0 {
        pb.cubic_to(x0 + r - k, y1, x0, y1 - r + k, x0, y1 - r);
    }
    pb.line_to(x0, y0 + r);
    if r > 0.0 {
        pb.cubic_to(x0, y0 + r - k, x0 + r - k, y0, x0 + r, y0);
    }
    pb.close();
    pb.finish()
}

fn anti_alias_paint(color: ColorRgba) -> Paint<'static> {
    let mut paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    paint.set_color(color.skia());
    paint
}

pub fn fill_rounded_rect(pixmap: &mut Pixmap, rect: Rect, radius: f32, color: ColorRgba) {
    if let Some(path) = rounded_rect_path(rect, radius) {
        pixmap.fill_path(
            &path,
            &anti_alias_paint(color),
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
}

pub fn stroke_rounded_rect(
    pixmap: &mut Pixmap,
    rect: Rect,
    radius: f32,
    width: f32,
    color: ColorRgba,
) {
    if let Some(path) = rounded_rect_path(rect, radius) {
        let stroke = Stroke {
            width: width.max(0.5),
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        pixmap.stroke_path(
            &path,
            &anti_alias_paint(color),
            &stroke,
            Transform::identity(),
            None,
        );
    }
}

pub fn fill_circle(pixmap: &mut Pixmap, cx: f32, cy: f32, radius: f32, color: ColorRgba) {
    if let Some(path) = PathBuilder::from_circle(cx, cy, radius) {
        pixmap.fill_path(
            &path,
            &anti_alias_paint(color),
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
}

pub fn stroke_circle(
    pixmap: &mut Pixmap,
    cx: f32,
    cy: f32,
    radius: f32,
    width: f32,
    color: ColorRgba,
) {
    if let Some(path) = PathBuilder::from_circle(cx, cy, radius) {
        let stroke = Stroke {
            width: width.max(0.5),
            ..Stroke::default()
        };
        pixmap.stroke_path(
            &path,
            &anti_alias_paint(color),
            &stroke,
            Transform::identity(),
            None,
        );
    }
}

pub fn stroke_line(
    pixmap: &mut Pixmap,
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
    width: f32,
    color: ColorRgba,
) {
    let mut pb = PathBuilder::new();
    pb.move_to(x1, y1);
    pb.line_to(x2, y2);
    if let Some(path) = pb.finish() {
        let stroke = Stroke {
            width: width.max(0.5),
            line_cap: LineCap::Round,
            ..Stroke::default()
        };
        pixmap.stroke_path(
            &path,
            &anti_alias_paint(color),
            &stroke,
            Transform::identity(),
            None,
        );
    }
}

/// Draws a crisp anti-aliased vector chevron centered inside `rect` (`up = true`
/// points upward for collapse, `up = false` points downward for expand).
pub fn draw_chevron(pixmap: &mut Pixmap, rect: Rect, up: bool, width: f32, color: ColorRgba) {
    if rect.width <= 0.0 || rect.height <= 0.0 {
        return;
    }
    let (cx, cy) = rect.center();
    let half_w = (rect.width * 0.42).max(1.5);
    let half_h = (rect.height * 0.28).max(1.5);
    let (y_edge, y_tip) = if up {
        (cy + half_h, cy - half_h)
    } else {
        (cy - half_h, cy + half_h)
    };
    let mut pb = PathBuilder::new();
    pb.move_to(cx - half_w, y_edge);
    pb.line_to(cx, y_tip);
    pb.line_to(cx + half_w, y_edge);
    if let Some(path) = pb.finish() {
        let stroke = Stroke {
            width: width.max(0.75),
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        pixmap.stroke_path(
            &path,
            &anti_alias_paint(color),
            &stroke,
            Transform::identity(),
            None,
        );
    }
}

#[cfg(test)]
mod tests;
