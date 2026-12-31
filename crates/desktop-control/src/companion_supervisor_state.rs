//! Internal supervisor state types and pure `LifecycleSnapshot` / consent-map
//! helpers for [`crate::NativeSurfaceSupervisor`].

use std::any::Any;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use agistack_desktop_surface_protocol::{
    CaptureExclusionMode, CoalescingOutboundSender, HostToUiMessage, HudMode, LifecycleSnapshot,
    UiSurfaceCapabilities,
};
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tokio::task::AbortHandle;

use crate::companion_process::CompanionProcessHandle;
use crate::consent::ConsentTokenRegistry;
use crate::hud_exclusion::HudExclusionRegistry;

#[derive(Clone)]
pub(crate) struct CompanionProgramSpec {
    pub(crate) plugin_id: String,
    pub(crate) generation: u64,
    pub(crate) program_path: PathBuf,
    pub(crate) program_sha256: String,
    pub(crate) locale: String,
    pub(crate) _artifact_guard: Option<Arc<dyn Any + Send + Sync>>,
}

pub(crate) struct ActiveCompanionSession {
    pub(crate) session_id: u64,
    pub(crate) outbound: CoalescingOutboundSender,
    pub(crate) process: Arc<dyn CompanionProcessHandle>,
    pub(crate) capabilities: UiSurfaceCapabilities,
    pub(crate) expected_shutdown: bool,
    pub(crate) reader_abort: Option<AbortHandle>,
    pub(crate) writer_abort: Option<AbortHandle>,
    pub(crate) watcher_abort: Option<AbortHandle>,
}

pub(crate) struct PendingConsentEntry {
    pub(crate) plugin_id: String,
    pub(crate) generation: u64,
    pub(crate) epoch_at_open: u64,
    pub(crate) opened_at: Instant,
    pub(crate) requires_scroll: bool,
    pub(crate) tx: oneshot::Sender<Result<Value, String>>,
}

#[derive(Default)]
pub(crate) struct SupervisorState {
    pub(crate) bound_plugin_id: Option<String>,
    pub(crate) active_program: Option<CompanionProgramSpec>,
    pub(crate) pending_replacement: Option<CompanionProgramSpec>,
    pub(crate) enabled: bool,
    pub(crate) patch_revision: Option<u64>,
    pub(crate) snapshot: Option<LifecycleSnapshot>,
    pub(crate) active_session: Option<ActiveCompanionSession>,
    pub(crate) pending_consents: HashMap<String, PendingConsentEntry>,
    pub(crate) pending_recording_clears: HashMap<u64, oneshot::Sender<()>>,
    pub(crate) restart_timestamps: VecDeque<Instant>,
    pub(crate) shutting_down: bool,
}

impl SupervisorState {
    /// Clears all bound-plugin lease and snapshot state (used when releasing the
    /// desktop-singleton lease on uninstall, Standby exit/crash, or disabled-dead
    /// cleanup).
    pub(crate) fn clear_bound_lease(&mut self) {
        self.bound_plugin_id = None;
        self.active_program = None;
        self.pending_replacement = None;
        self.snapshot = None;
        self.enabled = false;
        self.restart_timestamps.clear();
        self.pending_recording_clears.clear();
    }
}

pub(crate) fn handshake_timeout_err(saw_bad_nonce: bool) -> String {
    if saw_bad_nonce {
        "companion_auth_failed: rejected invalid handshake nonce".into()
    } else {
        "companion_handshake_timeout: companion did not complete Hello handshake".into()
    }
}

pub(crate) fn update_snapshot_active(
    st: &mut SupervisorState,
    spec: &CompanionProgramSpec,
) -> LifecycleSnapshot {
    let mut snap = st.snapshot.clone().unwrap_or_else(|| LifecycleSnapshot {
        plugin_id: spec.plugin_id.clone(),
        installed: true,
        enabled: true,
        generation: Some(spec.generation),
        mode: HudMode::Idle,
        voice_active: false,
        voice_muted: false,
        sharing: None,
        realtime_available: false,
        model_available: false,
        window_locked: false,
        locked_window_title: None,
        hotkey: None,
        locale: spec.locale.clone(),
        show_overlay_marks: true,
        patch_revision: st.patch_revision,
        standby_notice: None,
    });
    snap.plugin_id = spec.plugin_id.clone();
    snap.installed = true;
    snap.enabled = true;
    snap.generation = Some(spec.generation);
    snap.locale = spec.locale.clone();
    snap.patch_revision = st.patch_revision;
    snap.standby_notice = None;
    if snap.mode == HudMode::Standby {
        snap.mode = HudMode::Idle;
    }
    st.snapshot = Some(snap.clone());
    snap
}

pub(crate) fn build_standby_snapshot(
    st: &mut SupervisorState,
    plugin_id: &str,
) -> LifecycleSnapshot {
    let locale = st
        .snapshot
        .as_ref()
        .map(|s| s.locale.clone())
        .or_else(|| st.active_program.as_ref().map(|p| p.locale.clone()))
        .unwrap_or_else(|| "en".into());
    let snap = LifecycleSnapshot {
        plugin_id: plugin_id.to_owned(),
        installed: true,
        enabled: false,
        generation: None,
        mode: HudMode::Standby,
        voice_active: false,
        voice_muted: false,
        sharing: None,
        realtime_available: false,
        model_available: false,
        window_locked: false,
        locked_window_title: None,
        hotkey: st.snapshot.as_ref().and_then(|s| s.hotkey.clone()),
        locale,
        show_overlay_marks: false,
        patch_revision: st.patch_revision,
        standby_notice: None,
    };
    st.snapshot = Some(snap.clone());
    snap
}

pub(crate) fn build_hud_snapshot(
    bound_plugin_id: String,
    generation: u64,
    mode: HudMode,
    params: &Value,
    prev_hotkey: Option<String>,
    patch_revision: Option<u64>,
) -> LifecycleSnapshot {
    LifecycleSnapshot {
        plugin_id: bound_plugin_id,
        installed: true,
        enabled: true,
        generation: Some(generation),
        mode,
        voice_active: params
            .get("voice_active")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        sharing: params
            .get("sharing")
            .and_then(Value::as_str)
            .map(str::to_owned),
        voice_muted: params
            .get("voice_muted")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        realtime_available: params
            .get("realtime_available")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        model_available: params
            .get("model_available")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        window_locked: params
            .get("window_locked")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        locked_window_title: params
            .get("locked_window_title")
            .and_then(Value::as_str)
            .map(str::to_owned),
        hotkey: params
            .get("hotkey")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or(prev_hotkey),
        locale: params
            .get("locale")
            .and_then(Value::as_str)
            .unwrap_or("en")
            .to_owned(),
        show_overlay_marks: params
            .get("show_overlay_marks")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        patch_revision,
        standby_notice: None,
    }
}

pub(crate) fn build_query_state_json(
    st: &SupervisorState,
    hud_exclusion: &HudExclusionRegistry,
    consent: &ConsentTokenRegistry,
) -> Value {
    let capabilities = st
        .active_session
        .as_ref()
        .map(|s| s.capabilities.clone())
        .unwrap_or_default();
    let capture_exclusion = hud_exclusion.capture_exclusion_mode();
    json!({
        "connected": st.active_session.is_some(),
        "companion_alive": st.active_session.is_some(),
        "plugin_id": st.bound_plugin_id,
        "enabled": st.enabled,
        "generation": st.active_program.as_ref().map(|p| p.generation),
        "capabilities": capabilities,
        "capture_exclusion": capture_exclusion,
        "capture_exclusion_available": !matches!(capture_exclusion, CaptureExclusionMode::Unavailable),
        "excluded_window_ids": hud_exclusion.window_ids(),
        "audio_muted": consent.audio_muted(),
    })
}

pub(crate) fn cancel_consents_matching(
    st: &mut SupervisorState,
    filter: Option<(&str, Option<u64>)>,
    reason: &str,
) {
    let keys: Vec<String> = st
        .pending_consents
        .iter()
        .filter(|(_, entry)| match filter {
            None => true,
            Some((pid, None)) => entry.plugin_id == pid,
            Some((pid, Some(gen))) => entry.plugin_id == pid && entry.generation == gen,
        })
        .map(|(k, _)| k.clone())
        .collect();

    for key in keys {
        if let Some(entry) = st.pending_consents.remove(&key) {
            if let Some(session) = st.active_session.as_ref() {
                session.outbound.push(HostToUiMessage::ConsentPromptClose {
                    request_id: key,
                    reason: reason.to_owned(),
                });
            }
            let _ = entry
                .tx
                .send(Ok(json!({ "approved": false, "reason": reason })));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StandbyTransition {
    Noop,
    EnteredStandby,
    ReleasedDeadLease,
}

pub(crate) fn transition_to_standby(
    st: &mut SupervisorState,
    plugin_id: &str,
    next_revision: Option<u64>,
) -> StandbyTransition {
    if st.bound_plugin_id.as_deref() != Some(plugin_id) {
        return StandbyTransition::Noop;
    }
    if st.active_session.is_none() {
        cancel_consents_matching(st, Some((plugin_id, None)), "plugin_disabled");
        st.clear_bound_lease();
        return StandbyTransition::ReleasedDeadLease;
    }
    let already_standby = !st.enabled
        && st.pending_consents.is_empty()
        && st.pending_replacement.is_none()
        && next_revision.is_none_or(|rev| st.patch_revision == Some(rev));
    if already_standby {
        return StandbyTransition::Noop;
    }
    st.enabled = false;
    st.pending_replacement = None;
    if let Some(rev) = next_revision {
        st.patch_revision = Some(rev);
    }
    cancel_consents_matching(st, Some((plugin_id, None)), "plugin_disabled");
    let prev_gen = st
        .active_program
        .as_ref()
        .map(|p| p.generation)
        .unwrap_or(0);
    let snap = build_standby_snapshot(st, plugin_id);
    if let Some(session) = st.active_session.as_ref() {
        session.outbound.push(HostToUiMessage::OverlayUpdate {
            generation: prev_gen,
            display_bounds: Vec::new(),
            primitives: vec![agistack_desktop_surface_protocol::OverlayPrimitive::Clear {
                id: None,
            }],
        });
        session
            .outbound
            .push(HostToUiMessage::LifecycleSnapshot(snap));
    }
    StandbyTransition::EnteredStandby
}

pub(crate) struct ConsentDropGuard<'a> {
    pub(crate) state: &'a std::sync::Mutex<SupervisorState>,
    pub(crate) request_id: String,
    pub(crate) armed: bool,
}

impl Drop for ConsentDropGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.pending_consents.remove(&self.request_id).is_some() {
            if let Some(session) = st.active_session.as_ref() {
                session.outbound.push(HostToUiMessage::ConsentPromptClose {
                    request_id: self.request_id.clone(),
                    reason: "cancelled".into(),
                });
            }
        }
    }
}
