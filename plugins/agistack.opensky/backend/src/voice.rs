//! Live multimodal voice session controller for `agistack.opensky` (`in-host` only).
//!
//! Coordinates Host-brokered `llm:realtime` WebSocket sessions (Gemini Live 16kHz /
//! OpenAI Realtime 24kHz) and Host-managed `DesktopAudioStream` mic capture (gated by
//! Host's hard approval mute lock), serializing lifecycle transitions against
//! concurrent starts, stops, model rebinds, and plugin disposal.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use agistack_llm::realtime::{
    RealtimeModelBroker, RealtimeSessionConfig, GEMINI_DEFAULT_AUDIO_SAMPLE_RATE_HZ,
    OPENAI_DEFAULT_AUDIO_SAMPLE_RATE_HZ,
};
use agistack_llm_router_contracts::BoundRealtimeBrokerHandle;
use agistack_opensky_contracts::{
    OpenskyStreamEvent, OpenskyVoiceActionRequest, OpenskyVoiceStatusDto,
};
use agistack_runtime::{DesktopAudioOpenRequest, PrincipalContext, RuntimeError, ScopedHostApi};
use tokio::sync::{mpsc, oneshot, watch, Mutex as AsyncMutex};
use tokio::task::AbortHandle;

use crate::plugin::OpenskyState;
use crate::voice_loop::{
    build_voice_system_prompt, now_ms, run_voice_loop, voice_desktop_tool_declaration,
    VoiceLoopCommand, VoiceLoopContext,
};

const VOICE_STOP_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) const VOICE_STARTUP_CANCELLED_MSG: &str =
    "voice session startup cancelled by stop, model rebind, or plugin disposal";

pub(crate) fn is_voice_startup_cancelled(status: u16, msg: &str) -> bool {
    status == 409 && msg == VOICE_STARTUP_CANCELLED_MSG
}

/// Pre-captured cancellation fence taken before spawning async voice startup so
/// an intervening stop, emergency stop, or realtime rebind invalidates startup
/// even if it runs before the spawned task acquires `lifecycle_lock`.
pub(crate) struct VoiceStartFence {
    startup_cancel_rx: watch::Receiver<u64>,
    startup_seq: u64,
    cancel_epoch: u64,
    rebind_epoch: u64,
}

const SETUP_GUIDANCE_HINT: &str = "Open Settings -> Models -> Realtime Multimodal Model and select Gemini Live or OpenAI Realtime with a saved Vault API key.";
const SETUP_GUIDANCE_MESSAGE: &str = "No Realtime multimodal model is configured. Configure Gemini Live or OpenAI Realtime in Settings -> Models -> Realtime Multimodal Model.";

struct ActiveVoiceSession {
    session_id: String,
    tenant_id: String,
    principal: PrincipalContext,
    provider: String,
    model: String,
    sample_rate_hz: u32,
    state: String,
    muted: bool,
    last_rms: f32,
    cmd_tx: mpsc::Sender<VoiceLoopCommand>,
    abort_handle: AbortHandle,
    done_rx: watch::Receiver<bool>,
}

/// Manages the active live multimodal voice loop for an activated `agistack.opensky` instance.
pub struct LiveVoiceController {
    lifecycle_lock: AsyncMutex<()>,
    rebind_epoch: AtomicU64,
    startup_cancel_tx: watch::Sender<u64>,
    active: StdMutex<Option<ActiveVoiceSession>>,
}

impl Default for LiveVoiceController {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for LiveVoiceController {
    fn drop(&mut self) {
        self.bump_rebind_epoch();
        if let Some(session) = self.active.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = session.cmd_tx.try_send(VoiceLoopCommand::Stop);
            session.abort_handle.abort();
        }
    }
}

impl LiveVoiceController {
    pub fn new() -> Self {
        let (startup_cancel_tx, _) = watch::channel(0);
        Self {
            lifecycle_lock: AsyncMutex::new(()),
            rebind_epoch: AtomicU64::new(0),
            startup_cancel_tx,
            active: StdMutex::new(None),
        }
    }

    fn bump_startup_cancel(&self) {
        self.startup_cancel_tx
            .send_modify(|v| *v = v.saturating_add(1));
    }

    /// Monotonic counter bumped on every `llm.realtime.rebound`, `stop_all`, or disposal
    /// so in-flight startups and `GoAway` reconnects abort immediately instead of racing.
    pub fn bump_rebind_epoch(&self) -> u64 {
        let next = self.rebind_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        self.bump_startup_cancel();
        next
    }

    pub fn rebind_epoch(&self) -> u64 {
        self.rebind_epoch.load(Ordering::SeqCst)
    }

    pub(crate) fn capture_start_fence(&self, state: &OpenskyState) -> VoiceStartFence {
        let mut startup_cancel_rx = self.startup_cancel_tx.subscribe();
        let startup_seq = *startup_cancel_rx.borrow_and_update();
        VoiceStartFence {
            startup_cancel_rx,
            startup_seq,
            cancel_epoch: state.cancel_epoch(),
            rebind_epoch: self.rebind_epoch(),
        }
    }

    fn fence_invalidated(&self, state: &OpenskyState, fence: &VoiceStartFence) -> bool {
        !state.host().is_current()
            || state.cancel_epoch() != fence.cancel_epoch
            || self.rebind_epoch() != fence.rebind_epoch
            || *fence.startup_cancel_rx.borrow() != fence.startup_seq
    }

    pub fn is_active_for_tenant(&self, tenant_id: &str) -> bool {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|s| s.tenant_id == tenant_id)
    }

    pub fn is_muted_for_tenant(&self, tenant_id: &str) -> bool {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|s| s.tenant_id == tenant_id && s.muted)
    }

    pub(crate) fn session_state(&self, session_id: &str) -> Option<String> {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|s| s.session_id == session_id)
            .map(|s| s.state.clone())
    }

    pub fn status(&self, state: &OpenskyState, tenant_id: &str) -> OpenskyVoiceStatusDto {
        let bound = inspect_realtime_binding(state.host());
        let active_snap = {
            let guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().and_then(|s| {
                if s.tenant_id == tenant_id {
                    Some((
                        s.provider.clone(),
                        s.model.clone(),
                        s.sample_rate_hz,
                        s.state.clone(),
                        s.muted,
                        s.last_rms,
                    ))
                } else {
                    None
                }
            })
        };

        if let Some((provider, model, sample_rate_hz, voice_state, muted, rms)) = active_snap {
            return OpenskyVoiceStatusDto {
                active: true,
                state: voice_state,
                realtime_bound: true,
                needs_realtime_model: false,
                provider: Some(provider),
                model: Some(model),
                sample_rate_hz: Some(sample_rate_hz),
                muted,
                rms: if muted { 0.0 } else { rms },
                message: "Live voice session active.".into(),
                setup_hint: None,
            };
        }

        match bound {
            Ok(Some((provider, model, _broker))) => OpenskyVoiceStatusDto {
                active: false,
                state: "ready".into(),
                realtime_bound: true,
                needs_realtime_model: false,
                provider: Some(provider.clone()),
                model: Some(model.clone()),
                sample_rate_hz: Some(sample_rate_for_provider(&provider)),
                muted: false,
                rms: 0.0,
                message: format!("Ready for live voice with {provider}/{model}."),
                setup_hint: None,
            },
            Ok(None) | Err(_) => unconfigured_voice_status(),
        }
    }

    pub async fn start(
        &self,
        state: &Arc<OpenskyState>,
        principal: &PrincipalContext,
        req: OpenskyVoiceActionRequest,
    ) -> Result<OpenskyVoiceStatusDto, (u16, String)> {
        self.start_with_fence(state, principal, req, None).await
    }

    pub(crate) async fn start_with_fence(
        &self,
        state: &Arc<OpenskyState>,
        principal: &PrincipalContext,
        req: OpenskyVoiceActionRequest,
        pre_fence: Option<VoiceStartFence>,
    ) -> Result<OpenskyVoiceStatusDto, (u16, String)> {
        let host = state.host();
        if host.runtime_profile() != "desktop" {
            return Err((
                403,
                "Opensky live voice requires the desktop runtime profile".into(),
            ));
        }

        // Serialize lifecycle transitions (start / stop / rebind / dispose) to eliminate TOCTOU races.
        let _lifecycle = self.lifecycle_lock.lock().await;

        if let Some(ref fence) = pre_fence {
            if self.fence_invalidated(state, fence) {
                return Err((409, VOICE_STARTUP_CANCELLED_MSG.into()));
            }
        }

        let locked_window_id = state.locked_window_id();
        let enforce_window_only = req.window_only.unwrap_or(false)
            || state.window_only_enabled()
            || locked_window_id.is_some();
        if enforce_window_only && locked_window_id.is_none() && !state.sharing.stopped() {
            return Err((
                400,
                "window_lock_violation: window_only mode is active but no window is locked".into(),
            ));
        }

        // Fast-path binding check before disturbing any active session or touching mic/screen.
        match inspect_realtime_binding(host) {
            Ok(Some(_)) => {}
            Ok(None) => {
                state.sync_realtime_binding(false, None);
                let dto = unconfigured_voice_status();
                crate::hud::publish_hud_note(
                    state,
                    principal,
                    "trouble",
                    Some("realtime_not_configured"),
                    &dto.message,
                    false,
                )
                .await;
                crate::hud::publish_hud_state(state, principal).await;
                return Ok(dto);
            }
            Err(err @ RuntimeError::PermissionDenied { .. }) => {
                return Err((403, format!("permission_denied: {err}")));
            }
            Err(err) => {
                return Err((503, format!("realtime_model_unavailable: {err}")));
            }
        }

        // Enforce tenant isolation: never allow another tenant to hijack an active mic session.
        let existing_owner = self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|s| s.tenant_id.clone());
        if let Some(owner_tenant) = existing_owner {
            if owner_tenant != principal.tenant_id {
                return Err((
                    409,
                    "another tenant currently holds the active desktop voice session".into(),
                ));
            }
            self.stop_for_tenant_locked(state, &principal.tenant_id)
                .await;
        }

        let permissions = state
            .refresh_permissions(principal)
            .await
            .map_err(|e| (503, e))?;
        let mic = &permissions["driver"]["permissions"]["microphone"];
        if matches!(
            mic.as_str(),
            Some("restricted" | "denied" | "not-determined" | "unavailable")
        ) || mic.as_bool() == Some(false)
        {
            return Err((409, "DESKTOP_PERMISSION_REQUIRED:microphone".into()));
        }

        // Reuse the pre-spawn fence if provided, otherwise snapshot epochs & startup cancel
        // sequence BEFORE re-inspecting binding so concurrent stop/rebind/disposal is visible.
        let VoiceStartFence {
            mut startup_cancel_rx,
            startup_seq,
            cancel_epoch: start_cancel_epoch,
            rebind_epoch: start_rebind_epoch,
        } = pre_fence.unwrap_or_else(|| self.capture_start_fence(state));

        let (provider, model, broker) = match inspect_realtime_binding(host) {
            Ok(Some(found)) => found,
            Ok(None) => {
                state.sync_realtime_binding(false, None);
                let dto = unconfigured_voice_status();
                crate::hud::publish_hud_note(
                    state,
                    principal,
                    "trouble",
                    Some("realtime_not_configured"),
                    &dto.message,
                    false,
                )
                .await;
                crate::hud::publish_hud_state(state, principal).await;
                return Ok(dto);
            }
            Err(err @ RuntimeError::PermissionDenied { .. }) => {
                return Err((403, format!("permission_denied: {err}")));
            }
            Err(err) => {
                return Err((503, format!("realtime_model_unavailable: {err}")));
            }
        };

        let sample_rate_hz = sample_rate_for_provider(&provider);
        let locale = req.locale.clone().unwrap_or_else(|| state.locale());
        // The UI echoes the current selection. Follow subsequent user
        // changes unless this request explicitly pinned another display.
        let display_override = req
            .display_id
            .clone()
            .filter(|id| Some(id) != state.selected_display_id().as_ref());
        let effective_window_only = if enforce_window_only {
            Some(true)
        } else {
            req.window_only
        };
        let session_config = RealtimeSessionConfig {
            model: model.clone(),
            system_instruction: Some(build_voice_system_prompt(&locale)),
            tools: vec![voice_desktop_tool_declaration()],
            resumption_handle: None,
            audio_sample_rate_hz: sample_rate_hz,
        };

        let startup_invalidated = |rx: &watch::Receiver<u64>| {
            !host.is_current()
                || state.cancel_epoch() != start_cancel_epoch
                || self.rebind_epoch() != start_rebind_epoch
                || *rx.borrow() != startup_seq
        };
        if startup_invalidated(&startup_cancel_rx) {
            return Err((409, VOICE_STARTUP_CANCELLED_MSG.into()));
        }

        async fn wait_for_startup_cancel(rx: &mut watch::Receiver<u64>, seq: u64) {
            let _ = rx.wait_for(|&v| v != seq).await;
        }

        let mut rt_session = tokio::select! {
            biased;
            () = wait_for_startup_cancel(&mut startup_cancel_rx, startup_seq) => {
                return Err((409, VOICE_STARTUP_CANCELLED_MSG.into()));
            }
            res = broker.open_session(session_config.clone()) => {
                res.map_err(|err| (503, format!("realtime_session_open_failed: {err}")))?
            }
        };

        if startup_invalidated(&startup_cancel_rx) {
            let _ = rt_session.close().await;
            return Err((409, VOICE_STARTUP_CANCELLED_MSG.into()));
        }

        let mut audio_stream = tokio::select! {
            biased;
            () = wait_for_startup_cancel(&mut startup_cancel_rx, startup_seq) => {
                let _ = rt_session.close().await;
                return Err((409, VOICE_STARTUP_CANCELLED_MSG.into()));
            }
            res = host.desktop_open_audio_stream(
                principal,
                DesktopAudioOpenRequest {
                    sample_rate_hz,
                    channels: 1,
                    frame_ms: 20,
                },
            ) => {
                match res {
                    Ok(stream) => stream,
                    Err(err) => {
                        let _ = rt_session.close().await;
                        return Err((503, format!("desktop_audio_stream_unavailable: {err}")));
                    }
                }
            }
        };

        if startup_invalidated(&startup_cancel_rx) {
            let _ = audio_stream.close().await;
            let _ = rt_session.close().await;
            return Err((409, VOICE_STARTUP_CANCELLED_MSG.into()));
        }

        let _ = host
            .desktop_audio_call(
                principal,
                agistack_runtime::DesktopAudioRequest::SetMuted { muted: false },
            )
            .await;

        let escape_guard = state.enter_active_escape_scope().await;
        if startup_invalidated(&startup_cancel_rx) {
            escape_guard.release().await;
            let _ = audio_stream.close().await;
            let _ = rt_session.close().await;
            return Err((409, VOICE_STARTUP_CANCELLED_MSG.into()));
        }

        let session_id = format!("voice-{}", uuid::Uuid::new_v4().simple());
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (done_tx, done_rx) = watch::channel(false);
        let (start_gate_tx, start_gate_rx) = oneshot::channel();

        state.sync_realtime_binding(true, Some(format!("{provider}/{model}")));
        state.set_activity(true, "listening");

        let loop_ctx = VoiceLoopContext {
            session_id: session_id.clone(),
            state: Arc::clone(state),
            principal: principal.clone(),
            broker,
            base_config: session_config,
            locale,
            display_override,
            window_only: effective_window_only,
            start_cancel_epoch,
            start_rebind_epoch,
            done_tx,
            escape_guard,
        };
        let handle = tokio::spawn(run_voice_loop(
            start_gate_rx,
            loop_ctx,
            rt_session,
            audio_stream,
            cmd_rx,
        ));

        // Populate `self.active` BEFORE opening the start gate so `run_voice_loop` can
        // never exit early and miss `clear_if_matching`, preventing dead-task sticky state.
        {
            let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(ActiveVoiceSession {
                session_id,
                tenant_id: principal.tenant_id.clone(),
                principal: principal.clone(),
                provider: provider.clone(),
                model: model.clone(),
                sample_rate_hz,
                state: "listening".into(),
                muted: false,
                last_rms: 0.0,
                cmd_tx,
                abort_handle: handle.abort_handle(),
                done_rx,
            });
        }

        state.emit_sse_for_tenant(
            &principal.tenant_id,
            OpenskyStreamEvent::VoiceLevel {
                rms: 0.0,
                active: true,
                muted: false,
                timestamp_ms: now_ms(),
            },
        );
        state.broadcast_status_for_tenant(&principal.tenant_id);
        crate::hud::publish_hud_state(state, principal).await;

        let _ = start_gate_tx.send(());
        Ok(OpenskyVoiceStatusDto {
            active: true,
            state: "listening".into(),
            realtime_bound: true,
            needs_realtime_model: false,
            provider: Some(provider.clone()),
            model: Some(model.clone()),
            sample_rate_hz: Some(sample_rate_hz),
            muted: false,
            rms: 0.0,
            message: format!("Listening with {provider}/{model} ({sample_rate_hz} Hz)."),
            setup_hint: None,
        })
    }

    pub async fn set_muted_for_tenant(
        &self,
        state: &OpenskyState,
        principal: &PrincipalContext,
        muted: bool,
    ) -> Result<OpenskyVoiceStatusDto, (u16, String)> {
        let is_owner = {
            let guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .as_ref()
                .is_some_and(|s| s.tenant_id == principal.tenant_id)
        };
        if !is_owner {
            return Err((404, "no active live voice session for this tenant".into()));
        }

        let resp = state
            .host()
            .desktop_audio_call(
                principal,
                agistack_runtime::DesktopAudioRequest::SetMuted { muted },
            )
            .await
            .map_err(|err| (503, format!("desktop_audio_mute_failed: {err}")))?;
        if !resp.ok {
            return Err((
                503,
                resp.error
                    .unwrap_or_else(|| "desktop audio mute failed".into()),
            ));
        }

        let effective_muted = resp
            .data
            .get("muted")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(muted);

        let reported_rms = {
            let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
            let Some(sess) = guard
                .as_mut()
                .filter(|s| s.tenant_id == principal.tenant_id)
            else {
                return Err((404, "no active live voice session for this tenant".into()));
            };
            sess.muted = muted;
            if effective_muted {
                sess.last_rms = 0.0;
                0.0
            } else {
                sess.last_rms
            }
        };

        state.emit_sse_for_tenant(
            &principal.tenant_id,
            OpenskyStreamEvent::VoiceLevel {
                rms: reported_rms,
                active: true,
                muted: effective_muted,
                timestamp_ms: now_ms(),
            },
        );
        state.broadcast_status_for_tenant(&principal.tenant_id);
        crate::hud::publish_hud_audio_level(state, principal, reported_rms, effective_muted).await;
        crate::hud::publish_hud_state_with_mute(state, principal, Some(effective_muted)).await;
        let mut dto = self.status(state, &principal.tenant_id);
        dto.muted = effective_muted;
        if effective_muted {
            dto.rms = 0.0;
        }
        Ok(dto)
    }

    pub async fn interrupt_for_tenant(
        &self,
        state: &OpenskyState,
        tenant_id: &str,
    ) -> Result<OpenskyVoiceStatusDto, (u16, String)> {
        let tx = {
            let guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .as_ref()
                .filter(|s| s.tenant_id == tenant_id)
                .map(|s| s.cmd_tx.clone())
        };
        let Some(cmd_tx) = tx else {
            return Err((404, "no active live voice session for this tenant".into()));
        };
        let _ = cmd_tx.send(VoiceLoopCommand::Interrupt).await;
        Ok(self.status(state, tenant_id))
    }

    pub async fn stop_for_tenant(
        &self,
        state: &OpenskyState,
        tenant_id: &str,
    ) -> OpenskyVoiceStatusDto {
        self.bump_startup_cancel();
        let _lifecycle = self.lifecycle_lock.lock().await;
        self.stop_for_tenant_locked(state, tenant_id).await;
        self.status(state, tenant_id)
    }

    async fn stop_for_tenant_locked(&self, state: &OpenskyState, tenant_id: &str) {
        let target = {
            let guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .as_ref()
                .filter(|s| s.tenant_id == tenant_id)
                .map(|s| {
                    (
                        s.principal.clone(),
                        s.session_id.clone(),
                        s.cmd_tx.clone(),
                        s.abort_handle.clone(),
                        s.done_rx.clone(),
                    )
                })
        };
        if let Some((principal, sid, cmd_tx, abort_handle, done_rx)) = target {
            self.stop_session_handle(state, &principal, &sid, cmd_tx, abort_handle, done_rx)
                .await;
        }
    }

    pub async fn stop_all(&self, state: &OpenskyState) {
        self.bump_rebind_epoch();
        let _lifecycle = self.lifecycle_lock.lock().await;
        let target = {
            let guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().map(|s| {
                (
                    s.principal.clone(),
                    s.session_id.clone(),
                    s.cmd_tx.clone(),
                    s.abort_handle.clone(),
                    s.done_rx.clone(),
                )
            })
        };
        if let Some((principal, sid, cmd_tx, abort_handle, done_rx)) = target {
            self.stop_session_handle(state, &principal, &sid, cmd_tx, abort_handle, done_rx)
                .await;
        }
    }

    async fn stop_session_handle(
        &self,
        state: &OpenskyState,
        principal: &PrincipalContext,
        session_id: &str,
        cmd_tx: mpsc::Sender<VoiceLoopCommand>,
        abort_handle: AbortHandle,
        mut done_rx: watch::Receiver<bool>,
    ) {
        let _ = cmd_tx.try_send(VoiceLoopCommand::Stop);
        // `watch::Receiver::wait_for` returns immediately if the loop already completed,
        // eliminating lost-wakeup hangs; also clear active state if the loop panicked and dropped `done_tx`.
        let clean_finish = matches!(
            tokio::time::timeout(VOICE_STOP_JOIN_TIMEOUT, done_rx.wait_for(|&done| done)).await,
            Ok(Ok(_))
        );
        if !clean_finish {
            abort_handle.abort();
            let _ = state
                .host()
                .desktop_audio_call(
                    principal,
                    agistack_runtime::DesktopAudioRequest::StopPlayback,
                )
                .await;
            let _ = state
                .host()
                .desktop_audio_call(
                    principal,
                    agistack_runtime::DesktopAudioRequest::SetMuted { muted: false },
                )
                .await;
            {
                let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
                if guard.as_ref().is_some_and(|s| s.session_id == session_id) {
                    *guard = None;
                }
            }
            state.set_activity(false, "idle");
            let tid = principal.tenant_id.as_str();
            state.emit_sse_for_tenant(
                tid,
                OpenskyStreamEvent::VoiceLevel {
                    rms: 0.0,
                    active: false,
                    muted: false,
                    timestamp_ms: now_ms(),
                },
            );
            state.broadcast_status_for_tenant(tid);
            crate::hud::publish_hud_audio_level(state, principal, 0.0, false).await;
            crate::hud::publish_hud_state(state, principal).await;
        }
    }

    pub(crate) fn update_session_state(&self, session_id: &str, next_state: &str) {
        let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sess) = guard.as_mut().filter(|s| s.session_id == session_id) {
            sess.state = next_state.to_string();
        }
    }

    pub(crate) fn update_session_rms(&self, session_id: &str, rms: f32) {
        let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sess) = guard.as_mut().filter(|s| s.session_id == session_id) {
            sess.last_rms = rms;
        }
    }

    pub(crate) fn clear_if_matching(&self, session_id: &str) -> bool {
        let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_some_and(|s| s.session_id == session_id) {
            *guard = None;
            true
        } else {
            false
        }
    }
}

pub(crate) type BoundRealtimeBinding = (String, String, Arc<dyn RealtimeModelBroker>);

pub(crate) fn inspect_realtime_binding(
    host: &ScopedHostApi,
) -> Result<Option<BoundRealtimeBinding>, RuntimeError> {
    match host.realtime_model_handle::<BoundRealtimeBrokerHandle>() {
        Ok(Some((meta, handle))) => Ok(Some((meta.provider, meta.model, Arc::clone(&handle.0)))),
        Ok(None) => Ok(None),
        Err(err) => Err(err),
    }
}

fn sample_rate_for_provider(provider: &str) -> u32 {
    if provider.eq_ignore_ascii_case("openai") {
        OPENAI_DEFAULT_AUDIO_SAMPLE_RATE_HZ
    } else {
        GEMINI_DEFAULT_AUDIO_SAMPLE_RATE_HZ
    }
}

fn unconfigured_voice_status() -> OpenskyVoiceStatusDto {
    OpenskyVoiceStatusDto {
        active: false,
        state: "unconfigured".into(),
        realtime_bound: false,
        needs_realtime_model: true,
        provider: None,
        model: None,
        sample_rate_hz: None,
        muted: false,
        rms: 0.0,
        message: SETUP_GUIDANCE_MESSAGE.into(),
        setup_hint: Some(SETUP_GUIDANCE_HINT.into()),
    }
}
