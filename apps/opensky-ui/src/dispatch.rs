//! Surface interaction hit-testing, dirty surface rendering dispatch, and
//! `--backend fake` command translation.

use std::time::Instant;

use agistack_desktop_surface_protocol::{
    ConsentInputProvenance, EmergencyStopReason, HostSurfaceTarget, OverlayPrimitive,
    UiToHostMessage, VoiceControlAction,
};

use crate::client::SurfaceIpcClient;
use crate::i18n::strings_for;
use crate::platform::{FakeControlCommand, SurfaceBackend, SurfaceEvent};
use crate::render::approval::{render_approval, ApprovalHitRegions, ApprovalHitTarget};
use crate::render::overlay::render_overlay;
use crate::render::panel::{render_panel, PanelHitRegions, PanelHitTarget};
use crate::render::pill::{render_pill, PillHitRegions, PillHitTarget};
use crate::render::RenderContext;
use crate::state::UiState;
use crate::tray::{render_tray_icon_rgba, TrayBackend};

/// Cached hit-test regions from the most recently rendered surfaces.
#[derive(Default)]
pub struct ActiveHitMaps {
    pub pill: PillHitRegions,
    pub panel: PanelHitRegions,
    pub approval: ApprovalHitRegions,
}

pub fn translate_fake_command(
    cmd: FakeControlCommand,
    hit_maps: &ActiveHitMaps,
    surface_events: &mut Vec<SurfaceEvent>,
    tray_clicks: &mut Vec<String>,
) {
    match cmd {
        FakeControlCommand::PillClickButton { target } => {
            let rect = match target.as_str() {
                "stop" => hit_maps.pill.stop_button,
                "mic" => hit_maps.pill.mic_button,
                "expand" => hit_maps.pill.expand_button,
                "power_toggle" | "power_enable" => hit_maps.pill.power_enable_button,
                "open_main" => hit_maps.pill.open_main_button,
                _ => None,
            };
            if let Some(r) = rect {
                let (x, y) = r.center();
                surface_events.push(SurfaceEvent::PillClick { x, y });
            }
        }
        FakeControlCommand::PanelClickButton { target } => {
            let rect = match target.as_str() {
                "stop" => Some(hit_maps.panel.stop_button),
                "mic" => Some(hit_maps.panel.mic_button),
                "send" => Some(hit_maps.panel.send_button),
                "power_disable" => hit_maps.panel.power_disable_button,
                "power_enable" => hit_maps.panel.power_enable_button,
                "power_toggle" => hit_maps
                    .panel
                    .power_disable_button
                    .or(hit_maps.panel.power_enable_button),
                "workbench" => Some(hit_maps.panel.workbench_button),
                "settings" => Some(hit_maps.panel.settings_button),
                _ => None,
            };
            if let Some(r) = rect {
                let (x, y) = r.center();
                surface_events.push(SurfaceEvent::PanelClick { x, y });
            }
        }
        FakeControlCommand::TrayClick { menu_id } => tray_clicks.push(menu_id),
        FakeControlCommand::Escape { double_escape } => {
            surface_events.push(SurfaceEvent::EscapePressed { double_escape });
        }
        FakeControlCommand::HotkeyTriggered { hotkey_id } => {
            surface_events.push(SurfaceEvent::HotkeyTriggered(hotkey_id));
        }
        FakeControlCommand::ImeSubmit {
            text,
            reset_session,
        } => {
            surface_events.push(SurfaceEvent::ImePreedit(text.clone()));
            surface_events.push(SurfaceEvent::ImeCommit(text));
            surface_events.push(SurfaceEvent::ImeSubmit { reset_session });
        }
        FakeControlCommand::ImeBackspace => surface_events.push(SurfaceEvent::ImeBackspace),
        FakeControlCommand::ImeCancelPreedit => {
            surface_events.push(SurfaceEvent::ImeCancelPreedit);
        }
        FakeControlCommand::ApprovalScroll { delta_y } => {
            surface_events.push(SurfaceEvent::ApprovalScroll { delta_y });
        }
        FakeControlCommand::ApprovalVerdict { approved } => {
            let rect = if approved {
                hit_maps.approval.approve_button
            } else {
                hit_maps.approval.deny_button
            };
            let (x, y) = rect.center();
            surface_events.push(SurfaceEvent::ApprovalClick { x, y });
        }
        FakeControlCommand::ApprovalHotkey { approved } => {
            surface_events.push(if approved {
                SurfaceEvent::ApprovalHotkeyApprove
            } else {
                SurfaceEvent::ApprovalHotkeyDeny
            });
        }
        FakeControlCommand::WindowHandlesChanged => {
            surface_events.push(SurfaceEvent::WindowHandlesChanged);
        }
        FakeControlCommand::CloseRequested => surface_events.push(SurfaceEvent::CloseRequested),
    }
}

pub fn handle_surface_event(
    event: SurfaceEvent,
    state: &mut UiState,
    hit_maps: &ActiveHitMaps,
    now: Instant,
    outbound: &mut Vec<UiToHostMessage>,
) {
    match event {
        SurfaceEvent::PillClick { x, y } => {
            if !state.pill_visible {
                return;
            }
            match hit_maps.pill.hit_test(x, y) {
                Some(PillHitTarget::StopSharing) => outbound.push(UiToHostMessage::VoiceControl {
                    action: VoiceControlAction::StopSharing,
                }),
                Some(PillHitTarget::StartSharing) => outbound.push(UiToHostMessage::VoiceControl {
                    action: VoiceControlAction::StartSharing,
                }),
                Some(PillHitTarget::Stop) => outbound.push(UiToHostMessage::EmergencyStop {
                    reason: EmergencyStopReason::PillStop,
                }),
                Some(PillHitTarget::Mic) if state.snapshot.enabled => {
                    outbound.push(UiToHostMessage::VoiceControl {
                        action: VoiceControlAction::Toggle,
                    });
                }
                Some(PillHitTarget::Expand) => state.toggle_panel_expanded(),
                Some(PillHitTarget::PowerEnable) if !state.snapshot.enabled => {
                    outbound.push(UiToHostMessage::TogglePlugin {
                        enabled: true,
                        expected_patch_revision: state.snapshot.patch_revision,
                    });
                }
                Some(PillHitTarget::OpenWorkbench) => {
                    outbound.push(UiToHostMessage::OpenHostSurface {
                        target: HostSurfaceTarget::Workbench,
                    })
                }
                Some(PillHitTarget::OpenMain) => outbound.push(UiToHostMessage::OpenHostSurface {
                    target: HostSurfaceTarget::Main,
                }),
                Some(PillHitTarget::DragHandle)
                | Some(PillHitTarget::Mic)
                | Some(PillHitTarget::PowerEnable)
                | None => {}
            }
        }
        SurfaceEvent::PanelClick { x, y } => {
            if !state.panel_expanded || !state.snapshot.enabled {
                return;
            }
            match hit_maps.panel.hit_test(x, y) {
                Some(PanelHitTarget::Stop) => outbound.push(UiToHostMessage::EmergencyStop {
                    reason: EmergencyStopReason::PillStop,
                }),
                Some(PanelHitTarget::Mic) => outbound.push(UiToHostMessage::VoiceControl {
                    action: VoiceControlAction::Toggle,
                }),
                Some(PanelHitTarget::PowerDisable) if state.snapshot.enabled => {
                    outbound.push(UiToHostMessage::TogglePlugin {
                        enabled: false,
                        expected_patch_revision: state.snapshot.patch_revision,
                    });
                }
                Some(PanelHitTarget::PowerEnable) if !state.snapshot.enabled => {
                    outbound.push(UiToHostMessage::TogglePlugin {
                        enabled: true,
                        expected_patch_revision: state.snapshot.patch_revision,
                    });
                }
                Some(PanelHitTarget::Send) => {
                    if let Some(text) = state.input.take_submission() {
                        outbound.push(UiToHostMessage::SubmitPrompt {
                            text,
                            reset_session: false,
                        });
                        state.dirty.panel = true;
                    }
                }
                Some(PanelHitTarget::Workbench) => {
                    outbound.push(UiToHostMessage::OpenHostSurface {
                        target: HostSurfaceTarget::Workbench,
                    });
                }
                Some(PanelHitTarget::Settings) => outbound.push(UiToHostMessage::OpenHostSurface {
                    target: HostSurfaceTarget::Settings,
                }),
                _ => {}
            }
        }
        SurfaceEvent::ApprovalClick { x, y } => {
            if let Some(approval) = &state.approval {
                let verdict = match hit_maps.approval.hit_test(x, y) {
                    Some(ApprovalHitTarget::Approve) => approval.build_verdict(
                        true,
                        None,
                        ConsentInputProvenance::PhysicalClick,
                        now,
                    ),
                    Some(ApprovalHitTarget::Deny) => approval.build_verdict(
                        false,
                        Some("user_denied".into()),
                        ConsentInputProvenance::PhysicalClick,
                        now,
                    ),
                    _ => None,
                };
                if let Some(msg) = verdict {
                    outbound.push(msg);
                    state.approval = None;
                    state.dirty.approval = true;
                }
            }
        }
        SurfaceEvent::ApprovalScroll { delta_y } => {
            if let Some(approval) = state.approval.as_mut() {
                approval.apply_scroll(delta_y);
                state.dirty.approval = true;
            }
        }
        SurfaceEvent::ApprovalHotkeyApprove => {
            if let Some(approval) = &state.approval {
                if let Some(msg) =
                    approval.build_verdict(true, None, ConsentInputProvenance::PhysicalHotkey, now)
                {
                    outbound.push(msg);
                    state.approval = None;
                    state.dirty.approval = true;
                }
            }
        }
        SurfaceEvent::ApprovalHotkeyDeny => {
            if let Some(approval) = &state.approval {
                if let Some(msg) = approval.build_verdict(
                    false,
                    Some("user_denied".into()),
                    ConsentInputProvenance::PhysicalHotkey,
                    now,
                ) {
                    outbound.push(msg);
                    state.approval = None;
                    state.dirty.approval = true;
                }
            }
        }
        SurfaceEvent::ImePreedit(text) => {
            state.input.set_preedit(&text);
            state.dirty.panel = true;
        }
        SurfaceEvent::ImeCancelPreedit => {
            state.input.cancel_preedit();
            state.dirty.panel = true;
        }
        SurfaceEvent::ImeCommit(text) => {
            if text.contains('\n') || text.contains('\r') {
                state.input.paste_text(&text);
            } else {
                state.input.commit_text(&text);
            }
            state.dirty.panel = true;
        }
        SurfaceEvent::ImeBackspace => {
            state.input.backspace();
            state.dirty.panel = true;
        }
        SurfaceEvent::ImeDeleteForward => {
            state.input.delete_forward();
            state.dirty.panel = true;
        }
        SurfaceEvent::ImeCursorLeft => {
            state.input.move_left();
            state.dirty.panel = true;
        }
        SurfaceEvent::ImeCursorRight => {
            state.input.move_right();
            state.dirty.panel = true;
        }
        SurfaceEvent::ImeCursorHome => {
            state.input.move_home();
            state.dirty.panel = true;
        }
        SurfaceEvent::ImeCursorEnd => {
            state.input.move_end();
            state.dirty.panel = true;
        }
        SurfaceEvent::ImeHistoryPrev => {
            state.input.history_prev();
            state.dirty.panel = true;
        }
        SurfaceEvent::ImeHistoryNext => {
            state.input.history_next();
            state.dirty.panel = true;
        }
        SurfaceEvent::ImeSubmit { reset_session } => {
            if state.snapshot.enabled {
                if let Some(text) = state.input.take_submission() {
                    outbound.push(UiToHostMessage::SubmitPrompt {
                        text,
                        reset_session,
                    });
                    state.dirty.panel = true;
                }
            }
        }
        SurfaceEvent::EscapePressed { double_escape } => {
            if state.escape_stop_armed || double_escape {
                let reason = if double_escape {
                    EmergencyStopReason::DoubleEscape
                } else {
                    EmergencyStopReason::EscapeHotkey
                };
                outbound.push(UiToHostMessage::EmergencyStop { reason });
            }
        }
        SurfaceEvent::HotkeyTriggered(hotkey_id) => {
            outbound.push(UiToHostMessage::HotkeyTriggered { hotkey_id });
        }
        SurfaceEvent::WindowHandlesChanged | SurfaceEvent::CloseRequested => {}
    }
}

pub fn sync_dirty_surfaces(
    state: &mut UiState,
    ctx: &mut RenderContext,
    surface: &mut dyn SurfaceBackend,
    tray: &mut dyn TrayBackend,
    hit_maps: &mut ActiveHitMaps,
    now: Instant,
) {
    let dirty = state.dirty;
    if !(dirty.pill || dirty.panel || dirty.overlay || dirty.approval || dirty.tray) {
        return;
    }

    let strings = strings_for(&state.snapshot.locale);
    let scale = surface.scale_factor();
    surface.apply_state(state, strings);

    if dirty.pill {
        if state.pill_visible {
            let rendered = render_pill(ctx, state, strings, scale);
            hit_maps.pill = rendered.hits.clone();
            surface.render_pill(&rendered);
        } else {
            hit_maps.pill = PillHitRegions::default();
        }
    }

    if dirty.panel {
        if state.panel_expanded && state.snapshot.enabled {
            let rendered = render_panel(ctx, state, strings, scale);
            hit_maps.panel = rendered.hits.clone();
            surface.render_panel(&rendered);
        } else {
            hit_maps.panel = PanelHitRegions::default();
        }
    }

    if dirty.overlay {
        let displays = if !state.overlay.display_bounds.is_empty() {
            state.overlay.display_bounds.clone()
        } else {
            surface.displays()
        };
        let active_primitives: &[OverlayPrimitive] =
            if state.snapshot.enabled && state.snapshot.show_overlay_marks {
                state.overlay.primitives()
            } else {
                &[]
            };
        for display in &displays {
            if let Some(pixmap) = render_overlay(ctx, display, active_primitives) {
                surface.render_overlay(&display.display_id, &pixmap);
            }
        }
    }

    if dirty.approval {
        if let Some(approval) = state.approval.as_mut() {
            let rendered = render_approval(ctx, approval, strings, scale, now);
            hit_maps.approval = rendered.hits.clone();
            surface.render_approval(&rendered);
            approval.mark_rendered(now);
        } else {
            hit_maps.approval = ApprovalHitRegions::default();
        }
    }

    if dirty.tray {
        tray.sync_menu(&state.snapshot, strings);
        let (w, h, rgba) = render_tray_icon_rgba(state.snapshot.mode, state.snapshot.enabled);
        tray.set_icon_rgba(w, h, &rgba);
    }

    state.dirty.clear();
}

pub async fn publish_window_handles(
    ipc: &SurfaceIpcClient,
    surface: &dyn SurfaceBackend,
    state: &UiState,
) {
    let handles = if state.snapshot.enabled {
        surface.window_handles()
    } else {
        Vec::new()
    };
    let _ = ipc
        .send(UiToHostMessage::WindowHandlesUpdated {
            handles,
            capture_exclusion: surface.capture_exclusion_mode(),
        })
        .await;
}

#[cfg(test)]
#[path = "dispatch_tests.rs"]
mod tests;
