//! Per-monitor HiDPI click-through overlay Canvas renderer supporting batched
//! numbered `Badges` (up to 64+ controls in one frame), `Box`, `Pointer`,
//! `Tap` ripples, `Label`, and `Line` vector primitives.

use agistack_desktop_surface_protocol::{DisplayRect, OverlayPrimitive};
use cosmic_text::{Align, Weight};
use tiny_skia::Pixmap;

use crate::render::{
    draw_text_single_line, fill_circle, fill_rounded_rect, parse_hex_color, sanitize_scale,
    stroke_circle, stroke_line, stroke_rounded_rect, ColorRgba, Palette, Rect, RenderContext,
    TextStyle,
};
use crate::state::truncate_graphemes;

const MAX_CANVAS_DIM: u32 = 8192;

/// Renders `primitives` onto a transparent physical-DPI canvas for `display`.
pub fn render_overlay(
    ctx: &mut RenderContext,
    display: &DisplayRect,
    primitives: &[OverlayPrimitive],
) -> Option<Pixmap> {
    if display.width == 0 || display.height == 0 {
        return None;
    }
    let scale = sanitize_scale(display.scale_factor as f32);
    let pw = ((display.width as f32) * scale)
        .round()
        .clamp(1.0, MAX_CANVAS_DIM as f32) as u32;
    let ph = ((display.height as f32) * scale)
        .round()
        .clamp(1.0, MAX_CANVAS_DIM as f32) as u32;
    let mut pixmap = Pixmap::new(pw, ph)?;

    let ox = display.x as f64;
    let oy = display.y as f64;

    for primitive in primitives {
        match primitive {
            OverlayPrimitive::Badges { items, color, .. } => {
                let accent = color
                    .as_deref()
                    .and_then(parse_hex_color)
                    .unwrap_or(Palette::ACCENT_SKY);
                let fill_tint = ColorRgba::rgba(accent.r, accent.g, accent.b, 36);
                for badge in items {
                    let rx = ((badge.x - ox) as f32) * scale;
                    let ry = ((badge.y - oy) as f32) * scale;
                    let rw = (badge.width as f32) * scale;
                    let rh = (badge.height as f32) * scale;
                    if !intersects_canvas(rx, ry, rw, rh, pw as f32, ph as f32) {
                        continue;
                    }
                    let target_rect = Rect::new(rx, ry, rw.max(12.0 * scale), rh.max(12.0 * scale));
                    fill_rounded_rect(&mut pixmap, target_rect, 6.0 * scale, fill_tint);
                    stroke_rounded_rect(&mut pixmap, target_rect, 6.0 * scale, 1.8 * scale, accent);

                    let num_text = badge.number.to_string();
                    let tag_w = (22.0 + (num_text.len().saturating_sub(1) as f32) * 7.0) * scale;
                    let tag_h = 20.0 * scale;
                    let tag_x = (rx - 4.0 * scale).clamp(2.0 * scale, (pw as f32 - tag_w).max(2.0));
                    let tag_y = (ry - tag_h * 0.5).clamp(2.0 * scale, (ph as f32 - tag_h).max(2.0));
                    let tag_rect = Rect::new(tag_x, tag_y, tag_w, tag_h);
                    fill_rounded_rect(&mut pixmap, tag_rect, 6.0 * scale, accent);
                    draw_text_single_line(
                        ctx,
                        &mut pixmap,
                        tag_rect.inset(2.0 * scale, 2.0 * scale),
                        &num_text,
                        TextStyle::single(
                            11.5 * scale,
                            Weight::BOLD,
                            ColorRgba::rgb(10, 14, 22),
                            Align::Center,
                        ),
                    );
                }
            }
            OverlayPrimitive::Box {
                x,
                y,
                width,
                height,
                label,
                color,
                ..
            } => {
                let accent = color
                    .as_deref()
                    .and_then(parse_hex_color)
                    .unwrap_or(Palette::ACCENT_AMBER);
                let rx = ((*x - ox) as f32) * scale;
                let ry = ((*y - oy) as f32) * scale;
                let rw = (*width as f32) * scale;
                let rh = (*height as f32) * scale;
                if !intersects_canvas(rx, ry, rw, rh, pw as f32, ph as f32) {
                    continue;
                }
                let rect = Rect::new(rx, ry, rw.max(4.0), rh.max(4.0));
                fill_rounded_rect(
                    &mut pixmap,
                    rect,
                    8.0 * scale,
                    ColorRgba::rgba(accent.r, accent.g, accent.b, 32),
                );
                stroke_rounded_rect(&mut pixmap, rect, 8.0 * scale, 2.2 * scale, accent);
                if let Some(text) = label.as_deref().filter(|s| !s.trim().is_empty()) {
                    draw_floating_label(
                        ctx,
                        &mut pixmap,
                        rx,
                        (ry - 24.0 * scale).max(4.0),
                        text,
                        accent,
                        scale,
                    );
                }
            }
            OverlayPrimitive::Pointer {
                x, y, label, color, ..
            } => {
                let accent = color
                    .as_deref()
                    .and_then(parse_hex_color)
                    .unwrap_or(Palette::ACCENT_GREEN);
                let px = ((*x - ox) as f32) * scale;
                let py = ((*y - oy) as f32) * scale;
                let margin = 24.0 * scale;
                if !intersects_canvas(
                    px - margin,
                    py - margin,
                    margin * 2.0,
                    margin * 2.0,
                    pw as f32,
                    ph as f32,
                ) {
                    continue;
                }
                stroke_circle(&mut pixmap, px, py, 14.0 * scale, 2.0 * scale, accent);
                fill_circle(&mut pixmap, px, py, 5.0 * scale, accent);
                if let Some(text) = label.as_deref().filter(|s| !s.trim().is_empty()) {
                    draw_floating_label(
                        ctx,
                        &mut pixmap,
                        px + 16.0 * scale,
                        py - 10.0 * scale,
                        text,
                        accent,
                        scale,
                    );
                }
            }
            OverlayPrimitive::Tap { x, y, color, .. } => {
                let accent = color
                    .as_deref()
                    .and_then(parse_hex_color)
                    .unwrap_or(Palette::ACCENT_GREEN);
                let px = ((*x - ox) as f32) * scale;
                let py = ((*y - oy) as f32) * scale;
                let margin = 32.0 * scale;
                if !intersects_canvas(
                    px - margin,
                    py - margin,
                    margin * 2.0,
                    margin * 2.0,
                    pw as f32,
                    ph as f32,
                ) {
                    continue;
                }
                stroke_circle(
                    &mut pixmap,
                    px,
                    py,
                    22.0 * scale,
                    1.8 * scale,
                    ColorRgba::rgba(accent.r, accent.g, accent.b, 140),
                );
                stroke_circle(&mut pixmap, px, py, 12.0 * scale, 2.4 * scale, accent);
                fill_circle(&mut pixmap, px, py, 4.5 * scale, accent);
            }
            OverlayPrimitive::Label {
                x, y, text, color, ..
            } => {
                let accent = color
                    .as_deref()
                    .and_then(parse_hex_color)
                    .unwrap_or(Palette::ACCENT_SKY);
                let px = ((*x - ox) as f32) * scale;
                let py = ((*y - oy) as f32) * scale;
                let (est_w, est_h) = floating_label_size(text, scale);
                if !intersects_canvas(px, py, est_w, est_h, pw as f32, ph as f32) {
                    continue;
                }
                draw_floating_label(ctx, &mut pixmap, px, py, text, accent, scale);
            }
            OverlayPrimitive::Line {
                x1,
                y1,
                x2,
                y2,
                color,
                ..
            } => {
                let accent = color
                    .as_deref()
                    .and_then(parse_hex_color)
                    .unwrap_or(Palette::ACCENT_SKY);
                stroke_line(
                    &mut pixmap,
                    ((*x1 - ox) as f32) * scale,
                    ((*y1 - oy) as f32) * scale,
                    ((*x2 - ox) as f32) * scale,
                    ((*y2 - oy) as f32) * scale,
                    2.4 * scale,
                    accent,
                );
            }
            OverlayPrimitive::Clear { .. } => {}
        }
    }

    Some(pixmap)
}

fn intersects_canvas(x: f32, y: f32, w: f32, h: f32, cw: f32, ch: f32) -> bool {
    x + w >= 0.0 && y + h >= 0.0 && x < cw && y < ch
}

fn floating_label_size(text: &str, scale: f32) -> (f32, f32) {
    let clipped = truncate_graphemes(text, 36);
    let est_w = ((clipped.chars().count() as f32 * 8.0) + 18.0).clamp(44.0, 260.0) * scale;
    let h = 22.0 * scale;
    (est_w, h)
}

fn draw_floating_label(
    ctx: &mut RenderContext,
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    text: &str,
    accent: ColorRgba,
    scale: f32,
) {
    let clipped = truncate_graphemes(text, 36);
    let (est_w, h) = floating_label_size(&clipped, scale);
    let rect = Rect::new(
        x.clamp(2.0, (pixmap.width() as f32 - est_w - 2.0).max(2.0)),
        y.clamp(2.0, (pixmap.height() as f32 - h - 2.0).max(2.0)),
        est_w,
        h,
    );
    fill_rounded_rect(pixmap, rect, 6.0 * scale, Palette::SURFACE_BG);
    stroke_rounded_rect(pixmap, rect, 6.0 * scale, 1.2 * scale, accent);
    draw_text_single_line(
        ctx,
        pixmap,
        rect.inset(6.0 * scale, 3.0 * scale),
        &clipped,
        TextStyle::single(
            11.0 * scale,
            Weight::MEDIUM,
            Palette::INK_PRIMARY,
            Align::Left,
        ),
    );
}
