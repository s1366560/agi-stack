//! Native Local Approval Card CPU renderer with bounded PNG preview decoding,
//! scrollable summary viewport, `>= 400 ms` settle progress bar, and physical
//! Allow / Deny hit regions.

use std::io::Cursor;
use std::time::Instant;

use cosmic_text::{Align, Weight};
use tiny_skia::Pixmap;

use crate::i18n::UiStrings;
use crate::render::{
    draw_text_single_line, draw_text_wrapped, fill_circle, fill_rounded_rect, sanitize_scale,
    stroke_rounded_rect, Palette, Rect, RenderContext, TextStyle,
};
use crate::state::{truncate_graphemes, ApprovalState, DecodedPreviewPng};

pub const APPROVAL_LOGICAL_WIDTH: u32 = 420;
pub const APPROVAL_BASE_LOGICAL_HEIGHT: u32 = 240;
pub const APPROVAL_PREVIEW_EXTRA_HEIGHT: u32 = 104;

const MAX_PREVIEW_B64_BYTES: usize = 6 * 1024 * 1024;
const MAX_PREVIEW_PNG_DIM: u32 = 2048;

/// Interactive hit-test target inside the Native Local Approval Card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalHitTarget {
    DragHandle,
    SummaryViewport,
    Approve,
    Deny,
}

/// Physical-pixel interactive hit regions computed alongside Approval rendering.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ApprovalHitRegions {
    pub drag_handle: Rect,
    pub summary_viewport: Rect,
    pub approve_button: Rect,
    pub deny_button: Rect,
}

impl ApprovalHitRegions {
    pub fn hit_test(&self, x: f32, y: f32) -> Option<ApprovalHitTarget> {
        if self.deny_button.contains(x, y) {
            return Some(ApprovalHitTarget::Deny);
        }
        if self.approve_button.contains(x, y) {
            return Some(ApprovalHitTarget::Approve);
        }
        if self.summary_viewport.contains(x, y) {
            return Some(ApprovalHitTarget::SummaryViewport);
        }
        if self.drag_handle.contains(x, y) {
            return Some(ApprovalHitTarget::DragHandle);
        }
        None
    }
}

/// Rendered Approval Card RGBA bitmap plus live gating metadata.
pub struct RenderedApproval {
    pub pixmap: Pixmap,
    pub hits: ApprovalHitRegions,
    pub corner_radius_px: f32,
    pub approve_enabled: bool,
    pub preview_decoded: bool,
    pub logical_width: u32,
    pub logical_height: u32,
}

pub fn render_approval(
    ctx: &mut RenderContext,
    approval: &mut ApprovalState,
    strings: &UiStrings,
    scale_factor: f32,
    now: Instant,
) -> RenderedApproval {
    let s = sanitize_scale(scale_factor);
    let preview = approval.decoded_preview.as_ref();
    let preview_decoded = preview.is_some();

    let logical_w = APPROVAL_LOGICAL_WIDTH;
    let logical_h = if preview_decoded {
        APPROVAL_BASE_LOGICAL_HEIGHT + APPROVAL_PREVIEW_EXTRA_HEIGHT
    } else {
        APPROVAL_BASE_LOGICAL_HEIGHT
    };
    let pw = ((logical_w as f32) * s).round().max(1.0) as u32;
    let ph = ((logical_h as f32) * s).round().max(1.0) as u32;
    let mut pixmap = Pixmap::new(pw, ph).expect("approval pixmap allocation");

    let full = Rect::new(0.0, 0.0, pw as f32, ph as f32);
    let corner_r = 16.0 * s;
    fill_rounded_rect(&mut pixmap, full, corner_r, Palette::SURFACE_BG);
    stroke_rounded_rect(
        &mut pixmap,
        full.inset(1.0 * s, 1.0 * s),
        (corner_r - 1.0 * s).max(1.0),
        1.75 * s,
        Palette::BORDER_AMBER,
    );

    let pad = 14.0 * s;
    let inner_w = pw as f32 - pad * 2.0;

    let header_h = 28.0 * s;
    let drag_handle = Rect::new(pad, pad, inner_w, header_h);
    fill_circle(
        &mut pixmap,
        pad + 8.0 * s,
        pad + header_h * 0.5,
        5.0 * s,
        Palette::ACCENT_AMBER,
    );

    let badge_w = 88.0 * s;
    let badge_rect = Rect::new(pw as f32 - pad - badge_w, pad + 3.0 * s, badge_w, 22.0 * s);
    fill_rounded_rect(&mut pixmap, badge_rect, 8.0 * s, Palette::ACCENT_AMBER_DIM);
    draw_text_single_line(
        ctx,
        &mut pixmap,
        badge_rect.inset(6.0 * s, 3.0 * s),
        &truncate_graphemes(&approval.action_kind, 14),
        TextStyle::single(
            10.5 * s,
            Weight::SEMIBOLD,
            Palette::ACCENT_AMBER,
            Align::Center,
        ),
    );

    draw_text_single_line(
        ctx,
        &mut pixmap,
        Rect::new(
            pad + 20.0 * s,
            pad + 4.0 * s,
            (badge_rect.x - pad - 28.0 * s).max(40.0),
            22.0 * s,
        ),
        &truncate_graphemes(&approval.title, 48),
        TextStyle::single(14.0 * s, Weight::BOLD, Palette::INK_PRIMARY, Align::Left),
    );

    let mut cursor_y = pad + header_h + 8.0 * s;

    if let Some(img) = preview {
        let preview_h = 92.0 * s;
        let preview_rect = Rect::new(pad, cursor_y, inner_w, preview_h);
        fill_rounded_rect(&mut pixmap, preview_rect, 8.0 * s, Palette::SURFACE_INPUT);
        blit_scaled_rgba(
            &mut pixmap,
            preview_rect.inset(2.0 * s, 2.0 * s),
            img.width,
            img.height,
            &img.rgba,
        );
        stroke_rounded_rect(
            &mut pixmap,
            preview_rect,
            8.0 * s,
            1.0 * s,
            Palette::BORDER_SUBTLE,
        );
        cursor_y += preview_h + 10.0 * s;
    }

    let summary_h = 84.0 * s;
    let summary_viewport = Rect::new(pad, cursor_y, inner_w, summary_h);
    fill_rounded_rect(
        &mut pixmap,
        summary_viewport,
        10.0 * s,
        Palette::SURFACE_ELEVATED,
    );
    let scroll = draw_text_wrapped(
        ctx,
        &mut pixmap,
        summary_viewport.inset(10.0 * s, 8.0 * s),
        &approval.summary,
        TextStyle::wrapped(12.0 * s, 17.0 * s, Weight::NORMAL, Palette::INK_PRIMARY),
        approval.scroll_offset * s,
    );
    approval.record_summary_layout(s, scroll);
    cursor_y += summary_h + 8.0 * s;

    let settle_progress = approval.settle_progress(now);
    let approve_enabled = approval.can_approve(now);
    let remaining_secs = approval.remaining_secs(now);

    let hint_text = if approval.requires_scroll && !approval.scroll_reached_bottom {
        strings.approval_scroll_hint
    } else if settle_progress < 1.0 {
        strings.approval_settling
    } else {
        strings.approval_hand_required
    };
    let countdown_w = 42.0 * s;
    draw_text_single_line(
        ctx,
        &mut pixmap,
        Rect::new(
            pad,
            cursor_y,
            (inner_w - countdown_w - 6.0 * s).max(40.0),
            16.0 * s,
        ),
        hint_text,
        TextStyle::single(10.5 * s, Weight::MEDIUM, Palette::ACCENT_AMBER, Align::Left),
    );
    let countdown_color = if remaining_secs <= 5 {
        Palette::ACCENT_RED
    } else {
        Palette::INK_SECONDARY
    };
    draw_text_single_line(
        ctx,
        &mut pixmap,
        Rect::new(
            pw as f32 - pad - countdown_w,
            cursor_y,
            countdown_w,
            16.0 * s,
        ),
        &format!("{remaining_secs}s"),
        TextStyle::single(10.5 * s, Weight::SEMIBOLD, countdown_color, Align::Right),
    );
    cursor_y += 18.0 * s;

    let bar_h = 5.0 * s;
    let bar_track = Rect::new(pad, cursor_y, inner_w, bar_h);
    fill_rounded_rect(
        &mut pixmap,
        bar_track,
        bar_h * 0.5,
        Palette::BUTTON_DISABLED,
    );
    let fill_w = (inner_w * settle_progress).max(if settle_progress > 0.0 { bar_h } else { 0.0 });
    if fill_w > 0.0 {
        let bar_color = if approve_enabled {
            Palette::ACCENT_GREEN
        } else {
            Palette::ACCENT_AMBER
        };
        fill_rounded_rect(
            &mut pixmap,
            Rect::new(pad, cursor_y, fill_w, bar_h),
            bar_h * 0.5,
            bar_color,
        );
    }
    cursor_y += bar_h + 12.0 * s;

    let btn_h = 34.0 * s;
    let gap = 10.0 * s;
    let btn_w = (inner_w - gap) * 0.5;
    let deny_button = Rect::new(pad, cursor_y, btn_w, btn_h);
    let approve_button = Rect::new(pad + btn_w + gap, cursor_y, btn_w, btn_h);

    fill_rounded_rect(&mut pixmap, deny_button, 10.0 * s, Palette::BUTTON_IDLE);
    draw_text_single_line(
        ctx,
        &mut pixmap,
        deny_button.inset(8.0 * s, 7.0 * s),
        strings.approval_deny,
        TextStyle::single(
            12.5 * s,
            Weight::SEMIBOLD,
            Palette::INK_PRIMARY,
            Align::Center,
        ),
    );

    let (allow_bg, allow_fg) = if approve_enabled {
        (Palette::ACCENT_GREEN, Palette::INK_PRIMARY)
    } else {
        (Palette::BUTTON_DISABLED, Palette::INK_MUTED)
    };
    fill_rounded_rect(&mut pixmap, approve_button, 10.0 * s, allow_bg);
    draw_text_single_line(
        ctx,
        &mut pixmap,
        approve_button.inset(8.0 * s, 7.0 * s),
        strings.approval_allow,
        TextStyle::single(12.5 * s, Weight::SEMIBOLD, allow_fg, Align::Center),
    );

    RenderedApproval {
        pixmap,
        hits: ApprovalHitRegions {
            drag_handle,
            summary_viewport,
            approve_button,
            deny_button,
        },
        corner_radius_px: corner_r,
        approve_enabled,
        preview_decoded,
        logical_width: logical_w,
        logical_height: logical_h,
    }
}

pub fn decode_preview_png(raw: &str) -> Option<DecodedPreviewPng> {
    let trimmed = raw.trim();
    let payload = trimmed
        .strip_prefix("data:image/png;base64,")
        .unwrap_or(trimmed);
    if payload.is_empty() || payload.len() > MAX_PREVIEW_B64_BYTES {
        return None;
    }
    let bytes = decode_base64(payload)?;
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let info = reader.info();
    if info.width == 0
        || info.height == 0
        || info.width > MAX_PREVIEW_PNG_DIM
        || info.height > MAX_PREVIEW_PNG_DIM
    {
        return None;
    }
    let buf_size = reader.output_buffer_size()?;
    if buf_size > 16 * 1024 * 1024 {
        return None;
    }
    let mut raw_pixels = vec![0_u8; buf_size];
    let frame = reader.next_frame(&mut raw_pixels).ok()?;
    let slice = &raw_pixels[..frame.buffer_size()];
    let rgba = match frame.color_type {
        png::ColorType::Rgba => slice.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((frame.width * frame.height * 4) as usize);
            for &[r, g, b] in slice.as_chunks::<3>().0 {
                out.extend_from_slice(&[r, g, b, 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity((frame.width * frame.height * 4) as usize);
            for &[v, a] in slice.as_chunks::<2>().0 {
                out.extend_from_slice(&[v, v, v, a]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity((frame.width * frame.height * 4) as usize);
            for &v in slice {
                out.extend_from_slice(&[v, v, v, 255]);
            }
            out
        }
        png::ColorType::Indexed => return None,
    };
    Some(DecodedPreviewPng {
        width: frame.width,
        height: frame.height,
        rgba,
    })
}

fn blit_scaled_rgba(pixmap: &mut Pixmap, dest: Rect, src_w: u32, src_h: u32, src_rgba: &[u8]) {
    if src_w == 0 || src_h == 0 || dest.width < 1.0 || dest.height < 1.0 {
        return;
    }
    let pw = pixmap.width() as usize;
    let ph = pixmap.height() as usize;
    let x0 = dest.x.round().max(0.0) as usize;
    let y0 = dest.y.round().max(0.0) as usize;
    let x1 = (dest.x + dest.width).round().min(pw as f32) as usize;
    let y1 = (dest.y + dest.height).round().min(ph as f32) as usize;
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let dw = (x1 - x0) as f32;
    let dh = (y1 - y0) as f32;
    let dst = pixmap.data_mut();

    for dy in y0..y1 {
        let sy = ((((dy - y0) as f32) / dh) * src_h as f32).min((src_h - 1) as f32) as usize;
        for dx in x0..x1 {
            let sx = ((((dx - x0) as f32) / dw) * src_w as f32).min((src_w - 1) as f32) as usize;
            let si = 4 * (sy * src_w as usize + sx);
            if si + 4 > src_rgba.len() {
                continue;
            }
            let a = u32::from(src_rgba[si + 3]);
            let inv_a = 255 - a;
            let di = 4 * (dy * pw + dx);
            for (d, s) in dst[di..di + 4].iter_mut().zip([
                src_rgba[si],
                src_rgba[si + 1],
                src_rgba[si + 2],
                255,
            ]) {
                *d = ((u32::from(s) * a + u32::from(*d) * inv_a + 127) / 255) as u8;
            }
        }
    }
}

/// Pure-Rust RFC 4648 base64 decoder keeping `apps/opensky-ui` dependency-lean.
fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity((input.len() / 4) * 3);
    let mut quad = [0_u8; 4];
    let mut qlen = 0_usize;
    let mut pad = 0_usize;

    for byte in input.bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        let val = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => {
                if qlen < 2 {
                    return None;
                }
                pad += 1;
                0
            }
            _ => return None,
        };
        if pad > 0 && byte != b'=' {
            return None;
        }
        quad[qlen] = val;
        qlen += 1;
        if qlen == 4 {
            let triple = ((u32::from(quad[0])) << 18)
                | ((u32::from(quad[1])) << 12)
                | ((u32::from(quad[2])) << 6)
                | u32::from(quad[3]);
            out.push(((triple >> 16) & 0xff) as u8);
            if pad < 2 {
                out.push(((triple >> 8) & 0xff) as u8);
            }
            if pad == 0 {
                out.push((triple & 0xff) as u8);
            }
            qlen = 0;
            pad = 0;
        }
    }
    if qlen != 0 {
        return None;
    }
    Some(out)
}
