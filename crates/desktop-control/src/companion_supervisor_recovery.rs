//! Shutdown, uninstall, recording HUD-clear barrier, scoped `TogglePlugin`
//! execution, Standby exit, and bounded crash recovery for
//! [`NativeSurfaceSupervisor`].

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agistack_desktop_surface_protocol::{
    AssistantNoteKind, HostToUiMessage, HudMode, OverlayPrimitive, ShutdownReason,
};
use serde_json::json;
use tokio::sync::oneshot;

use crate::bridge_client::SurfaceBridgeNotification;
use crate::companion_supervisor::NativeSurfaceSupervisor;
use crate::companion_supervisor_state::{cancel_consents_matching, update_snapshot_active};

impl NativeSurfaceSupervisor {
    /// Shuts down and reaps the companion on plugin uninstall (from either
    /// Active or Standby), releasing the singleton lease and notifying
    /// `aux_bridge` (`companion_alive = false`).
    pub async fn on_plugin_uninstalled(&self, plugin_id: &str) {
        self.cancel_recovery_for_plugin(plugin_id);
        let _lifecycle = self.lifecycle_lock.lock().await;
        let had_owner = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.bound_plugin_id.as_deref() != Some(plugin_id) {
                return;
            }
            cancel_consents_matching(&mut st, Some((plugin_id, None)), "plugin_uninstalled");
            st.clear_bound_lease();
            true
        };
        if had_owner {
            self.consent.revoke_plugin(plugin_id);
            self.hud_exclusion.clear();
            self.teardown_session(Some(ShutdownReason::PluginUninstalled))
                .await;
            self.notify_aux_lifecycle(false).await;
        }
    }

    /// Cancels open approvals and clears overlays when a plugin's desktop leases
    /// are revoked (for example on disable or capability revocation).
    pub(crate) fn on_plugin_revoked(&self, plugin_id: &str) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.bound_plugin_id.as_deref() != Some(plugin_id) {
            return;
        }
        cancel_consents_matching(&mut st, Some((plugin_id, None)), "lease_revoked");
        let generation = st
            .active_program
            .as_ref()
            .map(|p| p.generation)
            .unwrap_or(0);
        if let Some(session) = st.active_session.as_ref() {
            session.outbound.push(HostToUiMessage::OverlayUpdate {
                generation,
                display_bounds: Vec::new(),
                primitives: vec![OverlayPrimitive::Clear { id: None }],
            });
        }
    }

    /// Synchronously clears transient HUD transcripts before screen recording
    /// frame 0 via `HudClearForRecordingRequest` / `HudClearForRecordingAck`.
    pub async fn request_hud_clear_for_recording(&self, timeout: Duration) -> Result<(), String> {
        let seq = self.next_clear_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let (tx, rx) = oneshot::channel();
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(outbound) = st.active_session.as_ref().map(|s| s.outbound.clone()) else {
                return Ok(());
            };
            if !st.enabled {
                return Ok(());
            }
            st.pending_recording_clears.insert(seq, tx);
            outbound.push(HostToUiMessage::HudClearForRecordingRequest { seq });
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err("companion disconnected before acknowledging HUD clear".into()),
            Err(_) => {
                self.state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .pending_recording_clears
                    .remove(&seq);
                Err(format!(
                    "hud_clear_timeout: companion did not acknowledge recording clear within {}ms",
                    timeout.as_millis()
                ))
            }
        }
    }

    /// Cleanly terminates any supervised companion (`Shutdown { reason: HostExit }`)
    /// and removes the local IPC socket on Host exit.
    pub async fn shutdown(&self) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.shutting_down = true;
            cancel_consents_matching(&mut st, None, "host_exit");
            st.pending_recording_clears.clear();
            self.recovery_abort_seq.fetch_add(1, Ordering::SeqCst);
        }
        self.shutdown_notify.notify_waiters();

        let _lifecycle = self.lifecycle_lock.lock().await;
        let had_session = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_session
            .is_some();
        self.hud_exclusion.clear();
        self.teardown_session(Some(ShutdownReason::HostExit)).await;
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.clear_bound_lease();
        }
        self.listener
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if had_session {
            self.notify_aux_lifecycle(false).await;
        }
    }
}

pub(crate) async fn handle_scoped_toggle(
    sup: Arc<NativeSurfaceSupervisor>,
    enabled: bool,
    expected_patch_revision: Option<u64>,
) {
    let bound_plugin_id = sup
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .bound_plugin_id
        .clone();
    let Some(plugin_id) = bound_plugin_id else {
        return;
    };
    let callback = sup
        .toggle_callback
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let Some(cb) = callback else {
        push_toggle_rejection(&sup, "toggle callback unavailable".into(), None);
        return;
    };

    match cb
        .toggle_bound_plugin(&plugin_id, enabled, expected_patch_revision)
        .await
    {
        Ok(next_rev) => {
            if !enabled {
                sup.apply_standby_with_revision(&plugin_id, next_rev).await;
            } else {
                let _lifecycle = sup.lifecycle_lock.lock().await;
                let mut st = sup.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.bound_plugin_id.as_deref() != Some(plugin_id.as_str()) {
                    return;
                }
                if let Some(rev) = next_rev {
                    st.patch_revision = Some(rev);
                }
                st.enabled = true;
                if let Some(spec) = st.active_program.clone() {
                    let snap = update_snapshot_active(&mut st, &spec);
                    if let Some(session) = st.active_session.as_ref() {
                        session
                            .outbound
                            .push(HostToUiMessage::LifecycleSnapshot(snap));
                    }
                } else {
                    let current_rev = st.patch_revision;
                    if let Some(snap) = st.snapshot.as_mut() {
                        snap.enabled = true;
                        snap.patch_revision = current_rev;
                        snap.standby_notice = None;
                        if snap.mode == HudMode::Standby {
                            snap.mode = HudMode::Idle;
                        }
                        let snap_clone = snap.clone();
                        if let Some(session) = st.active_session.as_ref() {
                            session
                                .outbound
                                .push(HostToUiMessage::LifecycleSnapshot(snap_clone));
                        }
                    }
                }
            }
        }
        Err(err) => {
            let live_revision = cb.current_patch_revision().await;
            push_toggle_rejection(&sup, err, live_revision);
        }
    }
}

fn push_toggle_rejection(sup: &NativeSurfaceSupervisor, err: String, live_revision: Option<u64>) {
    let mut st = sup.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(rev) = live_revision {
        st.patch_revision = Some(rev);
        if let Some(snap) = st.snapshot.as_mut() {
            snap.patch_revision = Some(rev);
        }
    }
    let Some(session) = st.active_session.as_ref() else {
        return;
    };
    if let Some(mut snap) = st.snapshot.clone() {
        snap.standby_notice = Some(err.clone());
        session
            .outbound
            .push(HostToUiMessage::LifecycleSnapshot(snap));
    }
    let generation = st
        .active_program
        .as_ref()
        .map(|p| p.generation)
        .unwrap_or(0);
    session.outbound.push(HostToUiMessage::AssistantNoteUpdate {
        generation,
        kind: AssistantNoteKind::Trouble,
        code: Some("toggle_rejected".into()),
        message: err,
        needs_hand: false,
    });
}

pub(crate) async fn handle_quit_standby(sup: Arc<NativeSurfaceSupervisor>, session_id: u64) {
    let _lifecycle = sup.lifecycle_lock.lock().await;
    let should_teardown = {
        let mut st = sup.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.enabled
            || st
                .active_session
                .as_ref()
                .is_none_or(|s| s.session_id != session_id)
        {
            false
        } else {
            st.clear_bound_lease();
            true
        }
    };
    if should_teardown {
        sup.hud_exclusion.clear();
        sup.teardown_session(Some(ShutdownReason::HostExit)).await;
        sup.notify_aux_lifecycle(false).await;
    }
}

pub(crate) async fn handle_session_disconnect(sup: Arc<NativeSurfaceSupervisor>, session_id: u64) {
    // Immediate safety cleanup BEFORE waiting on lifecycle_lock.
    let (was_enabled, bound_plugin, dead_session, my_seq) = {
        let mut st = sup.state.lock().unwrap_or_else(|e| e.into_inner());
        let matches = st
            .active_session
            .as_ref()
            .is_some_and(|s| s.session_id == session_id);
        if !matches {
            return;
        }
        let expected = st.shutting_down
            || st
                .active_session
                .as_ref()
                .is_some_and(|s| s.expected_shutdown);
        if expected {
            return;
        }
        let dead = st.active_session.take();
        let was_enabled = st.enabled;
        let bound_plugin = st.bound_plugin_id.clone();
        let my_seq = sup.recovery_abort_seq.load(Ordering::SeqCst);
        cancel_consents_matching(&mut st, None, "companion_crashed");
        st.pending_recording_clears.clear();
        if !was_enabled {
            // Companion died while disabled in Standby: release singleton lease cleanly.
            st.clear_bound_lease();
        }
        (was_enabled, bound_plugin, dead, my_seq)
    };

    sup.hud_exclusion.clear();

    if was_enabled {
        if let Some(pid) = bound_plugin.as_deref() {
            sup.consent.revoke_plugin(pid);
        }
        let new_epoch = sup.arbiter.bump_epoch();
        let _ = sup.notifications.send(SurfaceBridgeNotification {
            method: "epoch.bump".into(),
            params: json!({
                "reason": "companion_crashed",
                "epoch": new_epoch,
                "plugin_id": bound_plugin,
            }),
        });
        release_modifiers_and_stop_playback(&sup).await;
    }

    if let Some(session) = dead_session {
        session.outbound.close();
        if let Some(w) = session.writer_abort {
            w.abort();
        }
        if let Some(r) = session.reader_abort {
            r.abort();
        }
        let _ = session.process.terminate().await;
    }

    if !was_enabled {
        sup.notify_aux_lifecycle(false).await;
        return;
    }

    // Bounded crash recovery (3 restarts per 300s window). Never hold `lifecycle_lock`
    // across backoff sleeps so disable/uninstall/shutdown return immediately.
    loop {
        let next_step = {
            let mut st = sup.state.lock().unwrap_or_else(|e| e.into_inner());
            if sup.recovery_abort_seq.load(Ordering::SeqCst) != my_seq
                || st.shutting_down
                || !st.enabled
                || st.active_session.is_some()
            {
                return;
            }
            let Some(program) = st.active_program.clone() else {
                return;
            };
            let now = Instant::now();
            while let Some(&front) = st.restart_timestamps.front() {
                if now.saturating_duration_since(front) >= sup.config.restart_window {
                    st.restart_timestamps.pop_front();
                } else {
                    break;
                }
            }
            if st.restart_timestamps.len() >= sup.config.max_restarts {
                None
            } else {
                let attempt_idx = st.restart_timestamps.len();
                st.restart_timestamps.push_back(now);
                let backoff = sup
                    .config
                    .restart_backoff
                    .get(attempt_idx)
                    .copied()
                    .or_else(|| sup.config.restart_backoff.last().copied())
                    .unwrap_or(Duration::from_secs(2));
                Some((program, backoff))
            }
        };

        let Some((program, backoff)) = next_step else {
            tracing::error!(
                max_restarts = sup.config.max_restarts,
                "native companion restart budget exhausted; notifying aux shell companion_alive=false"
            );
            if sup.recovery_abort_seq.load(Ordering::SeqCst) == my_seq {
                sup.notify_aux_lifecycle(false).await;
            }
            return;
        };

        let cancel = sup.shutdown_notify.notified();
        tokio::pin!(cancel);
        cancel.as_mut().enable();
        if sup.recovery_abort_seq.load(Ordering::SeqCst) != my_seq {
            return;
        }
        tokio::select! {
            biased;
            _ = &mut cancel => {
                if sup.recovery_abort_seq.load(Ordering::SeqCst) != my_seq {
                    return;
                }
            }
            _ = tokio::time::sleep(backoff) => {}
        }

        let _lifecycle = sup.lifecycle_lock.lock().await;
        let still_needed = {
            let st = sup.state.lock().unwrap_or_else(|e| e.into_inner());
            sup.recovery_abort_seq.load(Ordering::SeqCst) == my_seq
                && !st.shutting_down
                && st.enabled
                && st.active_session.is_none()
        };
        if !still_needed {
            return;
        }

        match sup.spawn_and_handshake(program, true, Some(my_seq)).await {
            Ok(()) => return,
            Err(err) if err == "companion_recovery_cancelled" => return,
            Err(err) => {
                tracing::warn!(error = %err, "native companion crash respawn failed");
            }
        }
    }
}

pub(crate) async fn release_modifiers_and_stop_playback(sup: &Arc<NativeSurfaceSupervisor>) {
    let sup_audio = Arc::clone(sup);
    let audio_stop = tokio::task::spawn_blocking(move || {
        sup_audio.stop_native_audio_now();
    });
    let driver = sup.driver.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(driver) = driver {
        let _ = driver.release_all_modifiers().await;
    }
    let _ = audio_stop.await;
}
