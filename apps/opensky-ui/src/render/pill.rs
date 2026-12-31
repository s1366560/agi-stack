//! Floating Pill renderer (Active voice strip + 7-bar RMS waveform + `[Mic]` /
//! `[Stop]` / `[Expand]` controls, plus compact Standby Card when disabled).

use agistack_desktop_surface_protocol::{AssistantNoteKind, HudMode};
use cosmic_text::{Align, Weight};
use tiny_skia::Pixmap;

use crate::i18n::UiStrings;
use crate::render::{
    draw_chevron, draw_text_single_line, fill_circle, fill_rounded_rect, sanitize_scale,
    status_dot_color, stroke_circle, stroke_rounded_rect, ColorRgba, Palette, Rect, RenderContext,
    TextStyle,
};
use crate::state::{truncate_graphemes, UiState, MAX_PILL_TRANSCRIPT_GRAPHEMES};

pub const PILL_LOGICAL_WIDTH: u32 = 440;
pub const PILL_ACTIVE_LOGICAL_HEIGHT: u32 = 48;
pub const PILL_STANDBY_LOGICAL_HEIGHT: u32 = 52;

/// Interactive hit-test target inside the Floating Pill or Standby Card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PillHitTarget {
    DragHandle,
    StopSharing,
    StartSharing,
    OpenWorkbench,
    Mic,
    Stop,
    Expand,
    PowerEnable,
    OpenMain,
}

/// Physical-pixel interactive hit regions computed alongside Pill rendering.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PillHitRegions {
    pub drag_handle: Rect,
    pub mic_button: Option<Rect>,
    pub share_button: Option<(Rect, PillHitTarget)>,
    pub stop_button: Option<Rect>,
    pub expand_button: Option<Rect>,
    pub power_enable_button: Option<Rect>,
    pub open_main_button: Option<Rect>,
}

impl PillHitRegions {
    pub fn hit_test(&self, x: f32, y: f32) -> Option<PillHitTarget> {
        if let Some((rect, target)) = self.share_button {
            if rect.contains(x, y) {
                return Some(target);
            }
        }
        if self.stop_button.is_some_and(|r| r.contains(x, y)) {
            return Some(PillHitTarget::Stop);
        }
        if self.mic_button.is_some_and(|r| r.contains(x, y)) {
            return Some(PillHitTarget::Mic);
        }
        if self.expand_button.is_some_and(|r| r.contains(x, y)) {
            return Some(PillHitTarget::Expand);
        }
        if self.power_enable_button.is_some_and(|r| r.contains(x, y)) {
            return Some(PillHitTarget::PowerEnable);
        }
        if self.open_main_button.is_some_and(|r| r.contains(x, y)) {
            return Some(PillHitTarget::OpenMain);
        }
        if self.drag_handle.contains(x, y) {
            return Some(PillHitTarget::DragHandle);
        }
        None
    }
}

/// Rendered Pill RGBA bitmap paired with its DPI-scaled hit regions.
pub struct RenderedPill {
    pub pixmap: Pixmap,
    pub hits: PillHitRegions,
    pub corner_radius_px: f32,
    pub logical_width: u32,
    pub logical_height: u32,
}

/// Resolves the single-line caption displayed on the Active Pill.
///
/// When `pill_transcript_cleared_for_recording` is active, both voice
/// transcripts and assistant notes are suppressed so zero conversational text
/// enters recorded screen frames.
pub fn pill_caption(state: &UiState, strings: &UiStrings) -> (String, ColorRgba) {
    if state.pill_transcript_cleared_for_recording {
        if state.snapshot.voice_muted {
            return (strings.mic_muted.to_owned(), Palette::ACCENT_AMBER);
        }
        return (
            strings
                .status_label(state.snapshot.mode, state.snapshot.enabled)
                .to_owned(),
            Palette::INK_SECONDARY,
        );
    }
    if let Some(line) = state.pill_transcript_display() {
        (line, Palette::INK_PRIMARY)
    } else if state.snapshot.voice_muted {
        (strings.mic_muted.to_owned(), Palette::ACCENT_AMBER)
    } else if let Some(note) = &state.note {
        let color = match note.kind {
            AssistantNoteKind::Trouble => Palette::ACCENT_RED,
            _ => Palette::INK_PRIMARY,
        };
        (
            truncate_graphemes(&note.message, MAX_PILL_TRANSCRIPT_GRAPHEMES),
            color,
        )
    } else {
        (
            strings
                .status_label(state.snapshot.mode, state.snapshot.enabled)
                .to_owned(),
            Palette::INK_SECONDARY,
        )
    }
}

/// Renders either the Active Floating Pill or the Standby Card depending on
/// `state.snapshot.enabled`.
pub fn render_pill(
    ctx: &mut RenderContext,
    state: &UiState,
    strings: &UiStrings,
    scale_factor: f32,
) -> RenderedPill {
    let s = sanitize_scale(scale_factor);
    if !state.snapshot.enabled {
        return render_standby_card(ctx, state, strings, s);
    }

    let logical_w = PILL_LOGICAL_WIDTH;
    let logical_h = PILL_ACTIVE_LOGICAL_HEIGHT;
    let pw = ((logical_w as f32) * s).round().max(1.0) as u32;
    let ph = ((logical_h as f32) * s).round().max(1.0) as u32;
    let mut pixmap = Pixmap::new(pw, ph).expect("pill pixmap allocation");

    let full = Rect::new(0.0, 0.0, pw as f32, ph as f32);
    let corner_r = 22.0 * s;
    fill_rounded_rect(&mut pixmap, full, corner_r, Palette::SURFACE_BG);
    let border_color = match state.snapshot.mode {
        HudMode::Trouble => Palette::ACCENT_RED,
        HudMode::Reviewing => Palette::BORDER_AMBER,
        HudMode::Listening | HudMode::Acting => Palette::ACCENT_GREEN_DIM,
        _ => Palette::BORDER_SUBTLE,
    };
    stroke_rounded_rect(
        &mut pixmap,
        full.inset(0.75 * s, 0.75 * s),
        (corner_r - 0.75 * s).max(1.0),
        1.25 * s,
        border_color,
    );

    let dot_x = 18.0 * s;
    let dot_y = (ph as f32) * 0.5;
    let dot_color = status_dot_color(state.snapshot.mode, true);
    fill_circle(&mut pixmap, dot_x, dot_y, 5.0 * s, dot_color);

    let mut text_left = 32.0 * s;
    if state.snapshot.voice_active {
        let bars = state.rms.bars();
        let bar_w = 2.6 * s;
        let bar_gap = 2.2 * s;
        let max_bar_h = 18.0 * s;
        let bar_color = if state.snapshot.voice_muted || state.rms.is_muted() {
            Palette::ACCENT_AMBER
        } else {
            Palette::ACCENT_GREEN
        };
        for (idx, level) in bars.iter().enumerate() {
            let h = (3.5 * s + level * (max_bar_h - 3.5 * s)).clamp(3.0 * s, max_bar_h);
            let bx = text_left + (idx as f32) * (bar_w + bar_gap);
            let by = dot_y - h * 0.5;
            fill_rounded_rect(
                &mut pixmap,
                Rect::new(bx, by, bar_w, h),
                bar_w * 0.5,
                bar_color,
            );
        }
        text_left += (bars.len() as f32) * (bar_w + bar_gap) + 6.0 * s;
    }

    let btn_h = 28.0 * s;
    let btn_y = ((ph as f32) - btn_h) * 0.5;
    let pad_right = 10.0 * s;
    let gap = 6.0 * s;

    let expand_w = 28.0 * s;
    let stop_w = 50.0 * s;
    let mic_w = 46.0 * s;

    let stop_hot = state.snapshot.voice_active || state.snapshot.mode == HudMode::Acting;
    let expand_rect = Rect::new(pw as f32 - pad_right - expand_w, btn_y, expand_w, btn_h);
    let stop_rect = Rect::new(expand_rect.x - gap - stop_w, btn_y, stop_w, btn_h);
    let mic_rect = Rect::new(stop_rect.x - gap - mic_w, btn_y, mic_w, btn_h);
    let share_button = state.snapshot.sharing.as_deref().map(|sharing| {
        let (caption, color, hit) = match sharing {
            "sharing" => (
                strings.share_stop,
                Palette::ACCENT_GREEN,
                PillHitTarget::StopSharing,
            ),
            "ready" => (
                strings.share_ready,
                Palette::BUTTON_IDLE,
                PillHitTarget::StopSharing,
            ),
            "stopped" => (
                strings.share_resume,
                Palette::BUTTON_IDLE,
                PillHitTarget::StartSharing,
            ),
            _ => (
                strings.share_pending,
                Palette::ACCENT_AMBER,
                PillHitTarget::OpenWorkbench,
            ),
        };
        let width = 137.0 * s;
        let rect = Rect::new(mic_rect.x - gap - width, btn_y, width, btn_h);
        draw_pill_button(
            ctx,
            &mut pixmap,
            rect,
            caption,
            color,
            Palette::INK_PRIMARY,
            s,
        );
        (rect, hit)
    });
    let text_right = share_button.map_or(mic_rect.x, |(rect, _)| rect.x);
    let drag_handle = Rect::new(
        4.0 * s,
        4.0 * s,
        (text_right - 8.0 * s).max(16.0 * s),
        ph as f32 - 8.0 * s,
    );

    let transcript_rect = Rect::new(
        text_left,
        10.0 * s,
        (text_right - text_left - 8.0 * s).max(20.0 * s),
        ph as f32 - 20.0 * s,
    );
    let (caption, caption_color) = pill_caption(state, strings);
    draw_text_single_line(
        ctx,
        &mut pixmap,
        transcript_rect,
        &caption,
        TextStyle::single(13.0 * s, Weight::MEDIUM, caption_color, Align::Left),
    );

    let mic_bg = if state.snapshot.voice_active {
        Palette::ACCENT_GREEN
    } else {
        Palette::BUTTON_IDLE
    };
    draw_pill_button(
        ctx,
        &mut pixmap,
        mic_rect,
        strings.mic_short,
        mic_bg,
        Palette::INK_PRIMARY,
        s,
    );

    let (stop_bg, stop_fg) = if stop_hot {
        (Palette::ACCENT_RED, Palette::INK_PRIMARY)
    } else {
        (Palette::BUTTON_IDLE, Palette::INK_SECONDARY)
    };
    draw_pill_button(
        ctx,
        &mut pixmap,
        stop_rect,
        strings.stop_short,
        stop_bg,
        stop_fg,
        s,
    );

    fill_rounded_rect(&mut pixmap, expand_rect, 10.0 * s, Palette::BUTTON_IDLE);
    draw_chevron(
        &mut pixmap,
        expand_rect.inset(7.0 * s, 9.0 * s),
        state.panel_expanded,
        2.0 * s,
        Palette::INK_PRIMARY,
    );

    RenderedPill {
        pixmap,
        hits: PillHitRegions {
            drag_handle,
            mic_button: Some(mic_rect),
            share_button,
            stop_button: Some(stop_rect),
            expand_button: Some(expand_rect),
            power_enable_button: None,
            open_main_button: None,
        },
        corner_radius_px: corner_r,
        logical_width: logical_w,
        logical_height: logical_h,
    }
}

fn render_standby_card(
    ctx: &mut RenderContext,
    state: &UiState,
    strings: &UiStrings,
    s: f32,
) -> RenderedPill {
    let logical_w = PILL_LOGICAL_WIDTH;
    let logical_h = PILL_STANDBY_LOGICAL_HEIGHT;
    let pw = ((logical_w as f32) * s).round().max(1.0) as u32;
    let ph = ((logical_h as f32) * s).round().max(1.0) as u32;
    let mut pixmap = Pixmap::new(pw, ph).expect("standby pixmap allocation");

    let full = Rect::new(0.0, 0.0, pw as f32, ph as f32);
    let corner_r = 18.0 * s;
    fill_rounded_rect(&mut pixmap, full, corner_r, Palette::SURFACE_BG);
    stroke_rounded_rect(
        &mut pixmap,
        full.inset(0.75 * s, 0.75 * s),
        (corner_r - 0.75 * s).max(1.0),
        1.25 * s,
        Palette::BORDER_SUBTLE,
    );

    let dot_x = 20.0 * s;
    let dot_y = (ph as f32) * 0.5;
    stroke_circle(
        &mut pixmap,
        dot_x,
        dot_y,
        5.0 * s,
        1.8 * s,
        Palette::INK_SECONDARY,
    );

    let btn_h = 30.0 * s;
    let btn_y = ((ph as f32) - btn_h) * 0.5;
    let pad_right = 10.0 * s;
    let gap = 6.0 * s;

    let open_w = 104.0 * s;
    let enable_w = 88.0 * s;
    let open_rect = Rect::new(pw as f32 - pad_right - open_w, btn_y, open_w, btn_h);
    let enable_rect = Rect::new(open_rect.x - gap - enable_w, btn_y, enable_w, btn_h);
    let drag_handle = Rect::new(
        4.0 * s,
        4.0 * s,
        (enable_rect.x - 8.0 * s).max(16.0 * s),
        ph as f32 - 8.0 * s,
    );

    let title_rect = Rect::new(
        34.0 * s,
        11.0 * s,
        (enable_rect.x - 40.0 * s).max(20.0 * s),
        ph as f32 - 22.0 * s,
    );
    let title = state
        .snapshot
        .standby_notice
        .as_deref()
        .filter(|m| !m.trim().is_empty())
        .map(|m| truncate_graphemes(m, 48))
        .unwrap_or_else(|| strings.standby_card_title.to_owned());
    draw_text_single_line(
        ctx,
        &mut pixmap,
        title_rect,
        &title,
        TextStyle::single(
            12.5 * s,
            Weight::MEDIUM,
            Palette::INK_SECONDARY,
            Align::Left,
        ),
    );

    draw_pill_button(
        ctx,
        &mut pixmap,
        enable_rect,
        strings.standby_enable_now,
        Palette::ACCENT_GREEN,
        Palette::INK_PRIMARY,
        s,
    );
    draw_pill_button(
        ctx,
        &mut pixmap,
        open_rect,
        strings.open_main,
        Palette::BUTTON_IDLE,
        Palette::INK_PRIMARY,
        s,
    );

    RenderedPill {
        pixmap,
        hits: PillHitRegions {
            drag_handle,
            mic_button: None,
            share_button: None,
            stop_button: None,
            expand_button: None,
            power_enable_button: Some(enable_rect),
            open_main_button: Some(open_rect),
        },
        corner_radius_px: corner_r,
        logical_width: logical_w,
        logical_height: logical_h,
    }
}

fn draw_pill_button(
    ctx: &mut RenderContext,
    pixmap: &mut Pixmap,
    rect: Rect,
    label: &str,
    bg: ColorRgba,
    fg: ColorRgba,
    scale: f32,
) {
    fill_rounded_rect(pixmap, rect, 10.0 * scale, bg);
    draw_text_single_line(
        ctx,
        pixmap,
        rect.inset(4.0 * scale, 5.0 * scale),
        label,
        TextStyle::single(11.5 * scale, Weight::SEMIBOLD, fg, Align::Center),
    );
}
