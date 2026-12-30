//! Unit tests for `UiState`, Review Focus #3 grapheme truncation & IME safety,
//! Standby transition cleanup, history ring cap, and 400 ms approval settle gate.

use std::time::{Duration, Instant};

use agistack_desktop_surface_protocol::{
    BootstrapConfig, ConsentInputProvenance, DisplayRect, HostToUiMessage, HudMode,
    OverlayPrimitive, TranscriptSpeaker, UiToHostMessage,
};
use unicode_segmentation::UnicodeSegmentation;

use super::*;

fn test_bootstrap(initial_enabled: bool) -> BootstrapConfig {
    BootstrapConfig {
        protocol_version: 1,
        endpoint: "/tmp/test.sock".into(),
        nonce: "a".repeat(64),
        plugin_id: "agistack.opensky".into(),
        locale: "zh-CN".into(),
        initial_enabled,
    }
}

#[test]
fn cjk_and_combining_grapheme_truncation_and_ime_edits_never_panic() {
    let mut long_text = String::new();
    for _ in 0..55 {
        long_text.push('汉');
        long_text.push('한');
        long_text.push_str("e\u{0301}");
    }
    assert!(long_text.graphemes(true).count() >= 150);

    let truncated = truncate_graphemes(&long_text, MAX_PILL_TRANSCRIPT_GRAPHEMES);
    assert!(truncated.ends_with("..."));
    assert_eq!(
        truncated.graphemes(true).count(),
        MAX_PILL_TRANSCRIPT_GRAPHEMES
    );
    assert_eq!(truncate_graphemes(&long_text, 0), "");
    assert_eq!(truncate_graphemes(&long_text, 2), "..");
    assert_eq!(truncate_graphemes(&long_text, 3), "...");

    let mut state = UiState::from_bootstrap(&test_bootstrap(true));
    state.apply_host_message(
        HostToUiMessage::VoiceTranscriptUpdate {
            generation: 1,
            seq: 1,
            speaker: TranscriptSpeaker::User,
            text: long_text,
            is_final: false,
            clear: false,
        },
        Instant::now(),
    );
    let pill_line = state.pill_transcript_display().expect("pill line present");
    assert!(pill_line.ends_with("..."));
    assert!(pill_line.graphemes(true).count() <= MAX_PILL_TRANSCRIPT_GRAPHEMES);

    let mut ime = ImeInputBuffer::new();
    ime.set_preedit("nihao");
    assert_eq!(ime.display_text(), "nihao");
    ime.commit_text("你好世界");
    assert_eq!(ime.committed(), "你好世界");
    assert_eq!(ime.preedit(), "");

    ime.set_preedit("한글e\u{0301}");
    assert_eq!(ime.display_text(), "你好世界한글e\u{0301}");
    ime.backspace();
    assert_eq!(ime.preedit(), "한글");
    ime.cancel_preedit();
    assert_eq!(ime.preedit(), "");

    ime.commit_text("한국어");
    assert_eq!(ime.committed(), "你好世界한국어");
    ime.backspace();
    assert_eq!(ime.committed(), "你好世界한국");
    ime.backspace();
    ime.backspace();
    assert_eq!(ime.committed(), "你好世界");
    assert_eq!(ime.take_submission().as_deref(), Some("你好世界"));
    assert!(ime.is_empty());
}

#[test]
fn standby_transition_clears_transcript_overlay_and_approval_immediately() {
    let now = Instant::now();
    let mut state = UiState::from_bootstrap(&test_bootstrap(true));

    state.apply_host_message(
        HostToUiMessage::VoiceTranscriptUpdate {
            generation: 1,
            seq: 1,
            speaker: TranscriptSpeaker::User,
            text: "Open terminal and run diagnostics".into(),
            is_final: true,
            clear: false,
        },
        now,
    );
    state.apply_host_message(
        HostToUiMessage::VoiceTranscriptUpdate {
            generation: 1,
            seq: 2,
            speaker: TranscriptSpeaker::User,
            text: "Live partial speech...".into(),
            is_final: false,
            clear: false,
        },
        now,
    );
    state.apply_host_message(
        HostToUiMessage::OverlayUpdate {
            generation: 1,
            display_bounds: vec![DisplayRect {
                display_id: "d0".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_factor: 1.0,
                primary: true,
            }],
            primitives: vec![OverlayPrimitive::Pointer {
                id: Some("p1".into()),
                x: 100.0,
                y: 100.0,
                label: Some("Click".into()),
                color: None,
                duration_ms: None,
            }],
        },
        now,
    );
    state.apply_host_message(
        HostToUiMessage::ConsentPromptOpen {
            request_id: "req-1".into(),
            generation: 1,
            title: "Confirm action".into(),
            summary: "Run command".into(),
            action_kind: "click".into(),
            preview_png_base64: None,
            requires_scroll: false,
            timeout_ms: 10_000,
        },
        now,
    );
    state.input.commit_text("pending input");
    state.panel_expanded = true;

    assert!(state.pill_transcript_display().is_some());
    assert_eq!(state.overlay.len(), 1);
    assert!(state.approval.is_some());

    let mut standby_snap = state.snapshot.clone();
    standby_snap.enabled = false;
    standby_snap.mode = HudMode::Standby;
    standby_snap.voice_active = false;
    state.apply_host_message(HostToUiMessage::LifecycleSnapshot(standby_snap), now);

    assert!(!state.snapshot.enabled);
    assert!(state.active_partial.is_none());
    assert!(state.transcript_history.is_empty());
    assert!(state.pill_transcript_display().is_none());
    assert!(state.overlay.is_empty());
    assert!(state.approval.is_none());
    assert!(state.input.is_empty());
    assert!(!state.pill_visible);
    assert!(!state.panel_expanded);
}

#[test]
fn approval_settle_time_and_history_ring_bounds_enforced() {
    let start = Instant::now();
    let mut state = UiState::from_bootstrap(&test_bootstrap(true));
    for seq in 1..=40_u64 {
        state.apply_host_message(
            HostToUiMessage::VoiceTranscriptUpdate {
                generation: 1,
                seq,
                speaker: TranscriptSpeaker::User,
                text: format!("Turn {seq}"),
                is_final: true,
                clear: false,
            },
            start,
        );
    }
    assert_eq!(state.transcript_history.len(), MAX_HISTORY_TURNS);
    assert_eq!(state.transcript_history.front().map(|t| t.seq), Some(9));

    state.apply_host_message(
        HostToUiMessage::ConsentPromptOpen {
            request_id: "req-settle".into(),
            generation: 1,
            title: "Delete file".into(),
            summary: "Detailed summary".into(),
            action_kind: "click".into(),
            preview_png_base64: None,
            requires_scroll: true,
            timeout_ms: 15_000,
        },
        start,
    );
    let approval = state.approval.as_mut().expect("approval open");
    assert!(approval
        .build_verdict(
            true,
            None,
            ConsentInputProvenance::PhysicalClick,
            start + Duration::from_millis(200),
        )
        .is_none());
    assert!(approval
        .build_verdict(
            false,
            Some("user_denied".into()),
            ConsentInputProvenance::PhysicalClick,
            start + Duration::from_millis(50),
        )
        .is_some());
    assert!(approval
        .build_verdict(
            true,
            None,
            ConsentInputProvenance::PhysicalClick,
            start + Duration::from_millis(450),
        )
        .is_none());
    approval.record_summary_layout(2.0, Some((0.0, 200.0)));
    approval.apply_scroll(120.0);
    assert_eq!(approval.scroll_offset, 100.0);
    approval.record_summary_layout(2.0, Some((200.0, 200.0)));
    approval.record_summary_layout(1.5, Some((150.0, 180.0)));
    assert!(!approval.can_approve(start + Duration::from_millis(450)));
    approval.record_summary_layout(1.5, Some((180.0, 180.0)));
    approval.mark_rendered(start + Duration::from_millis(450));
    let verdict = approval
        .build_verdict(
            true,
            None,
            ConsentInputProvenance::PhysicalClick,
            start + Duration::from_millis(450),
        )
        .expect("approval succeeds after settle + scroll");
    assert!(matches!(
        verdict,
        UiToHostMessage::ConsentVerdict {
            approved: true,
            elapsed_ms: 450,
            scroll_reached_bottom: true,
            ..
        }
    ));
}

#[test]
fn recording_clear_suppresses_note_on_pill_and_history_on_panel() {
    use crate::i18n::strings_for;
    use crate::render::panel::panel_transcript_lines;
    use crate::render::pill::pill_caption;
    use agistack_desktop_surface_protocol::AssistantNoteKind;

    let now = Instant::now();
    let strings = strings_for("en");
    let mut state = UiState::from_bootstrap(&test_bootstrap(true));
    state.panel_expanded = true;

    state.apply_host_message(
        HostToUiMessage::VoiceTranscriptUpdate {
            generation: 1,
            seq: 1,
            speaker: TranscriptSpeaker::User,
            text: "Private spoken password reset note".into(),
            is_final: true,
            clear: false,
        },
        now,
    );
    state.apply_host_message(
        HostToUiMessage::AssistantNoteUpdate {
            generation: 1,
            kind: AssistantNoteKind::Reply,
            code: None,
            message: "Confidential assistant reply".into(),
            needs_hand: false,
        },
        now,
    );
    assert!(pill_caption(&state, strings)
        .0
        .contains("Private spoken password"));
    assert_eq!(panel_transcript_lines(&state, strings).len(), 2);

    let effect = state.apply_host_message(
        HostToUiMessage::HudClearForRecordingRequest { seq: 11 },
        now,
    );
    assert_eq!(effect, HostMessageEffect::ClearHudForRecording { seq: 11 });
    assert!(!state.panel_expanded);
    let (caption, _) = pill_caption(&state, strings);
    assert_eq!(caption, strings.status_ready);
    assert!(!caption.contains("Confidential"));
    assert!(panel_transcript_lines(&state, strings).is_empty());
}

#[test]
fn consent_prompt_fails_closed_when_approval_capability_unavailable() {
    use agistack_desktop_surface_protocol::UiSurfaceCapabilities;

    let now = Instant::now();
    let mut state = UiState::from_bootstrap(&test_bootstrap(true));
    state.set_capabilities(&UiSurfaceCapabilities {
        approval: false,
        ..UiSurfaceCapabilities::default()
    });

    let effect = state.apply_host_message(
        HostToUiMessage::ConsentPromptOpen {
            request_id: "req-no-approval".into(),
            generation: 1,
            title: "Confirm action".into(),
            summary: "Click submit".into(),
            action_kind: "click".into(),
            preview_png_base64: None,
            requires_scroll: false,
            timeout_ms: 30_000,
        },
        now,
    );
    assert!(state.approval.is_none());
    assert_eq!(
        effect,
        HostMessageEffect::ConsentUnavailable {
            request_id: "req-no-approval".into()
        }
    );
}

#[test]
fn sharing_keeps_stop_control_visible_even_when_the_panel_is_dismissed() {
    let mut state = UiState::from_bootstrap(&test_bootstrap(true));
    state.apply_surface_command(SurfaceCommand::HidePill);
    assert!(!state.pill_visible);
    let mut snapshot = state.snapshot.clone();
    snapshot.sharing = Some("sharing".into());
    state.apply_snapshot(snapshot.clone());
    assert!(state.pill_visible);
    state.toggle_pill_visibility();
    state.apply_surface_command(SurfaceCommand::HidePill);
    assert!(state.pill_visible);
    snapshot.sharing = Some("stopped".into());
    state.apply_snapshot(snapshot);
    state.toggle_pill_visibility();
    assert!(!state.pill_visible);
}

#[test]
fn overlapping_approvals_are_reviewed_separately_and_expire_on_their_original_clock() {
    let mut state = UiState::from_bootstrap(&test_bootstrap(true));
    let start = Instant::now();
    let prompt = |id: &str| HostToUiMessage::ConsentPromptOpen {
        request_id: id.into(),
        generation: 1,
        title: "Review".into(),
        summary: id.into(),
        action_kind: "click".into(),
        preview_png_base64: None,
        requires_scroll: false,
        timeout_ms: 2_000,
    };
    let close = |id: &str| HostToUiMessage::ConsentPromptClose {
        request_id: id.into(),
        reason: "cancelled".into(),
    };
    for id in ["one", "two", "one", "three", "three"] {
        state.apply_host_message(prompt(id), start);
    }
    let later = start + Duration::from_millis(900);
    assert_eq!(state.approval.as_ref().unwrap().request_id, "one");
    state.apply_host_message(close("two"), later);
    state.apply_host_message(close("one"), later);
    state.advance_timers(later);
    state.apply_host_message(close("one"), later);
    let third = state.approval.as_ref().unwrap();
    assert_eq!(third.request_id, "three");
    assert!(!third.can_approve(later));
    assert!(third.can_approve(later + Duration::from_millis(450)));
    assert!(!third.can_approve(start + Duration::from_millis(2_001)));
    state.advance_timers(start + Duration::from_millis(2_001));
    assert!(state.approval.is_none());
}

#[test]
fn approval_backlog_is_bounded_and_reset_on_standby() {
    let mut state = UiState::from_bootstrap(&test_bootstrap(true));
    let now = Instant::now();
    let open = |n: usize| HostToUiMessage::ConsentPromptOpen {
        request_id: n.to_string(),
        generation: 1,
        title: "Review".into(),
        summary: "Save".into(),
        action_kind: "click".into(),
        preview_png_base64: None,
        requires_scroll: false,
        timeout_ms: 2_000,
    };
    for n in 0..=MAX_WAITING_PROMPTS {
        assert_eq!(
            state.apply_host_message(open(n), now),
            HostMessageEffect::None
        );
    }
    let overflow = MAX_WAITING_PROMPTS + 1;
    assert_eq!(
        state.apply_host_message(open(overflow), now),
        HostMessageEffect::ConsentUnavailable {
            request_id: overflow.to_string()
        }
    );
    let original = state.snapshot.clone();
    let mut standby = original.clone();
    standby.enabled = false;
    state.apply_host_message(HostToUiMessage::LifecycleSnapshot(standby), now);
    state.apply_host_message(HostToUiMessage::LifecycleSnapshot(original), now);
    state.advance_timers(now);
    assert!(state.approval.is_none());
}

#[test]
fn ime_cursor_navigation_paste_and_command_history_are_grapheme_safe() {
    let mut ime = ImeInputBuffer::new();
    ime.commit_text("你好世界");
    ime.move_left();
    ime.move_left();
    assert_eq!(ime.display_for_panel(), "你好|世界");
    ime.commit_text("，");
    assert_eq!(ime.committed(), "你好，世界");
    ime.move_home();
    assert_eq!(ime.cursor_byte(), 0);
    ime.delete_forward();
    assert_eq!(ime.committed(), "好，世界");
    ime.move_end();
    ime.paste_text("line1\r\nline2\n");
    assert_eq!(ime.committed(), "好，世界line1 line2 ");
    assert_eq!(
        ime.take_submission().as_deref(),
        Some("好，世界line1 line2")
    );

    ime.commit_text("second command");
    assert_eq!(ime.take_submission().as_deref(), Some("second command"));

    // Preserve active draft across history Up / Down browsing.
    ime.commit_text("draft");
    ime.history_prev();
    assert_eq!(ime.committed(), "second command");
    ime.history_prev();
    assert_eq!(ime.committed(), "好，世界line1 line2");
    ime.history_next();
    assert_eq!(ime.committed(), "second command");
    ime.history_next();
    assert_eq!(ime.committed(), "draft");

    ime.clear_history();
    ime.history_prev();
    assert_eq!(ime.committed(), "draft");
}
