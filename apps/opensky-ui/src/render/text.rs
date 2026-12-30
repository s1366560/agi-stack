//! Shared `cosmic-text` text shaping and premultiplied RGBA glyph blitting.

use cosmic_text::{
    Align, Attrs, Buffer, Ellipsize, EllipsizeHeightLimit, Family, Metrics, Shaping, Weight, Wrap,
};
use tiny_skia::Pixmap;

use crate::render::{ColorRgba, Rect, RenderContext};

/// Typography styling parameters for single-line and wrapped text rendering.
#[derive(Debug, Clone, Copy)]
pub struct TextStyle {
    pub font_size: f32,
    pub line_height: f32,
    pub weight: Weight,
    pub color: ColorRgba,
    pub align: Align,
}

impl TextStyle {
    pub const fn single(font_size: f32, weight: Weight, color: ColorRgba, align: Align) -> Self {
        Self {
            font_size,
            line_height: font_size * 1.25,
            weight,
            color,
            align,
        }
    }

    pub const fn wrapped(
        font_size: f32,
        line_height: f32,
        weight: Weight,
        color: ColorRgba,
    ) -> Self {
        Self {
            font_size,
            line_height,
            weight,
            color,
            align: Align::Left,
        }
    }
}

pub fn draw_text_single_line(
    ctx: &mut RenderContext,
    pixmap: &mut Pixmap,
    bounds: Rect,
    text: &str,
    style: TextStyle,
) {
    if bounds.width < 2.0 || bounds.height < 2.0 || text.is_empty() {
        return;
    }
    let line_h = bounds.height.max(style.line_height);
    let mut buffer = Buffer::new_empty(Metrics::new(style.font_size.max(6.0), line_h));
    buffer.set_size(Some(bounds.width), Some(line_h));
    buffer.set_wrap(Wrap::None);
    buffer.set_ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)));
    let single = text.lines().next().unwrap_or_default();
    let attrs = Attrs::new().family(Family::SansSerif).weight(style.weight);
    buffer.set_text(single, &attrs, Shaping::Advanced, Some(style.align));
    buffer.shape_until_scroll(&mut ctx.fonts, false);
    blit_buffer(ctx, pixmap, bounds, 0.0, style.color, &mut buffer);
}

pub fn draw_text_wrapped(
    ctx: &mut RenderContext,
    pixmap: &mut Pixmap,
    bounds: Rect,
    text: &str,
    style: TextStyle,
    scroll_y: f32,
) -> Option<(f32, f32)> {
    if bounds.width < 4.0 || bounds.height < 4.0 || text.is_empty() {
        return None;
    }
    let mut buffer = Buffer::new_empty(Metrics::new(
        style.font_size.max(6.0),
        style.line_height.max(8.0),
    ));
    buffer.set_size(Some(bounds.width), None);
    buffer.set_wrap(Wrap::WordOrGlyph);
    let attrs = Attrs::new().family(Family::SansSerif).weight(style.weight);
    buffer.set_text(text, &attrs, Shaping::Advanced, Some(style.align));
    buffer.shape_until_scroll(&mut ctx.fonts, false);
    // Use the actual shaped and wrapped lines, including line breaks and font fallback.
    // The blitter clips at the rounded pixel bounds. Clamp before painting the final frame.
    let last = buffer.layout_runs().last()?;
    let max_scroll = (last.line_top + last.line_height).ceil() - bounds.height.round();
    let max_scroll = max_scroll.max(0.0);
    let offset = scroll_y.clamp(0.0, max_scroll);
    blit_buffer(ctx, pixmap, bounds, offset, style.color, &mut buffer);
    Some((offset, max_scroll))
}

fn blit_buffer(
    ctx: &mut RenderContext,
    pixmap: &mut Pixmap,
    bounds: Rect,
    scroll_y: f32,
    color: ColorRgba,
    buffer: &mut Buffer,
) {
    let pw = pixmap.width() as i32;
    let ph = pixmap.height() as i32;
    let bx = bounds.x.round() as i32;
    let by = bounds.y.round() as i32;
    let bw = bounds.width.round() as i32;
    let bh = bounds.height.round() as i32;
    let y_shift = scroll_y.round() as i32;
    let dst = pixmap.data_mut();

    buffer.draw(
        &mut ctx.fonts,
        &mut ctx.cache,
        color.text(),
        |x, y, w, h, c| {
            let a = u32::from(c.a());
            if a == 0 {
                return;
            }
            let inv_a = 255 - a;
            let src = [c.r(), c.g(), c.b(), 255];
            for py in y..y + h as i32 {
                let local_y = py - y_shift;
                if local_y < 0 || local_y >= bh {
                    continue;
                }
                let dy = by + local_y;
                if dy < 0 || dy >= ph {
                    continue;
                }
                for px in x..x + w as i32 {
                    if px < 0 || px >= bw {
                        continue;
                    }
                    let dx = bx + px;
                    if dx < 0 || dx >= pw {
                        continue;
                    }
                    let offset = 4 * (dy as usize * pw as usize + dx as usize);
                    for (d, s) in dst[offset..offset + 4].iter_mut().zip(src) {
                        *d = ((u32::from(s) * a + u32::from(*d) * inv_a + 127) / 255) as u8;
                    }
                }
            }
        },
    );
}
