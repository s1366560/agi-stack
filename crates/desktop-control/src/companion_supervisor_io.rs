//! Async IPC reader/writer loops and inbound [`UiToHostMessage`] fast-path
//! dispatch for [`NativeSurfaceSupervisor`].

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use agistack_desktop_surface_protocol::{
    read_frame_optional, write_frame, CoalescingOutboundQueue, EmergencyStopReason,
    HostSurfaceTarget, SurfaceIpcStream, UiToHostMessage, VoiceControlAction,
};
use serde_json::json;
use tokio::io::{ReadHalf, WriteHalf};
use tokio::sync::oneshot;

use crate::bridge_client::SurfaceBridgeNotification;
use crate::companion_process::CompanionProcessHandle;
use crate::companion_supervisor::{NativeSurfaceSupervisor, AUX_BRIDGE_NOTIFY_TIMEOUT};
use crate::companion_supervisor_recovery::{
    handle_quit_standby, handle_scoped_toggle, handle_session_disconnect,
    release_modifiers_and_stop_playback,
};
use crate::companion_supervisor_state::cancel_consents_matching;

pub(crate) async fn run_writer_loop(
    mut writer: WriteHalf<SurfaceIpcStream>,
    mut queue: CoalescingOutboundQueue,
) {
    while let Some(msg) = queue.recv().await {
        if write_frame(&mut writer, &msg).await.is_err() {
            break;
        }
    }
}

pub(crate) async fn run_reader_loop(
    sup: Arc<NativeSurfaceSupervisor>,
    session_id: u64,
    mut reader: ReadHalf<SurfaceIpcStream>,
    done_tx: oneshot::Sender<()>,
) {
    while let Ok(Some(msg)) = read_frame_optional::<_, UiToHostMessage>(&mut reader).await {
        dispatch_ui_message(&sup, session_id, msg);
    }
    let _ = done_tx.send(());
}

pub(crate) async fn run_session_watcher(
    sup: Arc<NativeSurfaceSupervisor>,
    session_id: u64,
    process: Arc<dyn CompanionProcessHandle>,
    reader_done_rx: oneshot::Receiver<()>,
) {
    tokio::select! {
        _ = reader_done_rx => {}
        _ = process.wait_exit() => {}
    }
    handle_session_disconnect(sup, session_id).await;
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn emergency_reason_str(reason: EmergencyStopReason) -> &'static str {
    match reason {
        EmergencyStopReason::PillStop => "pill_stop",
        EmergencyStopReason::TrayStop => "tray_stop",
        EmergencyStopReason::EscapeHotkey => "escape_hotkey",
        EmergencyStopReason::DoubleEscape => "double_escape",
    }
}

fn voice_action_str(action: VoiceControlAction) -> &'static str {
    match action {
        VoiceControlAction::Start => "start",
        VoiceControlAction::Stop => "stop",
        VoiceControlAction::Toggle => "toggle",
        VoiceControlAction::Interrupt => "interrupt",
        VoiceControlAction::Mute => "mute",
        VoiceControlAction::Unmute => "unmute",
        VoiceControlAction::StopSharing => "stop_sharing",
        VoiceControlAction::StartSharing => "start_sharing",
    }
}

/// Dispatches an inbound [`UiToHostMessage`] without holding any lock across
/// `.await` and without ever blocking the reader loop.
fn dispatch_ui_message(sup: &Arc<NativeSurfaceSupervisor>, session_id: u64, msg: UiToHostMessage) {
    match msg {
        UiToHostMessage::Hello { .. } => {}

        // FAST-PATH (< 1 ms): bump DesktopEpoch, cancel pending consents, and
        // broadcast epoch.bump synchronously before offloading blocking native
        // audio teardown and modifier release off the Tokio IPC reader task.
        UiToHostMessage::EmergencyStop { reason } => {
            let new_epoch = sup.arbiter.bump_epoch();
            let bound_plugin = {
                let mut st = sup.state.lock().unwrap_or_else(|e| e.into_inner());
                cancel_consents_matching(&mut st, None, "epoch_bumped");
                st.bound_plugin_id.clone()
            };
            let _ = sup.notifications.send(SurfaceBridgeNotification {
                method: "epoch.bump".into(),
                params: json!({
                    "reason": emergency_reason_str(reason),
                    "epoch": new_epoch,
                    "plugin_id": bound_plugin,
                }),
            });
            let sup_bg = Arc::clone(sup);
            tokio::spawn(async move {
                release_modifiers_and_stop_playback(&sup_bg).await;
            });
        }

        UiToHostMessage::WindowHandlesUpdated {
            handles,
            capture_exclusion,
        } => {
            let active_enabled = {
                let st = sup.state.lock().unwrap_or_else(|e| e.into_inner());
                st.active_session
                    .as_ref()
                    .is_some_and(|s| s.session_id == session_id)
                    .then_some(st.enabled)
            };
            match active_enabled {
                Some(true) => sup.hud_exclusion.update(handles, capture_exclusion),
                Some(false) => sup.hud_exclusion.clear(),
                None => {}
            }
        }

        UiToHostMessage::VoiceControl { action } => {
            let meta = {
                let st = sup.state.lock().unwrap_or_else(|e| e.into_inner());
                st.enabled.then(|| {
                    (
                        st.bound_plugin_id.clone(),
                        st.active_program.as_ref().map(|p| p.generation),
                    )
                })
            };
            if let Some((plugin_id, generation)) = meta {
                let _ = sup.notifications.send(SurfaceBridgeNotification {
                    method: "surface.voice_control".into(),
                    params: json!({
                        "plugin_id": plugin_id,
                        "generation": generation,
                        "action": voice_action_str(action),
                        "timestamp_ms": now_ms(),
                    }),
                });
            }
        }

        UiToHostMessage::SubmitPrompt {
            text,
            reset_session,
        } => {
            if text.trim().is_empty() {
                return;
            }
            let meta = {
                let st = sup.state.lock().unwrap_or_else(|e| e.into_inner());
                st.enabled.then(|| {
                    (
                        st.bound_plugin_id.clone(),
                        st.active_program.as_ref().map(|p| p.generation),
                    )
                })
            };
            if let Some((plugin_id, generation)) = meta {
                let _ = sup.notifications.send(SurfaceBridgeNotification {
                    method: "surface.prompt_submitted".into(),
                    params: json!({
                        "plugin_id": plugin_id,
                        "generation": generation,
                        "text": text,
                        "reset_session": reset_session,
                        "timestamp_ms": now_ms(),
                    }),
                });
            }
        }

        UiToHostMessage::HotkeyTriggered { hotkey_id } => {
            let meta = {
                let st = sup.state.lock().unwrap_or_else(|e| e.into_inner());
                st.enabled.then(|| {
                    (
                        st.bound_plugin_id.clone(),
                        st.active_program.as_ref().map(|p| p.generation),
                        st.snapshot.as_ref().and_then(|s| s.hotkey.clone()),
                    )
                })
            };
            if let Some((plugin_id, generation, accelerator)) = meta {
                let _ = sup.notifications.send(SurfaceBridgeNotification {
                    method: "surface.hotkey_triggered".into(),
                    params: json!({
                        "plugin_id": plugin_id,
                        "generation": generation,
                        "id": hotkey_id,
                        "accelerator": accelerator,
                    }),
                });
            }
        }

        UiToHostMessage::ConsentVerdict {
            request_id,
            approved,
            reason,
            elapsed_ms,
            scroll_reached_bottom,
            input_provenance: _,
        } => {
            let entry = {
                let mut st = sup.state.lock().unwrap_or_else(|e| e.into_inner());
                st.pending_consents.remove(&request_id)
            };
            if let Some(entry) = entry {
                let min_settle = sup.config.min_consent_settle;
                let min_settle_ms = min_settle.as_millis() as u64;
                let (final_approved, final_reason) = if !approved {
                    (false, reason)
                } else if sup.arbiter.current_epoch() != entry.epoch_at_open {
                    (false, Some("epoch_bumped".into()))
                } else if elapsed_ms < min_settle_ms || entry.opened_at.elapsed() < min_settle {
                    (false, Some("consent_settle_time_not_met".into()))
                } else if entry.requires_scroll && !scroll_reached_bottom {
                    (false, Some("consent_scroll_required".into()))
                } else {
                    (true, reason)
                };
                let _ = entry.tx.send(Ok(json!({
                    "approved": final_approved,
                    "reason": final_reason,
                })));
            }
        }

        UiToHostMessage::TogglePlugin {
            enabled,
            expected_patch_revision,
        } => {
            let sup_bg = Arc::clone(sup);
            tokio::spawn(async move {
                handle_scoped_toggle(sup_bg, enabled, expected_patch_revision).await;
            });
        }

        UiToHostMessage::OpenHostSurface { target } => {
            let bound_plugin = sup
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .bound_plugin_id
                .clone();
            if !sup.aux_bridge.is_connected() {
                return;
            }
            let aux = Arc::clone(&sup.aux_bridge);
            tokio::spawn(async move {
                let (method, params) = match target {
                    HostSurfaceTarget::Main => {
                        ("window.focus_main", json!({ "plugin_id": bound_plugin }))
                    }
                    HostSurfaceTarget::Workbench => (
                        "window.open_view",
                        json!({ "plugin_id": bound_plugin, "target": "workbench" }),
                    ),
                    HostSurfaceTarget::Settings => (
                        "window.open_view",
                        json!({ "plugin_id": bound_plugin, "target": "settings" }),
                    ),
                };
                let _ = tokio::time::timeout(
                    AUX_BRIDGE_NOTIFY_TIMEOUT,
                    aux.request(method, None, params),
                )
                .await;
            });
        }

        UiToHostMessage::RequestQuitApp {} => {
            let bound_plugin = sup
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .bound_plugin_id
                .clone();
            if !sup.aux_bridge.is_connected() {
                return;
            }
            let aux = Arc::clone(&sup.aux_bridge);
            tokio::spawn(async move {
                let _ = tokio::time::timeout(
                    AUX_BRIDGE_NOTIFY_TIMEOUT,
                    aux.request("app.quit", None, json!({ "plugin_id": bound_plugin })),
                )
                .await;
            });
        }

        UiToHostMessage::HudClearForRecordingAck { seq } => {
            let waiter = sup
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pending_recording_clears
                .remove(&seq);
            if let Some(tx) = waiter {
                let _ = tx.send(());
            }
        }

        UiToHostMessage::RequestQuitStandby {} => {
            let accepted = {
                let mut st = sup.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.enabled {
                    false
                } else {
                    if let Some(session) = st
                        .active_session
                        .as_mut()
                        .filter(|s| s.session_id == session_id)
                    {
                        session.expected_shutdown = true;
                    }
                    true
                }
            };
            if accepted {
                let sup_bg = Arc::clone(sup);
                tokio::spawn(async move {
                    handle_quit_standby(sup_bg, session_id).await;
                });
            }
        }
    }
}
