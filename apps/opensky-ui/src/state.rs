//! Core UI state machine coordinating lifecycle snapshots, voice transcripts,
//! Standby cleanup invariants, and surface dirty tracking.

use std::collections::VecDeque;
use std::time::Instant;

use agistack_desktop_surface_protocol::{
    BootstrapConfig, HostToUiMessage, HudMode, LifecycleSnapshot, ShutdownReason, SurfaceCommand,
    UiSurfaceCapabilities, MAX_TRANSCRIPT_CHARS,
};

use crate::render::approval::decode_preview_png;
pub use crate::state_input::{
    truncate_graphemes, ApprovalState, AssistantNote, DecodedPreviewPng, ImeInputBuffer,
    OverlayState, RmsSmoother, TranscriptTurn, MAX_HISTORY_TURNS, MAX_PILL_TRANSCRIPT_GRAPHEMES,
    MIN_APPROVAL_SETTLE_MS,
};

// Each queued prompt may contain a full IPC frame of encoded preview data.
// Limit retained frames and decode only the prompt actually being shown.
const MAX_WAITING_PROMPTS: usize = 8;

/// Tracks which rendered surfaces require a repaint after state changes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SurfaceDirtyFlags {
    pub pill: bool,
    pub panel: bool,
    pub overlay: bool,
    pub approval: bool,
    pub tray: bool,
}

impl SurfaceDirtyFlags {
    pub fn mark_all(&mut self) {
        self.pill = true;
        self.panel = true;
        self.overlay = true;
        self.approval = true;
        self.tray = true;
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Immediate side-effect required by the runtime after applying a Host frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostMessageEffect {
    None,
    ClearHudForRecording { seq: u64 },
    ConsentUnavailable { request_id: String },
    Shutdown(ShutdownReason),
}

/// Complete authoritative client-side state for `agistack-opensky-ui`.
#[derive(Debug, Clone)]
pub struct UiState {
    pub snapshot: LifecycleSnapshot,
    pub host_pid: Option<u32>,
    pub epoch: u64,
    pub approval_supported: bool,
    pub pill_visible: bool,
    pub panel_expanded: bool,
    pub escape_stop_armed: bool,
    pub tray_status_override: Option<String>,
    pub tray_tooltip_override: Option<String>,
    pub bound_hotkey: Option<(Option<String>, String)>,
    pub active_partial: Option<TranscriptTurn>,
    pub transcript_history: VecDeque<TranscriptTurn>,
    pub pill_transcript_cleared_for_recording: bool,
    pub rms: RmsSmoother,
    pub note: Option<AssistantNote>,
    pub overlay: OverlayState,
    pub approval: Option<ApprovalState>,
    waiting_prompts: VecDeque<(ApprovalState, Option<String>)>,
    pub input: ImeInputBuffer,
    pub dirty: SurfaceDirtyFlags,
}

impl UiState {
    pub fn from_bootstrap(bootstrap: &BootstrapConfig) -> Self {
        let mode = if bootstrap.initial_enabled {
            HudMode::Idle
        } else {
            HudMode::Standby
        };
        let snapshot = LifecycleSnapshot {
            plugin_id: bootstrap.plugin_id.clone(),
            installed: true,
            enabled: bootstrap.initial_enabled,
            generation: None,
            mode,
            voice_active: false,
            voice_muted: false,
            sharing: None,
            realtime_available: false,
            model_available: false,
            window_locked: false,
            locked_window_title: None,
            hotkey: None,
            locale: bootstrap.locale.clone(),
            show_overlay_marks: true,
            patch_revision: None,
            standby_notice: None,
        };
        let mut dirty = SurfaceDirtyFlags::default();
        dirty.mark_all();
        Self {
            snapshot,
            host_pid: None,
            epoch: 0,
            approval_supported: true,
            pill_visible: bootstrap.initial_enabled,
            panel_expanded: false,
            escape_stop_armed: false,
            tray_status_override: None,
            tray_tooltip_override: None,
            bound_hotkey: None,
            active_partial: None,
            transcript_history: VecDeque::with_capacity(MAX_HISTORY_TURNS),
            pill_transcript_cleared_for_recording: false,
            rms: RmsSmoother::new(),
            note: None,
            overlay: OverlayState::default(),
            approval: None,
            waiting_prompts: VecDeque::new(),
            input: ImeInputBuffer::new(),
            dirty,
        }
    }

    /// Synchronizes surface capabilities advertised by the active backend.
    pub fn set_capabilities(&mut self, capabilities: &UiSurfaceCapabilities) {
        self.approval_supported = capabilities.approval;
    }

    /// Advances time-driven state transitions (expiring `duration_ms` overlay
    /// primitives and scheduling approval settle repaints through the final
    /// post-settle enabled frame).
    pub fn advance_timers(&mut self, now: Instant) {
        if self.overlay.prune_expired(now) {
            self.dirty.overlay = true;
        }
        if self
            .approval
            .as_ref()
            .is_some_and(|a| a.elapsed_ms(now) >= a.timeout_ms)
        {
            self.approval = None;
            self.dirty.approval = true;
        }
        self.show_next_prompt(now);
        if let Some(approval) = &self.approval {
            if approval.needs_settle_repaint(now) {
                self.dirty.approval = true;
            }
        }
    }

    fn show_next_prompt(&mut self, now: Instant) {
        while self.approval.is_none() {
            let Some((mut prompt, preview)) = self.waiting_prompts.pop_front() else {
                break;
            };
            // Queueing consumes the original timeout, but never the review delay.
            prompt.timeout_ms = prompt.timeout_ms.saturating_sub(prompt.elapsed_ms(now));
            if prompt.timeout_ms == 0 {
                continue;
            }
            prompt.opened_at = now;
            prompt.decoded_preview = preview.as_deref().and_then(decode_preview_png);
            self.approval = Some(prompt);
            self.dirty.approval = true;
            self.dirty.pill = true;
            self.dirty.tray = true;
        }
    }

    /// Returns the live transcript line formatted for the compact Pill strip
    /// (`<= 96` grapheme clusters with `"..."` overflow), or `None` when in
    /// Standby or cleared for recording.
    pub fn pill_transcript_display(&self) -> Option<String> {
        if !self.snapshot.enabled || self.pill_transcript_cleared_for_recording {
            return None;
        }
        let raw = self
            .active_partial
            .as_ref()
            .map(|t| t.text.as_str())
            .or_else(|| self.transcript_history.back().map(|t| t.text.as_str()))?;
        if raw.trim().is_empty() {
            return None;
        }
        Some(truncate_graphemes(raw, MAX_PILL_TRANSCRIPT_GRAPHEMES))
    }

    /// Applies an authoritative Host message and returns any immediate runtime
    /// effect (`ClearHudForRecording`, `ConsentUnavailable`, or `Shutdown`).
    pub fn apply_host_message(&mut self, msg: HostToUiMessage, now: Instant) -> HostMessageEffect {
        match msg {
            HostToUiMessage::Welcome {
                host_pid,
                epoch,
                snapshot,
            } => {
                self.host_pid = Some(host_pid);
                self.epoch = epoch;
                self.apply_snapshot(snapshot);
                HostMessageEffect::None
            }
            HostToUiMessage::LifecycleSnapshot(snapshot) => {
                self.apply_snapshot(snapshot);
                HostMessageEffect::None
            }
            HostToUiMessage::VoiceTranscriptUpdate {
                generation: _,
                seq,
                speaker,
                text,
                is_final,
                clear,
            } => {
                if !self.snapshot.enabled {
                    return HostMessageEffect::None;
                }
                if clear {
                    self.active_partial = None;
                    self.pill_transcript_cleared_for_recording = true;
                    self.dirty.pill = true;
                    self.dirty.panel = true;
                    return HostMessageEffect::None;
                }
                let bounded = truncate_graphemes(&text, MAX_TRANSCRIPT_CHARS);
                if !bounded.trim().is_empty() {
                    self.pill_transcript_cleared_for_recording = false;
                }
                let turn = TranscriptTurn {
                    seq,
                    speaker,
                    text: bounded,
                    is_final,
                };
                if is_final {
                    if self
                        .active_partial
                        .as_ref()
                        .is_some_and(|p| p.speaker == speaker)
                    {
                        self.active_partial = None;
                    }
                    if !turn.text.trim().is_empty() {
                        if self.transcript_history.len() >= MAX_HISTORY_TURNS {
                            self.transcript_history.pop_front();
                        }
                        self.transcript_history.push_back(turn);
                    }
                } else {
                    self.active_partial = Some(turn);
                }
                self.dirty.pill = true;
                self.dirty.panel = true;
                HostMessageEffect::None
            }
            HostToUiMessage::VoiceLevelUpdate {
                generation: _,
                rms,
                muted,
            } => {
                if !self.snapshot.enabled {
                    return HostMessageEffect::None;
                }
                self.rms.push_sample(rms, muted);
                self.dirty.pill = true;
                HostMessageEffect::None
            }
            HostToUiMessage::AssistantNoteUpdate {
                generation: _,
                kind,
                code,
                message,
                needs_hand,
            } => {
                if !self.snapshot.enabled && code.as_deref() != Some("toggle_rejected") {
                    return HostMessageEffect::None;
                }
                self.note = Some(AssistantNote {
                    kind,
                    code,
                    message: truncate_graphemes(&message, MAX_TRANSCRIPT_CHARS),
                    needs_hand,
                });
                self.dirty.pill = true;
                self.dirty.panel = true;
                HostMessageEffect::None
            }
            HostToUiMessage::OverlayUpdate {
                generation: _,
                display_bounds,
                primitives,
            } => {
                if !self.snapshot.enabled {
                    return HostMessageEffect::None;
                }
                self.overlay.apply_update(display_bounds, primitives, now);
                self.dirty.overlay = true;
                HostMessageEffect::None
            }
            HostToUiMessage::ConsentPromptOpen {
                request_id,
                generation,
                title,
                summary,
                action_kind,
                preview_png_base64,
                requires_scroll,
                timeout_ms,
            } => {
                if !self.snapshot.enabled {
                    return HostMessageEffect::None;
                }
                if !self.approval_supported {
                    return HostMessageEffect::ConsentUnavailable { request_id };
                }
                if self
                    .approval
                    .as_ref()
                    .is_some_and(|a| a.request_id == request_id)
                    || self
                        .waiting_prompts
                        .iter()
                        .any(|(a, _)| a.request_id == request_id)
                {
                    return HostMessageEffect::None;
                }
                self.waiting_prompts
                    .retain(|(a, _)| a.elapsed_ms(now) < a.timeout_ms);
                if self.waiting_prompts.len() >= MAX_WAITING_PROMPTS {
                    return HostMessageEffect::ConsentUnavailable { request_id };
                }
                let prompt = ApprovalState {
                    request_id,
                    generation,
                    title,
                    summary,
                    action_kind,
                    decoded_preview: None,
                    requires_scroll,
                    timeout_ms,
                    opened_at: now,
                    scroll_offset: 0.0,
                    scroll_layout: None,
                    scroll_reached_bottom: !requires_scroll,
                    min_settle_ms: MIN_APPROVAL_SETTLE_MS,
                    settle_completed_rendered: false,
                    last_rendered_remaining_secs: None,
                };
                self.waiting_prompts.push_back((prompt, preview_png_base64));
                self.show_next_prompt(now);
                HostMessageEffect::None
            }
            HostToUiMessage::ConsentPromptClose {
                request_id,
                reason: _,
            } => {
                self.waiting_prompts
                    .retain(|(a, _)| a.request_id != request_id);
                if self
                    .approval
                    .as_ref()
                    .is_some_and(|a| a.request_id == request_id)
                {
                    self.approval = None;
                    self.dirty.approval = true;
                    self.dirty.pill = true;
                    self.dirty.tray = true;
                }
                HostMessageEffect::None
            }
            HostToUiMessage::SurfaceCommand(cmd) => {
                self.apply_surface_command(cmd);
                HostMessageEffect::None
            }
            HostToUiMessage::HudClearForRecordingRequest { seq } => {
                self.active_partial = None;
                self.pill_transcript_cleared_for_recording = true;
                self.panel_expanded = false;
                self.dirty.pill = true;
                self.dirty.panel = true;
                HostMessageEffect::ClearHudForRecording { seq }
            }
            HostToUiMessage::Shutdown { reason } => HostMessageEffect::Shutdown(reason),
        }
    }

    pub fn toggle_pill_visibility(&mut self) {
        let sharing = self.snapshot.sharing.as_deref() == Some("sharing");
        self.pill_visible = sharing || !self.pill_visible;
        if sharing || !self.pill_visible {
            self.panel_expanded = false;
        }
        self.dirty.pill = true;
        self.dirty.panel = true;
    }

    pub fn toggle_panel_expanded(&mut self) {
        if !self.snapshot.enabled {
            self.panel_expanded = false;
            return;
        }
        self.pill_visible = true;
        self.panel_expanded = !self.panel_expanded;
        self.dirty.pill = true;
        self.dirty.panel = true;
    }

    fn apply_snapshot(&mut self, snapshot: LifecycleSnapshot) {
        let was_enabled = self.snapshot.enabled;
        let now_enabled = snapshot.enabled;
        self.snapshot = snapshot;
        if !now_enabled {
            self.active_partial = None;
            self.transcript_history.clear();
            self.pill_transcript_cleared_for_recording = false;
            self.note = None;
            self.overlay.clear();
            self.approval = None;
            self.waiting_prompts.clear();
            self.rms.reset();
            self.input.clear();
            self.input.clear_history();
            self.panel_expanded = false;
            self.pill_visible = false;
            self.escape_stop_armed = false;
        } else if !was_enabled || self.snapshot.sharing.as_deref() == Some("sharing") {
            self.pill_visible = true;
        }
        self.dirty.mark_all();
    }

    fn apply_surface_command(&mut self, cmd: SurfaceCommand) {
        match cmd {
            SurfaceCommand::ShowPill { focus_input } => {
                self.pill_visible = true;
                if focus_input && self.snapshot.enabled {
                    self.panel_expanded = true;
                }
                self.dirty.pill = true;
                self.dirty.panel = true;
            }
            SurfaceCommand::HidePill => {
                // Keep an immediately reachable Stop Sharing control while
                // the active session can send pixels to a model.
                self.pill_visible = self.snapshot.sharing.as_deref() == Some("sharing");
                self.panel_expanded = false;
                self.dirty.pill = true;
                self.dirty.panel = true;
            }
            SurfaceCommand::TogglePill => self.toggle_pill_visibility(),
            SurfaceCommand::SetTrayStatus { status, tooltip } => {
                self.tray_status_override = Some(status);
                self.tray_tooltip_override = tooltip;
                self.dirty.tray = true;
            }
            SurfaceCommand::BindHotkey {
                hotkey_id,
                accelerator,
            } => {
                self.snapshot.hotkey = Some(accelerator.clone());
                self.bound_hotkey = Some((hotkey_id, accelerator));
                self.dirty.tray = true;
            }
            SurfaceCommand::UnbindHotkey => {
                self.snapshot.hotkey = None;
                self.bound_hotkey = None;
                self.dirty.tray = true;
            }
            SurfaceCommand::ArmEscapeStop { active } => {
                self.escape_stop_armed = active;
            }
        }
    }
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
