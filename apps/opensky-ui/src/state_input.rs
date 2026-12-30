//! Bounded input/transcript/RMS/overlay/approval state sub-structures used by
//! [`crate::state::UiState`].

use std::time::{Duration, Instant};

use agistack_desktop_surface_protocol::{
    AssistantNoteKind, ConsentInputProvenance, DisplayRect, OverlayPrimitive, TranscriptSpeaker,
    UiToHostMessage,
};
use unicode_segmentation::UnicodeSegmentation;

/// Maximum extended grapheme clusters shown in the single-line Pill subtitle.
pub const MAX_PILL_TRANSCRIPT_GRAPHEMES: usize = 96;

/// Maximum finalized turns retained in the expandable Quick Panel ring buffer.
pub const MAX_HISTORY_TURNS: usize = 32;

/// Number of vertical bars rendered in the live voice RMS waveform.
pub const RMS_BAR_COUNT: usize = 7;

/// Minimum local display settle time before an Approval Card enables Allow.
pub const MIN_APPROVAL_SETTLE_MS: u64 = 400;

/// Maximum retained overlay primitives per update batch.
const MAX_OVERLAY_PRIMITIVES: usize = 256;

/// Truncates `text` to at most `max_clusters` extended Unicode grapheme
/// clusters, appending `"..."` when truncated. Never slices mid-codepoint or
/// mid-grapheme.
pub fn truncate_graphemes(text: &str, max_clusters: usize) -> String {
    let total = text.graphemes(true).count();
    if total <= max_clusters {
        return text.to_owned();
    }
    if max_clusters == 0 {
        return String::new();
    }
    if max_clusters <= 3 {
        return ".".repeat(max_clusters);
    }
    let keep = max_clusters - 3;
    let mut out = String::with_capacity(text.len().min(max_clusters * 4));
    for g in text.graphemes(true).take(keep) {
        out.push_str(g);
    }
    out.push_str("...");
    out
}

/// One voice or assistant turn displayed in the Pill strip or Quick Panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptTurn {
    pub seq: u64,
    pub speaker: TranscriptSpeaker,
    pub text: String,
    pub is_final: bool,
}

/// Concise status/reply/trouble toast displayed inside the Quick Panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssistantNote {
    pub kind: AssistantNoteKind,
    pub code: Option<String>,
    pub message: String,
    pub needs_hand: bool,
}

/// Seven-bar voice RMS waveform smoother (`0.0..=1.0`).
#[derive(Debug, Clone, PartialEq)]
pub struct RmsSmoother {
    bars: [f32; RMS_BAR_COUNT],
    muted: bool,
    step: u64,
}

impl Default for RmsSmoother {
    fn default() -> Self {
        Self::new()
    }
}

impl RmsSmoother {
    pub const fn new() -> Self {
        Self {
            bars: [0.0; RMS_BAR_COUNT],
            muted: false,
            step: 0,
        }
    }

    pub fn bars(&self) -> &[f32; RMS_BAR_COUNT] {
        &self.bars
    }

    pub fn is_muted(&self) -> bool {
        self.muted
    }

    pub fn push_sample(&mut self, rms: f32, muted: bool) {
        self.muted = muted;
        self.step = self.step.wrapping_add(1);
        let level = if muted || !rms.is_finite() {
            0.0
        } else {
            rms.clamp(0.0, 1.0)
        };
        const ENVELOPE: [f32; RMS_BAR_COUNT] = [0.45, 0.72, 0.92, 1.0, 0.92, 0.72, 0.45];
        for (idx, bar) in self.bars.iter_mut().enumerate() {
            let phase = ((self.step as usize + idx * 2) % 6) as f32 / 6.0;
            let ripple = 0.80 + 0.20 * (phase * std::f32::consts::TAU).sin().abs();
            let target = if level == 0.0 {
                0.0
            } else {
                (level * ENVELOPE[idx] * ripple).clamp(0.08, 1.0)
            };
            let alpha = if target >= *bar { 0.55 } else { 0.30 };
            let next = *bar + (target - *bar) * alpha;
            *bar = if next < 0.01 {
                0.0
            } else {
                next.clamp(0.0, 1.0)
            };
        }
    }

    pub fn reset(&mut self) {
        self.bars = [0.0; RMS_BAR_COUNT];
        self.muted = false;
        self.step = 0;
    }
}

/// Grapheme- and UTF-8-safe inline IME composition and command input buffer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImeInputBuffer {
    committed: String,
    preedit: String,
    cursor_byte: usize,
    history: Vec<String>,
    history_cursor: Option<usize>,
    history_draft: String,
}

impl ImeInputBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub fn committed(&self) -> &str {
        &self.committed
    }

    pub fn preedit(&self) -> &str {
        &self.preedit
    }

    #[cfg(test)]
    pub fn cursor_byte(&self) -> usize {
        self.clamped_cursor()
    }

    pub fn is_empty(&self) -> bool {
        self.committed.is_empty() && self.preedit.is_empty()
    }

    #[cfg(any(target_os = "macos", test))]
    pub fn display_text(&self) -> String {
        if self.preedit.is_empty() {
            return self.committed.clone();
        }
        let split = self.clamped_cursor();
        let mut out = String::with_capacity(self.committed.len() + self.preedit.len());
        out.push_str(&self.committed[..split]);
        out.push_str(&self.preedit);
        out.push_str(&self.committed[split..]);
        out
    }

    /// Formats the active buffer for inline Quick Panel rendering, bracketing
    /// active IME preedit at the exact cursor split or inserting a subtle caret
    /// when the cursor is positioned inside committed text.
    pub fn display_for_panel(&self) -> String {
        let split = self.clamped_cursor();
        if !self.preedit.is_empty() {
            let mut out = String::with_capacity(self.committed.len() + self.preedit.len() + 2);
            out.push_str(&self.committed[..split]);
            out.push('[');
            out.push_str(&self.preedit);
            out.push(']');
            out.push_str(&self.committed[split..]);
            return out;
        }
        if split < self.committed.len() {
            let mut out = String::with_capacity(self.committed.len() + 1);
            out.push_str(&self.committed[..split]);
            out.push('|');
            out.push_str(&self.committed[split..]);
            return out;
        }
        self.committed.clone()
    }

    pub fn set_preedit(&mut self, text: &str) {
        self.preedit.clear();
        self.preedit.push_str(text);
    }

    pub fn cancel_preedit(&mut self) {
        self.preedit.clear();
    }

    pub fn commit_text(&mut self, text: &str) {
        self.preedit.clear();
        self.history_cursor = None;
        let split = self.clamped_cursor();
        self.committed.insert_str(split, text);
        self.cursor_byte = split + text.len();
    }

    /// Inserts pasted text at the cursor, flattening line breaks into single spaces
    /// so single-line prompt submission stays clean.
    pub fn paste_text(&mut self, text: &str) {
        let normalized = text.replace("\r\n", " ").replace(['\r', '\n'], " ");
        if !normalized.is_empty() {
            self.commit_text(&normalized);
        }
    }

    pub fn move_left(&mut self) {
        if !self.preedit.is_empty() {
            return;
        }
        let split = self.clamped_cursor();
        if split == 0 {
            return;
        }
        self.cursor_byte = self.committed[..split]
            .grapheme_indices(true)
            .next_back()
            .map(|(idx, _)| idx)
            .unwrap_or(0);
    }

    pub fn move_right(&mut self) {
        if !self.preedit.is_empty() {
            return;
        }
        let split = self.clamped_cursor();
        if split >= self.committed.len() {
            return;
        }
        let step = self.committed[split..]
            .graphemes(true)
            .next()
            .map_or(0, str::len);
        self.cursor_byte = (split + step).min(self.committed.len());
    }

    pub fn move_home(&mut self) {
        if self.preedit.is_empty() {
            self.cursor_byte = 0;
        }
    }

    pub fn move_end(&mut self) {
        if self.preedit.is_empty() {
            self.cursor_byte = self.committed.len();
        }
    }

    pub fn backspace(&mut self) {
        if !self.preedit.is_empty() {
            if let Some((start, _)) = self.preedit.grapheme_indices(true).next_back() {
                self.preedit.truncate(start);
            } else {
                self.preedit.clear();
            }
            return;
        }
        self.history_cursor = None;
        let split = self.clamped_cursor();
        if split == 0 {
            return;
        }
        let prev = self.committed[..split]
            .grapheme_indices(true)
            .next_back()
            .map(|(idx, _)| idx)
            .unwrap_or(0);
        self.committed.drain(prev..split);
        self.cursor_byte = prev;
    }

    pub fn delete_forward(&mut self) {
        if !self.preedit.is_empty() {
            return;
        }
        self.history_cursor = None;
        let split = self.clamped_cursor();
        if split >= self.committed.len() {
            return;
        }
        let step = self.committed[split..]
            .graphemes(true)
            .next()
            .map_or(0, str::len);
        if step > 0 {
            self.committed.drain(split..split + step);
        }
    }

    pub fn history_prev(&mut self) {
        if !self.preedit.is_empty() || self.history.is_empty() {
            return;
        }
        let next_idx = match self.history_cursor {
            None => {
                self.history_draft = self.committed.clone();
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(idx) => idx - 1,
        };
        self.history_cursor = Some(next_idx);
        self.committed = self.history[next_idx].clone();
        self.cursor_byte = self.committed.len();
    }

    pub fn history_next(&mut self) {
        if !self.preedit.is_empty() {
            return;
        }
        let Some(idx) = self.history_cursor else {
            return;
        };
        if idx + 1 < self.history.len() {
            let next_idx = idx + 1;
            self.history_cursor = Some(next_idx);
            self.committed = self.history[next_idx].clone();
        } else {
            self.history_cursor = None;
            self.committed = std::mem::take(&mut self.history_draft);
        }
        self.cursor_byte = self.committed.len();
    }

    pub fn take_submission(&mut self) -> Option<String> {
        if !self.preedit.is_empty() {
            let pending = std::mem::take(&mut self.preedit);
            self.commit_text(&pending);
        }
        let trimmed = self.committed.trim().to_owned();
        self.clear();
        if trimmed.is_empty() {
            None
        } else {
            if self.history.last().map(String::as_str) != Some(trimmed.as_str()) {
                if self.history.len() >= MAX_HISTORY_TURNS {
                    self.history.remove(0);
                }
                self.history.push(trimmed.clone());
            }
            Some(trimmed)
        }
    }

    pub fn clear(&mut self) {
        self.committed.clear();
        self.preedit.clear();
        self.cursor_byte = 0;
        self.history_cursor = None;
        self.history_draft.clear();
    }

    pub fn clear_history(&mut self) {
        self.history.clear();
        self.history_cursor = None;
        self.history_draft.clear();
    }

    fn clamped_cursor(&self) -> usize {
        let mut idx = self.cursor_byte.min(self.committed.len());
        while idx > 0 && !self.committed.is_char_boundary(idx) {
            idx -= 1;
        }
        idx
    }
}

/// Active click-through overlay display geometry and timed primitive batch.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OverlayState {
    pub display_bounds: Vec<DisplayRect>,
    primitives: Vec<OverlayPrimitive>,
    expires_at: Vec<Option<Instant>>,
}

impl OverlayState {
    pub fn primitives(&self) -> &[OverlayPrimitive] {
        &self.primitives
    }

    pub fn len(&self) -> usize {
        self.primitives.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.primitives.is_empty()
    }

    pub fn apply_update(
        &mut self,
        display_bounds: Vec<DisplayRect>,
        primitives: Vec<OverlayPrimitive>,
        now: Instant,
    ) {
        if !display_bounds.is_empty() {
            self.display_bounds = display_bounds;
        }
        for primitive in primitives {
            match primitive {
                OverlayPrimitive::Clear { id: None } => self.clear(),
                OverlayPrimitive::Clear { id: Some(target) } => self.remove_by_id(&target),
                other => {
                    if let Some(id) = primitive_id(&other).map(str::to_owned) {
                        self.remove_by_id(&id);
                    }
                    let expires =
                        primitive_duration_ms(&other).map(|ms| now + Duration::from_millis(ms));
                    if self.primitives.len() >= MAX_OVERLAY_PRIMITIVES {
                        self.primitives.remove(0);
                        self.expires_at.remove(0);
                    }
                    self.primitives.push(other);
                    self.expires_at.push(expires);
                }
            }
        }
    }

    /// Removes any timed primitives whose `duration_ms` deadline has elapsed.
    /// Returns `true` when at least one primitive was pruned.
    pub fn prune_expired(&mut self, now: Instant) -> bool {
        let mut removed = false;
        let mut idx = 0;
        while idx < self.primitives.len() {
            if self.expires_at[idx].is_some_and(|deadline| now >= deadline) {
                self.primitives.remove(idx);
                self.expires_at.remove(idx);
                removed = true;
            } else {
                idx += 1;
            }
        }
        removed
    }

    pub fn clear(&mut self) {
        self.primitives.clear();
        self.expires_at.clear();
    }

    fn remove_by_id(&mut self, target: &str) {
        let mut idx = 0;
        while idx < self.primitives.len() {
            if primitive_id(&self.primitives[idx]) == Some(target) {
                self.primitives.remove(idx);
                self.expires_at.remove(idx);
            } else {
                idx += 1;
            }
        }
    }
}

fn primitive_id(primitive: &OverlayPrimitive) -> Option<&str> {
    match primitive {
        OverlayPrimitive::Badges { id, .. }
        | OverlayPrimitive::Box { id, .. }
        | OverlayPrimitive::Pointer { id, .. }
        | OverlayPrimitive::Tap { id, .. }
        | OverlayPrimitive::Label { id, .. }
        | OverlayPrimitive::Line { id, .. }
        | OverlayPrimitive::Clear { id } => id.as_deref(),
    }
}

fn primitive_duration_ms(primitive: &OverlayPrimitive) -> Option<u64> {
    match primitive {
        OverlayPrimitive::Badges { duration_ms, .. }
        | OverlayPrimitive::Box { duration_ms, .. }
        | OverlayPrimitive::Pointer { duration_ms, .. }
        | OverlayPrimitive::Tap { duration_ms, .. }
        | OverlayPrimitive::Label { duration_ms, .. }
        | OverlayPrimitive::Line { duration_ms, .. } => *duration_ms,
        OverlayPrimitive::Clear { .. } => None,
    }
}

/// Decoded straight-RGBA preview thumbnail cached once on `ConsentPromptOpen`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedPreviewPng {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Open Native Local Approval Card state enforcing `>= 400 ms` local settle
/// time and optional scroll-to-bottom confirmation gate.
#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalState {
    pub request_id: String,
    pub generation: u64,
    pub title: String,
    pub summary: String,
    pub action_kind: String,
    pub decoded_preview: Option<DecodedPreviewPng>,
    pub requires_scroll: bool,
    pub timeout_ms: u64,
    pub opened_at: Instant,
    pub scroll_offset: f32,
    pub scroll_layout: Option<(f32, f32)>,
    pub scroll_reached_bottom: bool,
    pub min_settle_ms: u64,
    pub settle_completed_rendered: bool,
    pub last_rendered_remaining_secs: Option<u64>,
}

impl ApprovalState {
    pub fn elapsed_ms(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.opened_at).as_millis() as u64
    }

    pub fn remaining_secs(&self, now: Instant) -> u64 {
        self.timeout_ms
            .saturating_sub(self.elapsed_ms(now))
            .div_ceil(1000)
    }

    pub fn settle_progress(&self, now: Instant) -> f32 {
        if self.min_settle_ms == 0 {
            return 1.0;
        }
        (self.elapsed_ms(now) as f32 / self.min_settle_ms as f32).clamp(0.0, 1.0)
    }

    pub fn needs_settle_repaint(&self, now: Instant) -> bool {
        self.settle_progress(now) < 1.0
            || !self.settle_completed_rendered
            || self.last_rendered_remaining_secs != Some(self.remaining_secs(now))
    }

    pub fn mark_rendered(&mut self, now: Instant) {
        if self.settle_progress(now) >= 1.0 {
            self.settle_completed_rendered = true;
        }
        self.last_rendered_remaining_secs = Some(self.remaining_secs(now));
    }

    pub fn can_approve(&self, now: Instant) -> bool {
        let elapsed = self.elapsed_ms(now);
        elapsed < self.timeout_ms
            && elapsed >= self.min_settle_ms
            && (!self.requires_scroll || self.scroll_reached_bottom)
    }

    pub fn apply_scroll(&mut self, delta_y: f32) {
        if let Some((scale, max_px)) = self.scroll_layout {
            if delta_y.is_finite() {
                self.scroll_offset = (self.scroll_offset + delta_y).clamp(0.0, max_px / scale);
            }
        }
    }

    // Only a rendered viewport can attest that the end was visible. Preserve review
    // while scrolling back up, but recheck if scaling or wrapping changed.
    pub fn record_summary_layout(&mut self, scale: f32, scroll: Option<(f32, f32)>) {
        let layout = scroll.map(|(_, max_px)| (scale, max_px));
        if self.scroll_layout != layout {
            // Font fallback and explicit line breaks can overflow even when
            // the caller expected a short summary.
            self.requires_scroll |= layout.is_some_and(|(_, max_px)| max_px > 0.0);
            self.scroll_reached_bottom = !self.requires_scroll;
            self.scroll_layout = layout;
        }
        if let Some((offset_px, max_px)) = scroll {
            self.scroll_offset = offset_px / scale;
            self.scroll_reached_bottom |= offset_px.round() >= max_px;
        }
    }

    pub fn build_verdict(
        &self,
        approved: bool,
        reason: Option<String>,
        input_provenance: ConsentInputProvenance,
        now: Instant,
    ) -> Option<UiToHostMessage> {
        // A stale key event or hit map cannot approve a newly opened card.
        if approved && (!self.settle_completed_rendered || !self.can_approve(now)) {
            return None;
        }
        Some(UiToHostMessage::ConsentVerdict {
            request_id: self.request_id.clone(),
            approved,
            reason,
            elapsed_ms: self.elapsed_ms(now),
            scroll_reached_bottom: !self.requires_scroll || self.scroll_reached_bottom,
            input_provenance,
        })
    }
}
