//! Protected-entry (password / secure text field) detection state and
//! fail-closed manual-handoff enforcement for [`crate::DesktopControlPort`].

use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use agistack_runtime::DesktopLeaseScope;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::arbiter::DesktopHardwareArbiter;
use crate::consent::{AudioMuteGuard, ConsentTokenRegistry};
use crate::driver::{filter_password_controls, CapturedFrame, DesktopNativeDriver};
use crate::port::DesktopControlPort;

/// Explicit error code returned when automation refuses to type into or capture
/// a focused password / protected entry control.
pub const PROTECTED_ENTRY_MANUAL_HANDOFF: &str = "protected_entry_manual_handoff";

const PROTECTED_HANDOFF_HUD_TIMEOUT: Duration = Duration::from_millis(250);
const PROTECTED_MUTE_POLL_INTERVAL: Duration = Duration::from_millis(25);
const PROTECTED_MUTE_MAX_WATCH: Duration = Duration::from_secs(300);

struct ProtectedMuteInner {
    generation: u64,
    guard: Option<AudioMuteGuard>,
    watcher: Option<tokio::task::AbortHandle>,
}

/// Holds the active [`AudioMuteGuard`] across a protected-entry manual handoff
/// until keyboard focus leaves the password field, `DesktopEpoch` advances, or
/// [`DesktopControlPort`] drops.
pub(crate) struct ProtectedEntryMuteSlot {
    inner: StdMutex<ProtectedMuteInner>,
}

impl ProtectedEntryMuteSlot {
    pub(crate) fn new() -> Self {
        Self {
            inner: StdMutex::new(ProtectedMuteInner {
                generation: 0,
                guard: None,
                watcher: None,
            }),
        }
    }

    pub(crate) fn engage(
        self: &Arc<Self>,
        consent: &Arc<ConsentTokenRegistry>,
        driver: &Arc<dyn DesktopNativeDriver>,
        arbiter: &Arc<DesktopHardwareArbiter>,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.guard.is_none() {
            inner.generation = inner.generation.saturating_add(1);
            inner.guard = Some(consent.acquire_audio_mute());
        }
        let watcher_running = inner
            .watcher
            .as_ref()
            .is_some_and(|handle| !handle.is_finished());
        if watcher_running {
            return;
        }
        let generation = inner.generation;
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let slot_weak = Arc::downgrade(self);
            let drv = Arc::clone(driver);
            let mut epoch_rx = arbiter.subscribe_epoch();
            let start_epoch = *epoch_rx.borrow_and_update();
            let started = Instant::now();
            let handle = rt.spawn(async move {
                loop {
                    tokio::select! {
                        biased;
                        changed = epoch_rx.changed() => {
                            if changed.is_err() || *epoch_rx.borrow_and_update() != start_epoch {
                                break;
                            }
                        }
                        () = tokio::time::sleep(PROTECTED_MUTE_POLL_INTERVAL) => {
                            let Some(slot) = slot_weak.upgrade() else {
                                return;
                            };
                            if started.elapsed() >= PROTECTED_MUTE_MAX_WATCH {
                                slot.release_if_generation(generation);
                                return;
                            }
                            if !drv.protected_entry_state().await.is_protected() {
                                slot.release_if_generation(generation);
                                return;
                            }
                        }
                    }
                }
                if let Some(slot) = slot_weak.upgrade() {
                    slot.release_if_generation(generation);
                }
            });
            inner.watcher = Some(handle.abort_handle());
        }
    }

    fn release_if_generation(&self, expected_generation: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.generation == expected_generation {
            inner.guard = None;
            inner.watcher = None;
        }
    }

    pub(crate) fn clear(&self) {
        let (guard, watcher) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.generation = inner.generation.saturating_add(1);
            (inner.guard.take(), inner.watcher.take())
        };
        if let Some(handle) = watcher {
            handle.abort();
        }
        drop(guard);
    }
}

impl Drop for ProtectedEntryMuteSlot {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Native OS probe result describing whether keyboard focus currently sits on a
/// protected / password entry control.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtectedEntryState {
    /// Accessibility/OS probe verified that the focused control is not a
    /// password or secure-input field.
    Clear,
    /// Focused control is a password / secure-input field; automation must
    /// refuse typing/capture and hand off manually to the user.
    Protected,
    /// Accessibility bus/service is reachable, but no focused control could be
    /// identified deterministically.
    UnknownFocus,
    /// OS accessibility or secure-input probing is unavailable in the current
    /// environment.
    #[default]
    Unavailable,
}

impl ProtectedEntryState {
    /// Returns `true` strictly when a focused protected/password entry is detected.
    pub const fn is_protected(self) -> bool {
        matches!(self, Self::Protected)
    }

    /// Returns the canonical snake_case wire label for diagnostics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Clear => "clear",
            Self::Protected => "protected",
            Self::UnknownFocus => "unknown_focus",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Formats the canonical fail-closed error string for protected-entry refusal.
pub fn protected_entry_error(operation: &str) -> String {
    format!(
        "{PROTECTED_ENTRY_MANUAL_HANDOFF}: focused password or protected entry field blocks '{operation}'; manual handoff required"
    )
}

impl DesktopControlPort {
    /// Engages a persistent [`crate::AudioMuteGuard`] held for the duration of
    /// manual password entry, flushes active audio playback, and best-effort
    /// emits a HUD trouble handoff indicator so passwords/secrets are entered
    /// manually without automation typing or screen capture.
    pub(crate) async fn notify_protected_entry_handoff(
        &self,
        scope: &DesktopLeaseScope,
        operation: &str,
    ) {
        self.protected_entry_mute
            .engage(&self.consent, &self.driver, &self.arbiter);
        self.audio.stop_and_flush_all_playback();
        if self.bridge.is_connected() {
            let _ = tokio::time::timeout(
                PROTECTED_HANDOFF_HUD_TIMEOUT,
                self.bridge.request(
                    "surface.publish_hud_note",
                    Some(scope),
                    json!({
                        "kind": "trouble",
                        "code": PROTECTED_ENTRY_MANUAL_HANDOFF,
                        "message": format!(
                            "Protected password field is focused; manual input required ({operation})."
                        ),
                        "needs_hand": true,
                    }),
                ),
            )
            .await;
        }
    }

    /// Probes [`crate::DesktopNativeDriver::protected_entry_state`] and fails
    /// closed with [`PROTECTED_ENTRY_MANUAL_HANDOFF`] whenever focus sits on a
    /// protected/password entry control.
    pub(crate) async fn enforce_protected_entry(
        &self,
        scope: &DesktopLeaseScope,
        operation: &str,
    ) -> Result<(), String> {
        if self.driver.protected_entry_state().await.is_protected() {
            self.notify_protected_entry_handoff(scope, operation).await;
            return Err(protected_entry_error(operation));
        }
        self.protected_entry_mute.clear();
        Ok(())
    }

    pub(crate) async fn inspect_active_controls_with_protected_state(
        &self,
        window_id: Option<&str>,
        max_depth: Option<u32>,
    ) -> Result<Value, String> {
        let nodes = self.driver.active_controls(window_id, max_depth).await?;
        let protected_state = self.driver.protected_entry_state().await;
        if !protected_state.is_protected() {
            self.protected_entry_mute.clear();
        }
        let focused_is_password = nodes
            .iter()
            .any(|node| node.focused && crate::driver::is_password_control(node))
            || protected_state.is_protected();
        Ok(json!({
            "controls": filter_password_controls(nodes),
            "focused_is_password": focused_is_password,
            "protected_entry_state": protected_state,
        }))
    }

    pub(crate) async fn resolve_effective_capture_window(
        &self,
        requested_window_id: Option<&str>,
    ) -> Result<Option<String>, String> {
        let locked = self.driver.window_lock_state().await?.locked_window_id;
        match (locked, requested_window_id) {
            (Some(lock_id), Some(req_id)) if req_id != lock_id => Err(format!(
                "window_lock_violation: requested capture window '{req_id}' does not match locked window '{lock_id}'"
            )),
            (Some(lock_id), _) => Ok(Some(lock_id)),
            (None, req) => Ok(req.map(str::to_owned)),
        }
    }

    pub(crate) async fn capture_frame_with_fallback(
        &self,
        scope: &DesktopLeaseScope,
        display_id: Option<&str>,
        window_id: Option<&str>,
        max_width: Option<u32>,
        format: Option<&str>,
    ) -> Result<CapturedFrame, String> {
        self.enforce_protected_entry(scope, "capture").await?;
        let effective_window = self.resolve_effective_capture_window(window_id).await?;
        let effective_window_ref = effective_window.as_deref();
        match self
            .driver
            .capture_frame(display_id, effective_window_ref, max_width, format)
            .await
        {
            Ok(frame) => Ok(frame),
            Err(native_err)
                if self.bridge.is_connected()
                    && !native_err.contains("experimental_backend_restricted")
                    && !native_err.contains("window_lock_violation")
                    && !native_err.contains(PROTECTED_ENTRY_MANUAL_HANDOFF) =>
            {
                let bridge_display_id = match (effective_window_ref, display_id) {
                    (None, Some(did)) => match self.resolve_bridge_display_id(scope, did).await {
                        Ok(resolved) => Some(resolved),
                        Err(err) if is_bridge_method_unavailable(&err) => return Err(native_err),
                        Err(err) => return Err(err),
                    },
                    _ => display_id.map(str::to_owned),
                };
                let raw = self
                    .bridge
                    .request(
                        "capture.frame",
                        Some(scope),
                        json!({
                            "display_id": bridge_display_id,
                            "window_id": effective_window_ref,
                            "max_width": max_width,
                            "format": format,
                        }),
                    )
                    .await
                    .map_err(|bridge_err| {
                        if is_bridge_method_unavailable(&bridge_err) {
                            native_err.clone()
                        } else {
                            format!(
                                "native capture failed ({native_err}); bridge failed ({bridge_err})"
                            )
                        }
                    })?;
                serde_json::from_value(raw)
                    .map_err(|e| format!("invalid bridge capture.frame payload: {e}"))
            }
            Err(native_err) => Err(native_err),
        }
    }
}

/// Returns `true` when the Electron Aux Bridge is unconfigured/disconnected or
/// responded with JSON-RPC `-32601` for a removed legacy `capture.*` handler.
pub(crate) fn is_bridge_method_unavailable(err: &str) -> bool {
    (err.starts_with("Method '")
        && (err.ends_with("' not found") || err.ends_with("' is not available")))
        || err == "desktop surface bridge is not configured"
        || err == "desktop surface bridge is not connected"
        || err == "desktop surface bridge client is shut down"
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use agistack_runtime::{
        DesktopInputRequest, DesktopInspectRequest, DesktopLeaseScope, PrincipalContext,
        ScopedDesktopPort,
    };
    use serde_json::json;

    use super::*;
    use crate::arbiter::DesktopHardwareArbiter;
    use crate::bridge_client::FakeSurfaceBridge;
    use crate::consent::ConsentTokenRegistry;
    use crate::driver::DesktopNativeDriver;
    use crate::driver_fake::FakeDesktopDriver;
    use crate::port::DesktopControlPort;

    fn test_scope() -> DesktopLeaseScope {
        DesktopLeaseScope {
            plugin_id: "agistack.opensky".into(),
            generation: 1,
            lease_id: "lease-protected-1".into(),
        }
    }

    #[tokio::test]
    async fn protected_entry_blocks_typing_and_capture_with_manual_handoff() {
        let arbiter = Arc::new(DesktopHardwareArbiter::new());
        let consent = Arc::new(ConsentTokenRegistry::new());
        let driver = Arc::new(FakeDesktopDriver::new());
        let bridge = Arc::new(FakeSurfaceBridge::new());
        let muted_during_hud_note = Arc::new(AtomicBool::new(false));

        let consent_for_hook = Arc::clone(&consent);
        let muted_flag = Arc::clone(&muted_during_hud_note);
        bridge.set_handler(Arc::new(move |method, _scope, _params| {
            if method == "surface.publish_hud_note" && consent_for_hook.audio_muted() {
                muted_flag.store(true, Ordering::SeqCst);
            }
            Ok(json!({ "ok": true }))
        }));

        let port = DesktopControlPort::new(
            Arc::clone(&arbiter),
            Arc::clone(&consent),
            Arc::clone(&driver) as Arc<dyn DesktopNativeDriver>,
            Arc::clone(&bridge) as Arc<dyn crate::bridge_client::SurfaceBridgeTransport>,
        );
        let principal = PrincipalContext::local_desktop();

        driver.set_protected_entry_state(ProtectedEntryState::Protected);
        let mute_epoch_before = consent.audio_mute_epoch();

        // 1. TypeText must fail closed without typing anything.
        let type_resp = port
            .input_call(
                &principal,
                test_scope(),
                DesktopInputRequest::TypeText {
                    text: "super-secret-password".into(),
                },
            )
            .await
            .unwrap();
        assert!(
            !type_resp.ok,
            "TypeText must fail closed on protected entry"
        );
        assert!(
            type_resp
                .error
                .as_deref()
                .unwrap_or("")
                .contains(PROTECTED_ENTRY_MANUAL_HANDOFF),
            "expected protected_entry_manual_handoff, got: {:?}",
            type_resp.error
        );
        assert!(
            driver.recorded_actions().is_empty(),
            "driver must receive zero typing actions on protected entry"
        );
        assert!(
            muted_during_hud_note.load(Ordering::SeqCst),
            "AudioMuteGuard must be engaged while emitting HUD handoff note"
        );
        assert!(
            consent.audio_mute_epoch() > mute_epoch_before,
            "audio_mute_epoch must advance to purge buffered audio frames"
        );
        assert!(
            consent.audio_muted(),
            "AudioMuteGuard must remain held AFTER blocked call returns while focus stays Protected"
        );
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(
            consent.audio_muted(),
            "AudioMuteGuard must remain held across watcher ticks while focus stays Protected"
        );

        let hud_notes: Vec<_> = bridge
            .recorded_calls()
            .into_iter()
            .filter(|c| c.method == "surface.publish_hud_note")
            .collect();
        assert!(
            !hud_notes.is_empty(),
            "protected entry refusal must emit a HUD handoff note"
        );
        assert_eq!(hud_notes[0].params["kind"], "trouble");
        assert_eq!(hud_notes[0].params["code"], PROTECTED_ENTRY_MANUAL_HANDOFF);
        assert_eq!(hud_notes[0].params["needs_hand"], true);

        // 2. KeyPress, KeyCombo, and clipboard_paste must fail closed.
        let key_resp = port
            .input_call(
                &principal,
                test_scope(),
                DesktopInputRequest::KeyPress {
                    key: "Return".into(),
                    modifiers: vec![],
                },
            )
            .await
            .unwrap();
        assert!(!key_resp.ok);
        assert!(key_resp
            .error
            .as_deref()
            .unwrap_or("")
            .contains(PROTECTED_ENTRY_MANUAL_HANDOFF));

        let combo_resp = port
            .input_call(
                &principal,
                test_scope(),
                DesktopInputRequest::KeyCombo {
                    keys: vec!["Control".into(), "v".into()],
                },
            )
            .await
            .unwrap();
        assert!(!combo_resp.ok);
        assert!(combo_resp
            .error
            .as_deref()
            .unwrap_or("")
            .contains(PROTECTED_ENTRY_MANUAL_HANDOFF));

        let paste_err = port
            .clipboard_paste(&test_scope(), "secret")
            .await
            .expect_err("clipboard_paste must fail closed on protected entry");
        assert!(paste_err.contains(PROTECTED_ENTRY_MANUAL_HANDOFF));
        assert!(driver.recorded_actions().is_empty());

        // 3. CaptureFrame and CaptureCrop must fail closed without falling back to bridge.
        let bridge_capture_before = bridge
            .recorded_calls()
            .iter()
            .filter(|c| c.method == "capture.frame")
            .count();
        let cap_resp = port
            .inspect_call(
                &principal,
                test_scope(),
                DesktopInspectRequest::CaptureFrame {
                    display_id: None,
                    window_id: None,
                    max_width: None,
                    format: Some("png".into()),
                },
            )
            .await
            .unwrap();
        assert!(
            !cap_resp.ok,
            "CaptureFrame must fail closed on protected entry"
        );
        assert!(cap_resp
            .error
            .as_deref()
            .unwrap_or("")
            .contains(PROTECTED_ENTRY_MANUAL_HANDOFF));

        let crop_resp = port
            .inspect_call(
                &principal,
                test_scope(),
                DesktopInspectRequest::CaptureCrop {
                    x: 0.0,
                    y: 0.0,
                    width: 16.0,
                    height: 16.0,
                    display_id: None,
                    window_id: None,
                    format: Some("png".into()),
                },
            )
            .await
            .unwrap();
        assert!(
            !crop_resp.ok,
            "CaptureCrop must fail closed on protected entry"
        );
        assert!(crop_resp
            .error
            .as_deref()
            .unwrap_or("")
            .contains(PROTECTED_ENTRY_MANUAL_HANDOFF));

        let bridge_capture_after = bridge
            .recorded_calls()
            .iter()
            .filter(|c| c.method == "capture.frame")
            .count();
        assert_eq!(
            bridge_capture_before, bridge_capture_after,
            "protected entry refusal must never fall back to bridge capture"
        );

        // 4. Leaving Protected -> Clear releases AudioMuteGuard automatically via watcher.
        driver.set_protected_entry_state(ProtectedEntryState::Clear);
        let deadline = Instant::now() + Duration::from_secs(1);
        while consent.audio_muted() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !consent.audio_muted(),
            "AudioMuteGuard must release automatically once focus returns to Clear"
        );

        // 5. DesktopEpoch bump releases a held ProtectedEntry AudioMuteGuard automatically.
        driver.set_protected_entry_state(ProtectedEntryState::Protected);
        let blocked_again = port
            .inspect_call(
                &principal,
                test_scope(),
                DesktopInspectRequest::CaptureFrame {
                    display_id: None,
                    window_id: None,
                    max_width: None,
                    format: Some("png".into()),
                },
            )
            .await
            .unwrap();
        assert!(!blocked_again.ok);
        assert!(consent.audio_muted());
        arbiter.bump_epoch();
        let epoch_deadline = Instant::now() + Duration::from_secs(1);
        while consent.audio_muted() && Instant::now() < epoch_deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !consent.audio_muted(),
            "DesktopEpoch bump must release ProtectedEntry AudioMuteGuard"
        );

        // 6. Non-protected states (Clear, UnknownFocus, Unavailable) remain allowed.
        for state in [
            ProtectedEntryState::Clear,
            ProtectedEntryState::UnknownFocus,
            ProtectedEntryState::Unavailable,
        ] {
            driver.set_protected_entry_state(state);
            let ok_type = port
                .input_call(
                    &principal,
                    test_scope(),
                    DesktopInputRequest::TypeText { text: "ok".into() },
                )
                .await
                .unwrap();
            assert!(ok_type.ok, "state {state:?} must allow TypeText");
            let ok_cap = port
                .inspect_call(
                    &principal,
                    test_scope(),
                    DesktopInspectRequest::CaptureFrame {
                        display_id: None,
                        window_id: None,
                        max_width: None,
                        format: Some("png".into()),
                    },
                )
                .await
                .unwrap();
            assert!(ok_cap.ok, "state {state:?} must allow CaptureFrame");
        }

        // 7. Dropping DesktopControlPort while Protected releases AudioMuteGuard immediately.
        driver.set_protected_entry_state(ProtectedEntryState::Protected);
        let blocked_before_drop = port
            .input_call(
                &principal,
                test_scope(),
                DesktopInputRequest::KeyPress {
                    key: "a".into(),
                    modifiers: vec![],
                },
            )
            .await
            .unwrap();
        assert!(!blocked_before_drop.ok);
        assert!(consent.audio_muted());
        drop(port);
        assert!(
            !consent.audio_muted(),
            "dropping DesktopControlPort must release ProtectedEntry AudioMuteGuard"
        );
    }

    #[tokio::test]
    async fn bridge_method_unavailable_preserves_native_result_for_removed_capture_handlers() {
        assert!(is_bridge_method_unavailable(
            "Method 'capture.displays' not found"
        ));
        assert!(is_bridge_method_unavailable(
            "Method 'capture.frame' is not available"
        ));
        assert!(is_bridge_method_unavailable(
            "desktop surface bridge is not configured"
        ));
        assert!(is_bridge_method_unavailable(
            "desktop surface bridge is not connected"
        ));
        assert!(is_bridge_method_unavailable(
            "desktop surface bridge client is shut down"
        ));
        assert!(!is_bridge_method_unavailable(
            "Requested capture source not found"
        ));

        for bridge_err in [
            "Method 'capture.windows' not found",
            "desktop surface bridge is not configured",
            "desktop surface bridge is not connected",
        ] {
            let arbiter = Arc::new(DesktopHardwareArbiter::new());
            let consent = Arc::new(ConsentTokenRegistry::new());
            let driver = Arc::new(FakeDesktopDriver::new());
            driver.set_windows(Vec::new());
            let bridge = Arc::new(FakeSurfaceBridge::new());
            let err_msg = bridge_err.to_owned();
            bridge.set_handler(Arc::new(move |_method, _scope, _params| {
                Err(err_msg.clone())
            }));

            let port = DesktopControlPort::new(
                arbiter,
                consent,
                driver as Arc<dyn DesktopNativeDriver>,
                bridge as Arc<dyn crate::bridge_client::SurfaceBridgeTransport>,
            );
            let principal = PrincipalContext::local_desktop();

            let disp = port
                .inspect_call(&principal, test_scope(), DesktopInspectRequest::Displays)
                .await
                .unwrap();
            assert!(
                disp.ok,
                "Displays must succeed under bridge error '{bridge_err}': {:?}",
                disp.error
            );
            let wins = port
                .inspect_call(
                    &principal,
                    test_scope(),
                    DesktopInspectRequest::Windows {
                        include_minimized: false,
                    },
                )
                .await
                .unwrap();
            assert!(
                wins.ok,
                "Empty native Windows list must stay Ok([]) under bridge error '{bridge_err}': {:?}",
                wins.error
            );
            assert_eq!(wins.data["windows"], json!([]));
            let diag = port
                .inspect_call(&principal, test_scope(), DesktopInspectRequest::Diagnostics)
                .await
                .unwrap();
            assert!(
                diag.ok,
                "Diagnostics must succeed under bridge error '{bridge_err}': {:?}",
                diag.error
            );
            assert!(diag.data["bridge_permissions"].is_null());
        }
    }
}
