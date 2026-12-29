//! Expanded Quick Panel renderer: scrollable recent voice transcript turns
//! (distinguishing dim partial vs. crisp final lines), inline IME input box,
//! explicit Plugin Power Switch, and Workbench / Settings shortcuts.

use agistack_desktop_surface_protocol::{AssistantNoteKind, TranscriptSpeaker};
use cosmic_text::{Align, Weight};
use tiny_skia::Pixmap;

use crate::i18n::UiStrings;
use crate::render::{
    draw_text_single_line, fill_circle, fill_rounded_rect, sanitize_scale, status_dot_color,
    stroke_rounded_rect, ColorRgba, Palette, Rect, RenderContext, TextStyle,
};
use crate::state::{truncate_graphemes, UiState};

pub const PANEL_LOGICAL_WIDTH: u32 = 480;
pub const PANEL_LOGICAL_HEIGHT: u32 = 260;

/// Interactive hit-test targets inside the Expanded Quick Panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelHitTarget {
    DragHandle,
    InputBox,
    Send,
    Mic,
    Stop,
    PowerDisable,
    PowerEnable,
    Workbench,
    Settings,
}

/// Physical-pixel interactive hit regions computed alongside Quick Panel rendering.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PanelHitRegions {
    pub drag_handle: Rect,
    pub input_box: Rect,
    pub send_button: Rect,
    pub mic_button: Rect,
    pub stop_button: Rect,
    pub power_disable_button: Option<Rect>,
    pub power_enable_button: Option<Rect>,
    pub workbench_button: Rect,
    pub settings_button: Rect,
}

impl PanelHitRegions {
    pub fn hit_test(&self, x: f32, y: f32) -> Option<PanelHitTarget> {
        if self.stop_button.contains(x, y) {
            return Some(PanelHitTarget::Stop);
        }
        if self.mic_button.contains(x, y) {
            return Some(PanelHitTarget::Mic);
        }
        if self.power_disable_button.is_some_and(|r| r.contains(x, y)) {
            return Some(PanelHitTarget::PowerDisable);
        }
        if self.power_enable_button.is_some_and(|r| r.contains(x, y)) {
            return Some(PanelHitTarget::PowerEnable);
        }
        if self.send_button.contains(x, y) {
            return Some(PanelHitTarget::Send);
        }
        if self.input_box.contains(x, y) {
            return Some(PanelHitTarget::InputBox);
        }
        if self.workbench_button.contains(x, y) {
            return Some(PanelHitTarget::Workbench);
        }
        if self.settings_button.contains(x, y) {
            return Some(PanelHitTarget::Settings);
        }
        if self.drag_handle.contains(x, y) {
            return Some(PanelHitTarget::DragHandle);
        }
        None
    }
}

/// Rendered Quick Panel RGBA bitmap paired with its DPI-scaled hit regions.
pub struct RenderedPanel {
    pub pixmap: Pixmap,
    pub hits: PanelHitRegions,
    pub corner_radius_px: f32,
    pub logical_width: u32,
    pub logical_height: u32,
}

/// Builds visible transcript and assistant-note rows for the Quick Panel.
///
/// Suppresses all finalized history, partial speech, and assistant notes while
/// `pill_transcript_cleared_for_recording` is active so recording frames never
/// capture private voice transcripts.
pub fn panel_transcript_lines(state: &UiState, strings: &UiStrings) -> Vec<(String, ColorRgba)> {
    if state.pill_transcript_cleared_for_recording {
        return Vec::new();
    }
    let max_rows = 4_usize;
    let mut lines: Vec<(String, ColorRgba)> = Vec::new();
    let history_skip = state.transcript_history.len().saturating_sub(max_rows);
    for turn in state.transcript_history.iter().skip(history_skip) {
        let who = match turn.speaker {
            TranscriptSpeaker::User => strings.speaker_user,
            TranscriptSpeaker::Assistant => strings.speaker_assistant,
        };
        lines.push((
            format!("{who}: {}", truncate_graphemes(&turn.text, 64)),
            Palette::INK_PRIMARY,
        ));
    }
    if let Some(partial) = &state.active_partial {
        let who = match partial.speaker {
            TranscriptSpeaker::User => strings.speaker_user,
            TranscriptSpeaker::Assistant => strings.speaker_assistant,
        };
        if lines.len() >= max_rows {
            lines.remove(0);
        }
        lines.push((
            format!("{who}: {}", truncate_graphemes(&partial.text, 64)),
            Palette::INK_SECONDARY,
        ));
    }
    if let Some(note) = &state.note {
        let color = match note.kind {
            AssistantNoteKind::Trouble => Palette::ACCENT_RED,
            AssistantNoteKind::Action => Palette::ACCENT_SKY,
            AssistantNoteKind::Reply => Palette::ACCENT_GREEN,
        };
        if lines.len() >= max_rows {
            lines.remove(0);
        }
        lines.push((truncate_graphemes(&note.message, 68), color));
    }
    lines
}

pub fn render_panel(
    ctx: &mut RenderContext,
    state: &UiState,
    strings: &UiStrings,
    scale_factor: f32,
) -> RenderedPanel {
    let s = sanitize_scale(scale_factor);
    let logical_w = PANEL_LOGICAL_WIDTH;
    let logical_h = PANEL_LOGICAL_HEIGHT;
    let pw = ((logical_w as f32) * s).round().max(1.0) as u32;
    let ph = ((logical_h as f32) * s).round().max(1.0) as u32;
    let mut pixmap = Pixmap::new(pw, ph).expect("panel pixmap allocation");

    let full = Rect::new(0.0, 0.0, pw as f32, ph as f32);
    let corner_r = 16.0 * s;
    fill_rounded_rect(&mut pixmap, full, corner_r, Palette::SURFACE_BG);
    stroke_rounded_rect(
        &mut pixmap,
        full.inset(0.75 * s, 0.75 * s),
        (corner_r - 0.75 * s).max(1.0),
        1.25 * s,
        Palette::BORDER_SUBTLE,
    );

    let pad = 12.0 * s;
    let inner_w = pw as f32 - pad * 2.0;

    let header_h = 32.0 * s;
    let power_w = 88.0 * s;
    let power_rect = Rect::new(
        pw as f32 - pad - power_w,
        pad + 2.0 * s,
        power_w,
        header_h - 4.0 * s,
    );
    let drag_handle = Rect::new(
        pad,
        pad,
        (power_rect.x - pad - 8.0 * s).max(32.0 * s),
        header_h,
    );

    let dot_color = status_dot_color(state.snapshot.mode, state.snapshot.enabled);
    fill_circle(
        &mut pixmap,
        pad + 8.0 * s,
        pad + header_h * 0.5,
        4.5 * s,
        dot_color,
    );

    let header_status = if state.snapshot.enabled {
        strings.plugin_enabled_status
    } else {
        strings.plugin_disabled_status
    };
    draw_text_single_line(
        ctx,
        &mut pixmap,
        Rect::new(pad + 20.0 * s, pad + 6.0 * s, 180.0 * s, 20.0 * s),
        header_status,
        TextStyle::single(
            12.5 * s,
            Weight::SEMIBOLD,
            Palette::INK_PRIMARY,
            Align::Left,
        ),
    );

    if state.snapshot.window_locked {
        let lock_rect = Rect::new(pad + 204.0 * s, pad + 5.0 * s, 140.0 * s, 22.0 * s);
        fill_rounded_rect(&mut pixmap, lock_rect, 8.0 * s, Palette::ACCENT_SKY_DIM);
        let lock_text = state
            .snapshot
            .locked_window_title
            .as_deref()
            .filter(|t| !t.trim().is_empty())
            .map(|t| truncate_graphemes(t, 20))
            .unwrap_or_else(|| strings.window_locked.to_owned());
        draw_text_single_line(
            ctx,
            &mut pixmap,
            lock_rect.inset(6.0 * s, 3.0 * s),
            &lock_text,
            TextStyle::single(10.5 * s, Weight::MEDIUM, Palette::ACCENT_SKY, Align::Center),
        );
    }

    let (power_label, power_bg, power_disable_button, power_enable_button) =
        if state.snapshot.enabled {
            (
                strings.disable_plugin_short,
                Palette::BUTTON_IDLE,
                Some(power_rect),
                None,
            )
        } else {
            (
                strings.enable_plugin_short,
                Palette::ACCENT_GREEN,
                None,
                Some(power_rect),
            )
        };
    draw_button(ctx, &mut pixmap, power_rect, power_label, power_bg, s);

    let transcript_top = pad + header_h + 8.0 * s;
    let transcript_h = 116.0 * s;
    let transcript_box = Rect::new(pad, transcript_top, inner_w, transcript_h);
    fill_rounded_rect(
        &mut pixmap,
        transcript_box,
        10.0 * s,
        Palette::SURFACE_ELEVATED,
    );

    let mut row_y = transcript_box.y + 8.0 * s;
    let row_h = 20.0 * s;
    let lines = panel_transcript_lines(state, strings);

    if lines.is_empty() {
        draw_text_single_line(
            ctx,
            &mut pixmap,
            Rect::new(
                transcript_box.x + 10.0 * s,
                transcript_box.y + 44.0 * s,
                transcript_box.width - 20.0 * s,
                22.0 * s,
            ),
            strings.empty_transcript_hint,
            TextStyle::single(12.0 * s, Weight::NORMAL, Palette::INK_MUTED, Align::Center),
        );
    } else {
        for (line, color) in lines {
            draw_text_single_line(
                ctx,
                &mut pixmap,
                Rect::new(
                    transcript_box.x + 10.0 * s,
                    row_y,
                    transcript_box.width - 20.0 * s,
                    row_h,
                ),
                &line,
                TextStyle::single(12.0 * s, Weight::NORMAL, color, Align::Left),
            );
            row_y += row_h + 4.0 * s;
        }
    }

    let input_top = transcript_box.y + transcript_box.height + 10.0 * s;
    let input_h = 34.0 * s;
    let send_w = 64.0 * s;
    let gap = 8.0 * s;
    let input_box = Rect::new(pad, input_top, inner_w - send_w - gap, input_h);
    let send_button = Rect::new(
        input_box.x + input_box.width + gap,
        input_top,
        send_w,
        input_h,
    );

    fill_rounded_rect(&mut pixmap, input_box, 10.0 * s, Palette::SURFACE_INPUT);
    let has_preedit = !state.input.preedit().is_empty();
    stroke_rounded_rect(
        &mut pixmap,
        input_box,
        10.0 * s,
        1.0 * s,
        if has_preedit {
            Palette::ACCENT_SKY
        } else {
            Palette::BORDER_SUBTLE
        },
    );

    let (input_display, input_color) = if state.input.is_empty() {
        (strings.input_placeholder.to_owned(), Palette::INK_MUTED)
    } else if has_preedit {
        let display = if state.input.committed().is_empty() {
            format!("[{}]", state.input.preedit())
        } else {
            format!("{}[{}]", state.input.committed(), state.input.preedit())
        };
        (display, Palette::ACCENT_SKY)
    } else {
        (state.input.display_text(), Palette::INK_PRIMARY)
    };
    draw_text_single_line(
        ctx,
        &mut pixmap,
        input_box.inset(10.0 * s, 7.0 * s),
        &input_display,
        TextStyle::single(12.5 * s, Weight::NORMAL, input_color, Align::Left),
    );

    let send_bg = if state.snapshot.enabled && !state.input.is_empty() {
        Palette::ACCENT_SKY
    } else {
        Palette::BUTTON_DISABLED
    };
    draw_button(
        ctx,
        &mut pixmap,
        send_button,
        strings.send_label,
        send_bg,
        s,
    );

    let footer_top = input_top + input_h + 10.0 * s;
    let footer_h = 30.0 * s;
    let mic_button = Rect::new(pad, footer_top, 92.0 * s, footer_h);
    let stop_button = Rect::new(
        mic_button.x + mic_button.width + gap,
        footer_top,
        96.0 * s,
        footer_h,
    );
    let settings_w = 96.0 * s;
    let workbench_w = 92.0 * s;
    let settings_button = Rect::new(
        pw as f32 - pad - settings_w,
        footer_top,
        settings_w,
        footer_h,
    );
    let workbench_button = Rect::new(
        settings_button.x - gap - workbench_w,
        footer_top,
        workbench_w,
        footer_h,
    );

    let (mic_label, mic_bg) = if !state.snapshot.enabled {
        (strings.mic_start, Palette::BUTTON_DISABLED)
    } else if state.snapshot.voice_active {
        (strings.mic_stop, Palette::ACCENT_GREEN)
    } else {
        (strings.mic_start, Palette::BUTTON_IDLE)
    };
    draw_button(ctx, &mut pixmap, mic_button, mic_label, mic_bg, s);
    draw_button(
        ctx,
        &mut pixmap,
        stop_button,
        strings.emergency_stop,
        Palette::ACCENT_RED,
        s,
    );
    draw_button(
        ctx,
        &mut pixmap,
        workbench_button,
        strings.open_workbench,
        Palette::BUTTON_IDLE,
        s,
    );
    draw_button(
        ctx,
        &mut pixmap,
        settings_button,
        strings.open_settings,
        Palette::BUTTON_IDLE,
        s,
    );

    RenderedPanel {
        pixmap,
        hits: PanelHitRegions {
            drag_handle,
            input_box,
            send_button,
            mic_button,
            stop_button,
            power_disable_button,
            power_enable_button,
            workbench_button,
            settings_button,
        },
        corner_radius_px: corner_r,
        logical_width: logical_w,
        logical_height: logical_h,
    }
}

fn draw_button(
    ctx: &mut RenderContext,
    pixmap: &mut Pixmap,
    rect: Rect,
    label: &str,
    bg: ColorRgba,
    scale: f32,
) {
    fill_rounded_rect(pixmap, rect, 8.0 * scale, bg);
    draw_text_single_line(
        ctx,
        pixmap,
        rect.inset(6.0 * scale, 5.0 * scale),
        label,
        TextStyle::single(
            11.0 * scale,
            Weight::SEMIBOLD,
            Palette::INK_PRIMARY,
            Align::Center,
        ),
    );
}
