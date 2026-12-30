use crate::*;

pub(crate) fn sample_snapshot() -> LifecycleSnapshot {
    LifecycleSnapshot {
        plugin_id: "agistack.opensky".to_string(),
        installed: true,
        enabled: true,
        generation: Some(7),
        mode: HudMode::Listening,
        voice_active: true,
        voice_muted: false,
        sharing: None,
        realtime_available: true,
        model_available: true,
        window_locked: true,
        locked_window_title: Some("Quarterly Report".to_string()),
        hotkey: Some("CommandOrControl+Shift+Space".to_string()),
        locale: "zh-CN".to_string(),
        show_overlay_marks: true,
        patch_revision: Some(3),
        standby_notice: None,
    }
}

pub(crate) fn all_host_messages() -> Vec<HostToUiMessage> {
    vec![
        HostToUiMessage::Welcome {
            host_pid: 4242,
            epoch: 9,
            snapshot: sample_snapshot(),
        },
        HostToUiMessage::LifecycleSnapshot(LifecycleSnapshot {
            enabled: false,
            mode: HudMode::Standby,
            standby_notice: Some("Plugin disabled".to_string()),
            ..sample_snapshot()
        }),
        HostToUiMessage::VoiceTranscriptUpdate {
            generation: 7,
            seq: 1,
            speaker: TranscriptSpeaker::User,
            text: "export report to pdf".to_string(),
            is_final: false,
            clear: false,
        },
        HostToUiMessage::VoiceTranscriptUpdate {
            generation: 7,
            seq: 2,
            speaker: TranscriptSpeaker::Assistant,
            text: "Exporting now.".to_string(),
            is_final: true,
            clear: false,
        },
        HostToUiMessage::VoiceLevelUpdate {
            generation: 7,
            rms: 0.42,
            muted: false,
        },
        HostToUiMessage::AssistantNoteUpdate {
            generation: 7,
            kind: AssistantNoteKind::Trouble,
            code: Some("realtime_not_configured".to_string()),
            message: "Configure a realtime model first.".to_string(),
            needs_hand: true,
        },
        HostToUiMessage::OverlayUpdate {
            generation: 7,
            display_bounds: vec![DisplayRect {
                display_id: "display-0".to_string(),
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
                scale_factor: 2.0,
                primary: true,
            }],
            primitives: vec![
                OverlayPrimitive::Badges {
                    id: Some("badges-1".to_string()),
                    items: vec![OverlayBadge {
                        number: 1,
                        x: 100.0,
                        y: 200.0,
                        width: 80.0,
                        height: 32.0,
                        label: Some("Export".to_string()),
                    }],
                    color: Some("#2563eb".to_string()),
                    duration_ms: Some(5000),
                },
                OverlayPrimitive::Box {
                    id: Some("box-1".to_string()),
                    x: 10.0,
                    y: 20.0,
                    width: 300.0,
                    height: 120.0,
                    label: Some("Target".to_string()),
                    color: Some("#10b981".to_string()),
                    duration_ms: Some(2000),
                },
                OverlayPrimitive::Pointer {
                    id: None,
                    x: 50.0,
                    y: 60.0,
                    label: Some("Click".to_string()),
                    color: None,
                    duration_ms: None,
                },
                OverlayPrimitive::Tap {
                    id: None,
                    x: 50.0,
                    y: 60.0,
                    color: Some("#f59e0b".to_string()),
                    duration_ms: Some(400),
                },
                OverlayPrimitive::Label {
                    id: None,
                    x: 12.0,
                    y: 24.0,
                    text: "Done".to_string(),
                    color: None,
                    duration_ms: Some(1000),
                },
                OverlayPrimitive::Line {
                    id: None,
                    x1: 0.0,
                    y1: 0.0,
                    x2: 100.0,
                    y2: 100.0,
                    color: Some("#ef4444".to_string()),
                    duration_ms: None,
                },
                OverlayPrimitive::Clear {
                    id: Some("box-1".to_string()),
                },
            ],
        },
        HostToUiMessage::ConsentPromptOpen {
            request_id: "req-1".to_string(),
            generation: 7,
            title: "Confirm Send".to_string(),
            summary: "Send email to finance team".to_string(),
            action_kind: "send".to_string(),
            preview_png_base64: Some("iVBORw0KGgo=".to_string()),
            requires_scroll: true,
            timeout_ms: 30_000,
        },
        HostToUiMessage::ConsentPromptClose {
            request_id: "req-1".to_string(),
            reason: "epoch_bumped".to_string(),
        },
        HostToUiMessage::SurfaceCommand(SurfaceCommand::ShowPill { focus_input: true }),
        HostToUiMessage::SurfaceCommand(SurfaceCommand::HidePill),
        HostToUiMessage::SurfaceCommand(SurfaceCommand::TogglePill),
        HostToUiMessage::SurfaceCommand(SurfaceCommand::SetTrayStatus {
            status: "listening".to_string(),
            tooltip: Some("Opensky Listening".to_string()),
        }),
        HostToUiMessage::SurfaceCommand(SurfaceCommand::BindHotkey {
            hotkey_id: Some("opensky.toggle_bar".to_string()),
            accelerator: "CommandOrControl+Shift+Space".to_string(),
        }),
        HostToUiMessage::SurfaceCommand(SurfaceCommand::UnbindHotkey),
        HostToUiMessage::SurfaceCommand(SurfaceCommand::ArmEscapeStop { active: true }),
        HostToUiMessage::HudClearForRecordingRequest { seq: 11 },
        HostToUiMessage::Shutdown {
            reason: ShutdownReason::HostExit,
        },
        HostToUiMessage::Shutdown {
            reason: ShutdownReason::PluginUninstalled,
        },
        HostToUiMessage::Shutdown {
            reason: ShutdownReason::Replaced,
        },
    ]
}

pub(crate) fn all_ui_messages() -> Vec<UiToHostMessage> {
    let mut messages = vec![
        UiToHostMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            nonce: "a".repeat(64),
            pid: 9999,
            platform: "linux-x86_64".to_string(),
            capabilities: UiSurfaceCapabilities {
                pill: true,
                overlay: true,
                approval: true,
                tray: true,
                global_hotkeys: true,
                inline_ime: true,
                capture_exclusion: CaptureExclusionMode::Composite,
            },
        },
        UiToHostMessage::WindowHandlesUpdated {
            handles: vec![
                NativeWindowHandle {
                    role: WindowRole::Pill,
                    native_id: 1001,
                    display_id: Some("display-0".to_string()),
                },
                NativeWindowHandle {
                    role: WindowRole::Panel,
                    native_id: 1002,
                    display_id: None,
                },
                NativeWindowHandle {
                    role: WindowRole::Canvas,
                    native_id: 1003,
                    display_id: Some("display-0".to_string()),
                },
                NativeWindowHandle {
                    role: WindowRole::Approval,
                    native_id: 1004,
                    display_id: None,
                },
            ],
            capture_exclusion: CaptureExclusionMode::NativeVerified,
        },
        UiToHostMessage::TogglePlugin {
            enabled: false,
            expected_patch_revision: Some(3),
        },
        UiToHostMessage::SubmitPrompt {
            text: "summarize open window".to_string(),
            reset_session: true,
        },
        UiToHostMessage::ConsentVerdict {
            request_id: "req-1".to_string(),
            approved: true,
            reason: None,
            elapsed_ms: 620,
            scroll_reached_bottom: true,
            input_provenance: ConsentInputProvenance::PhysicalClick,
        },
        UiToHostMessage::ConsentVerdict {
            request_id: "req-2".to_string(),
            approved: false,
            reason: Some("user_denied".to_string()),
            elapsed_ms: 410,
            scroll_reached_bottom: false,
            input_provenance: ConsentInputProvenance::PhysicalHotkey,
        },
        UiToHostMessage::HotkeyTriggered {
            hotkey_id: "opensky.toggle_bar".to_string(),
        },
        UiToHostMessage::RequestQuitApp {},
        UiToHostMessage::HudClearForRecordingAck { seq: 11 },
        UiToHostMessage::RequestQuitStandby {},
    ];
    for action in [
        VoiceControlAction::Start,
        VoiceControlAction::Stop,
        VoiceControlAction::Toggle,
        VoiceControlAction::Interrupt,
        VoiceControlAction::Mute,
        VoiceControlAction::Unmute,
    ] {
        messages.push(UiToHostMessage::VoiceControl { action });
    }
    for reason in [
        EmergencyStopReason::PillStop,
        EmergencyStopReason::TrayStop,
        EmergencyStopReason::EscapeHotkey,
        EmergencyStopReason::DoubleEscape,
    ] {
        messages.push(UiToHostMessage::EmergencyStop { reason });
    }
    for target in [
        HostSurfaceTarget::Main,
        HostSurfaceTarget::Workbench,
        HostSurfaceTarget::Settings,
    ] {
        messages.push(UiToHostMessage::OpenHostSurface { target });
    }
    messages
}
