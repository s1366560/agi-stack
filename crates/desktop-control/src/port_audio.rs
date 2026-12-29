//! Host-managed native Rust mono PCM16 audio capture streaming, topology-aware
//! [`PlaybackEchoGate`], and hard approval mute lock for [`DesktopControlPort`].
//!
//! Security invariants (Review Focus #2 & #5):
//! 1. Whenever ANY Approval Window is open (`ConsentTokenRegistry::audio_muted() == true`),
//!    Host unconditionally drops ALL inbound native mic PCM16 frames BEFORE they
//!    can reach any plugin `DesktopAudioStream` channel or `llm:realtime` session.
//!    Each queued frame is tagged with `ConsentTokenRegistry::audio_mute_epoch()`,
//!    and `HostDesktopAudioStream::next_frame()` discards any pre-buffered frame
//!    whose epoch no longer matches the current mute epoch.
//! 2. Under [`AudioOutputTopology::SharedSpeaker`], [`PlaybackEchoGate`] gates
//!    speaker bleed during active TTS playback and its `250 ms` decay tail,
//!    while [`AudioOutputTopology::Headphones`] stays full-duplex and
//!    `StopPlayback` / `DesktopEpoch` bumps release the gate immediately.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use agistack_runtime::{
    DesktopAudioFrame, DesktopAudioOpenRequest, DesktopAudioRequest, DesktopAudioResponse,
    DesktopAudioStream, DesktopLeaseScope, RuntimeError, RuntimeResult,
};
use async_trait::async_trait;
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::arbiter::DesktopHardwareArbiter;
use crate::bridge_client::{SurfaceBridgeNotification, SurfaceBridgeTransport};
use crate::consent::ConsentTokenRegistry;
use crate::native_audio_in::{DefaultNativeAudioBackend, NativeAudioBackend, NativeMicHandle};
use crate::native_audio_out::NativeSpeakerHandle;
use crate::playback_echo::{
    compute_pcm16_rms, monotonic_now_ms, AudioOutputTopology, AudioTopologyConfig, PlaybackEchoGate,
};
use crate::port::audio_playback::PlaybackHubState;
use crate::port::DesktopControlPort;

const AUDIO_STREAM_CHANNEL_CAPACITY: usize = 64;
const MAX_AUDIO_FRAME_BYTES: usize = 64 * 1024;
const MIN_AUDIO_FRAME_MS: u16 = 10;
const MAX_AUDIO_FRAME_MS: u16 = 100;
const DEFAULT_AUDIO_FRAME_MS: u16 = 20;

type AudioFrameTx = mpsc::Sender<(u64, DesktopAudioFrame)>;
type AudioDispatchTarget = (String, String, AudioFrameTx);

struct ActiveAudioEntry {
    scope: DesktopLeaseScope,
    desktop_epoch: u64,
    tx: AudioFrameTx,
    handle: Option<Box<dyn NativeMicHandle>>,
}

/// Host-owned native audio router delivering bounded PCM16 mic frames to active
/// plugin streams behind `ConsentTokenRegistry::audio_muted()`, `audio_mute_epoch`,
/// [`PlaybackEchoGate`], and single-owner lease isolation.
pub(crate) struct AudioStreamHub {
    pub(crate) arbiter: Arc<DesktopHardwareArbiter>,
    backend: StdMutex<Arc<dyn NativeAudioBackend>>,
    pub(crate) echo_gate: Arc<PlaybackEchoGate>,
    topology_overridden: AtomicBool,
    streams: StdMutex<HashMap<String, ActiveAudioEntry>>,
    soft_muted_plugins: StdMutex<HashMap<String, bool>>,
    pub(crate) playback_owner: StdMutex<PlaybackHubState>,
    pub(crate) speaker: StdMutex<Option<Arc<dyn NativeSpeakerHandle>>>,
    pub(crate) speaker_open_lock: StdMutex<()>,
    pump_task: StdMutex<Option<JoinHandle<()>>>,
}

impl Drop for AudioStreamHub {
    fn drop(&mut self) {
        if let Some(handle) = self
            .pump_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.abort();
        }
        let handles: Vec<Box<dyn NativeMicHandle>> = {
            let mut guard = self.streams.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .drain()
                .filter_map(|(_, entry)| entry.handle)
                .collect()
        };
        for handle in handles {
            handle.stop();
        }
        if let Some(speaker) = self
            .speaker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            speaker.flush();
        }
    }
}

impl AudioStreamHub {
    pub(crate) fn new(
        arbiter: Arc<DesktopHardwareArbiter>,
        backend: Arc<dyn NativeAudioBackend>,
        topology: AudioTopologyConfig,
    ) -> Self {
        Self {
            arbiter,
            backend: StdMutex::new(backend),
            echo_gate: Arc::new(PlaybackEchoGate::new(topology)),
            topology_overridden: AtomicBool::new(false),
            streams: StdMutex::new(HashMap::new()),
            soft_muted_plugins: StdMutex::new(HashMap::new()),
            playback_owner: StdMutex::new(PlaybackHubState::default()),
            speaker: StdMutex::new(None),
            speaker_open_lock: StdMutex::new(()),
            pump_task: StdMutex::new(None),
        }
    }

    pub(crate) fn with_default_backend(arbiter: Arc<DesktopHardwareArbiter>) -> Self {
        Self::new(
            arbiter,
            Arc::new(DefaultNativeAudioBackend::new()),
            AudioTopologyConfig::default(),
        )
    }

    pub(crate) fn set_backend(&self, backend: Arc<dyn NativeAudioBackend>) {
        if !self.topology_overridden.load(Ordering::Acquire) {
            self.echo_gate
                .set_topology(backend.detect_output_topology());
        }
        *self.backend.lock().unwrap_or_else(|e| e.into_inner()) = backend;
        if let Some(old_speaker) = self
            .speaker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            old_speaker.flush();
        }
    }

    pub(crate) fn set_topology_config(&self, config: AudioTopologyConfig) {
        self.topology_overridden.store(true, Ordering::Release);
        self.echo_gate.set_config(config);
    }

    pub(crate) fn backend(&self) -> Arc<dyn NativeAudioBackend> {
        Arc::clone(&self.backend.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub(crate) fn effective_topology(&self) -> AudioOutputTopology {
        if !self.topology_overridden.load(Ordering::Acquire) {
            let detected = self.backend().detect_output_topology();
            self.echo_gate.set_topology(detected);
            return detected;
        }
        self.echo_gate.config().topology
    }

    pub(crate) fn is_plugin_soft_muted(&self, plugin_id: &str) -> bool {
        self.soft_muted_plugins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(plugin_id)
            .copied()
            .unwrap_or(false)
    }

    pub(crate) fn set_plugin_soft_muted(&self, plugin_id: &str, muted: bool) {
        let mut guard = self
            .soft_muted_plugins
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if muted {
            guard.insert(plugin_id.to_string(), true);
        } else {
            guard.remove(plugin_id);
        }
    }

    pub(crate) fn active_count(&self) -> usize {
        self.streams.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Atomically checks single-owner lease exclusivity, removes any prior stream(s)
    /// owned by the *same* `(plugin_id, generation)`, and registers the new stream.
    /// Returns any replaced native mic handles so callers stop them outside locks.
    pub(crate) fn register_exclusive(
        &self,
        session_id: String,
        scope: DesktopLeaseScope,
        tx: AudioFrameTx,
    ) -> Result<Vec<Box<dyn NativeMicHandle>>, String> {
        let mut guard = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        let mut stale_handles = Vec::new();
        guard.retain(|_, entry| {
            if entry.tx.is_closed() {
                if let Some(h) = entry.handle.take() {
                    stale_handles.push(h);
                }
                false
            } else {
                true
            }
        });
        for entry in guard.values() {
            if entry.scope.plugin_id != scope.plugin_id
                || entry.scope.generation != scope.generation
            {
                let err = format!(
                    "desktop audio capture stream is already owned by {}:{}",
                    entry.scope.plugin_id, entry.scope.generation
                );
                drop(guard);
                for h in stale_handles {
                    h.stop();
                }
                return Err(err);
            }
        }
        for (_, entry) in guard.drain() {
            if let Some(h) = entry.handle {
                stale_handles.push(h);
            }
        }
        guard.insert(
            session_id,
            ActiveAudioEntry {
                scope,
                desktop_epoch: self.arbiter.current_epoch(),
                tx,
                handle: None,
            },
        );
        Ok(stale_handles)
    }

    /// Attaches a newly opened [`NativeMicHandle`] to an existing `session_id`.
    /// If the session was already removed/cancelled while opening, stops the
    /// handle immediately outside the lock and returns `false`.
    pub(crate) fn attach_mic_handle(
        &self,
        session_id: &str,
        handle: Box<dyn NativeMicHandle>,
    ) -> bool {
        let orphan = {
            let mut guard = self.streams.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get_mut(session_id) {
                entry.handle.replace(handle)
            } else {
                Some(handle)
            }
        };
        if let Some(extra) = orphan {
            extra.stop();
            let still_present = self
                .streams
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(session_id);
            return still_present;
        }
        true
    }

    pub(crate) fn remove_and_stop(&self, session_id: &str) -> bool {
        let removed = self
            .streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
        let Some(entry) = removed else {
            return false;
        };
        if let Some(handle) = entry.handle {
            handle.stop();
        }
        true
    }

    pub(crate) fn stop_mic_generation(&self, plugin_id: &str, generation: u64) {
        let handles: Vec<Box<dyn NativeMicHandle>> = {
            let mut guard = self.streams.lock().unwrap_or_else(|e| e.into_inner());
            let ids: Vec<String> = guard
                .iter()
                .filter(|(_, entry)| {
                    entry.scope.plugin_id == plugin_id && entry.scope.generation == generation
                })
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| guard.remove(&id).and_then(|entry| entry.handle))
                .collect()
        };
        for handle in handles {
            handle.stop();
        }
    }

    pub(crate) fn stop_mic_plugin(&self, plugin_id: &str) {
        self.soft_muted_plugins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(plugin_id);
        let handles: Vec<Box<dyn NativeMicHandle>> = {
            let mut guard = self.streams.lock().unwrap_or_else(|e| e.into_inner());
            let ids: Vec<String> = guard
                .iter()
                .filter(|(_, entry)| entry.scope.plugin_id == plugin_id)
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| guard.remove(&id).and_then(|entry| entry.handle))
                .collect()
        };
        for handle in handles {
            handle.stop();
        }
    }

    /// Terminates active mic streams and flushes playback on emergency stop/crash.
    /// When `epoch` is `Some(cutoff)`, only sessions started before `cutoff` stop.
    pub(crate) fn emergency_stop_audio(&self, epoch: Option<u64>) {
        let mut handles = Vec::new();
        {
            let mut guard = self.streams.lock().unwrap_or_else(|e| e.into_inner());
            guard.retain(|_, e| {
                if epoch.is_some_and(|cutoff| e.desktop_epoch >= cutoff) {
                    return true;
                }
                if let Some(h) = e.handle.take() {
                    handles.push(h);
                }
                false
            });
        }
        handles.into_iter().for_each(|h| h.stop());
        match epoch {
            Some(cutoff) => self.flush_playback_for_epoch_change(cutoff),
            None => self.stop_and_flush_all_playback(),
        }
    }

    /// Hard Host mute + echo gate: drops all inbound mic PCM16 frames whenever
    /// any Approval Window is open (`consent.audio_muted() == true`), applies
    /// [`PlaybackEchoGate`] under [`AudioOutputTopology::SharedSpeaker`], tags
    /// surviving frames with `consent.audio_mute_epoch()`, and enforces per-plugin
    /// soft mute isolation.
    pub(crate) fn dispatch_inbound_pcm_frame(
        &self,
        consent: &ConsentTokenRegistry,
        session_id: Option<&str>,
        sample_rate_hz: u32,
        pcm_le: Vec<u8>,
    ) -> usize {
        // Capture mute epoch BEFORE checking `audio_muted()` so a concurrent Approval
        // Window opening either trips `audio_muted()` here or invalidates the epoch on dequeue.
        let mute_epoch = consent.audio_mute_epoch();
        if consent.audio_muted() {
            return 0;
        }
        if pcm_le.is_empty()
            || !pcm_le.len().is_multiple_of(2)
            || pcm_le.len() > MAX_AUDIO_FRAME_BYTES
            || !(8_000..=48_000).contains(&sample_rate_hz)
        {
            return 0;
        }

        // Synchronously flush playback + echo gate if DesktopEpoch bumped since playback started.
        self.sync_desktop_epoch();

        let _ = self.effective_topology();
        let rms = compute_pcm16_rms(&pcm_le);
        if self
            .echo_gate
            .should_gate_mic_frame(rms, monotonic_now_ms())
        {
            return 0;
        }

        let targets: Vec<AudioDispatchTarget> = {
            let guard = self.streams.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(sid) = session_id {
                if sid.trim().is_empty() {
                    return 0;
                }
                guard
                    .get(sid)
                    .map(|entry| {
                        vec![(
                            sid.to_string(),
                            entry.scope.plugin_id.clone(),
                            entry.tx.clone(),
                        )]
                    })
                    .unwrap_or_default()
            } else {
                guard
                    .iter()
                    .map(|(id, entry)| {
                        (id.clone(), entry.scope.plugin_id.clone(), entry.tx.clone())
                    })
                    .collect()
            }
        };

        if targets.is_empty() {
            return 0;
        }

        let frame = DesktopAudioFrame {
            sample_rate_hz,
            pcm_le,
            rms,
        };
        let mut delivered = 0usize;
        let mut closed_ids = Vec::new();

        for (id, plugin_id, tx) in targets {
            if consent.audio_muted() || consent.audio_mute_epoch() != mute_epoch {
                break;
            }
            if self.is_plugin_soft_muted(&plugin_id) {
                continue;
            }
            match tx.try_send((mute_epoch, frame.clone())) {
                Ok(()) => delivered += 1,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    // Bounded backpressure: drop newest frame instead of growing Host RSS.
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    closed_ids.push(id);
                }
            }
        }

        if !closed_ids.is_empty() {
            let mut stopped = Vec::new();
            {
                let mut guard = self.streams.lock().unwrap_or_else(|e| e.into_inner());
                for id in closed_ids {
                    if let Some(entry) = guard.remove(&id) {
                        if let Some(h) = entry.handle {
                            stopped.push(h);
                        }
                    }
                }
            }
            if !stopped.is_empty() {
                // Never call `NativeMicHandle::stop()` synchronously on the
                // capture callback thread (would deadlock macOS CoreAudio
                // IOProc or self-join `"agistack-linux-mic"` on Linux).
                let _ = std::thread::Builder::new()
                    .name("agistack-mic-stop".into())
                    .spawn(move || {
                        for h in stopped {
                            h.stop();
                        }
                    });
            }
        }
        delivered
    }

    pub(crate) fn is_emergency_epoch_bump(notif: &SurfaceBridgeNotification) -> bool {
        if notif.method != "epoch.bump" {
            return false;
        }
        let reason = notif
            .params
            .get("reason")
            .and_then(serde_json::Value::as_str);
        matches!(
            reason,
            Some(
                "escape_hotkey"
                    | "tray_stop"
                    | "host_disconnect"
                    | "pill_stop"
                    | "double_escape"
                    | "companion_crashed"
            )
        )
    }

    /// Starts a single background watcher observing BOTH `arbiter.subscribe_epoch()`
    /// (to flush speaker playback & release [`PlaybackEchoGate`] immediately on any
    /// `DesktopEpoch` bump) and `bridge.subscribe_notifications()` (for emergency
    /// `epoch.bump` reasons that also terminate active mic capture).
    pub(crate) fn ensure_pump(self: &Arc<Self>, bridge: &Arc<dyn SurfaceBridgeTransport>) {
        let mut guard = self.pump_task.lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_some_and(|h| !h.is_finished()) {
            return;
        }
        let mut bridge_rx = bridge.subscribe_notifications();
        let mut epoch_rx = self.arbiter.subscribe_epoch();
        let _ = *epoch_rx.borrow_and_update();
        let hub = Arc::clone(self);
        let task = tokio::spawn(async move {
            let mut bridge_open = true;
            loop {
                tokio::select! {
                    biased;
                    changed = epoch_rx.changed() => {
                        match changed {
                            Ok(()) => {
                                let new_epoch = *epoch_rx.borrow_and_update();
                                let hub_bg = Arc::clone(&hub);
                                let _ = tokio::task::spawn_blocking(move || {
                                    hub_bg.flush_playback_for_epoch_change(new_epoch);
                                })
                                .await;
                            }
                            Err(_) => break,
                        }
                    }
                    msg = bridge_rx.recv(), if bridge_open => {
                        match msg {
                            Ok(notif) => {
                                if Self::is_emergency_epoch_bump(&notif) {
                                    let notif_epoch = notif
                                        .params
                                        .get("epoch")
                                        .and_then(serde_json::Value::as_u64);
                                    let hub_bg = Arc::clone(&hub);
                                    let _ = tokio::task::spawn_blocking(move || {
                                        hub_bg.emergency_stop_audio(notif_epoch);
                                    })
                                    .await;
                                }
                            }
                            Err(RecvError::Lagged(_)) => continue,
                            Err(RecvError::Closed) => bridge_open = false,
                        }
                    }
                }
            }
        });
        *guard = Some(task);
    }
}

struct HostDesktopAudioStream {
    session_id: String,
    scope: DesktopLeaseScope,
    hub: Arc<AudioStreamHub>,
    consent: Arc<ConsentTokenRegistry>,
    rx: mpsc::Receiver<(u64, DesktopAudioFrame)>,
    closed: bool,
}

impl Drop for HostDesktopAudioStream {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        // Stop and unregister BEFORE closing `rx` so an in-flight capture
        // callback cannot observe `TrySendError::Closed` and race stop.
        self.hub.remove_and_stop(&self.session_id);
        self.rx.close();
    }
}

#[async_trait]
impl DesktopAudioStream for HostDesktopAudioStream {
    async fn next_frame(&mut self) -> Option<DesktopAudioFrame> {
        loop {
            let (frame_mute_epoch, frame) = self.rx.recv().await?;
            // Defense-in-depth + stale-frame purge: drop any frame if Approval Window is open,
            // plugin is soft-muted, or an Approval Window opened/closed since this frame was queued.
            if self.consent.audio_muted()
                || self.hub.is_plugin_soft_muted(&self.scope.plugin_id)
                || frame_mute_epoch != self.consent.audio_mute_epoch()
            {
                continue;
            }
            return Some(frame);
        }
    }

    async fn close(&mut self) -> RuntimeResult<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.hub.remove_and_stop(&self.session_id);
        self.rx.close();
        Ok(())
    }
}

impl DesktopControlPort {
    /// Injects an inbound PCM16 audio frame through the exact Host approval mute
    /// gate (`ConsentTokenRegistry::audio_muted()` + `audio_mute_epoch()`) and
    /// [`PlaybackEchoGate`] for deterministic tests.
    pub fn inject_inbound_audio_frame(
        &self,
        session_id: Option<&str>,
        sample_rate_hz: u32,
        pcm_le: Vec<u8>,
    ) -> usize {
        self.audio
            .dispatch_inbound_pcm_frame(&self.consent, session_id, sample_rate_hz, pcm_le)
    }

    pub(crate) async fn execute_audio_call(
        &self,
        scope: DesktopLeaseScope,
        request: DesktopAudioRequest,
    ) -> RuntimeResult<DesktopAudioResponse> {
        self.arbiter.register_lease(&scope);
        let soft_muted = self.audio.is_plugin_soft_muted(&scope.plugin_id);
        match request {
            DesktopAudioRequest::QueryMuteState => {
                self.audio.sync_desktop_epoch();
                Ok(DesktopAudioResponse::ok(json!({
                    "muted": self.consent.audio_muted() || soft_muted,
                    "consent_muted": self.consent.audio_muted(),
                    "soft_muted": soft_muted,
                    "active_streams": self.audio.active_count(),
                    "playback_active": self.audio.is_playback_active(),
                    "audio_topology": self.audio.effective_topology(),
                    "echo_suppressed_frames": self.audio.echo_gate.suppressed_count(),
                })))
            }
            DesktopAudioRequest::SetMuted { muted } => {
                self.audio.set_plugin_soft_muted(&scope.plugin_id, muted);
                Ok(DesktopAudioResponse::ok(json!({
                    "muted": self.consent.audio_muted() || muted,
                    "consent_muted": self.consent.audio_muted(),
                    "soft_muted": muted,
                })))
            }
            DesktopAudioRequest::QueryDevices => {
                self.audio.sync_desktop_epoch();
                Ok(DesktopAudioResponse::ok(json!({
                    "input": [{
                        "id": "default",
                        "name": "System Default Microphone",
                        "channels": 1,
                        "sample_rates_hz": [16_000, 24_000],
                    }],
                    "output": [{
                        "id": "default",
                        "name": "System Default Speaker",
                        "channels": 1,
                        "sample_rates_hz": [8_000, 16_000, 24_000, 48_000],
                    }],
                    "active_streams": self.audio.active_count(),
                    "playback_active": self.audio.is_playback_active(),
                    "audio_topology": self.audio.effective_topology(),
                    "echo_suppressed_frames": self.audio.echo_gate.suppressed_count(),
                    "native_audio": true,
                    "bridge_connected": self.bridge.is_connected(),
                })))
            }
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz,
                channels,
                pcm_le_base64,
            } => {
                self.execute_play_pcm(scope, sample_rate_hz, channels, pcm_le_base64)
                    .await
            }
            DesktopAudioRequest::StopPlayback => self.execute_stop_playback(scope).await,
        }
    }

    pub(crate) async fn execute_open_audio_stream(
        &self,
        scope: DesktopLeaseScope,
        request: DesktopAudioOpenRequest,
    ) -> RuntimeResult<Box<dyn DesktopAudioStream>> {
        self.arbiter.register_lease(&scope);
        if request.channels != 1 {
            return Err(RuntimeError::Other(
                "only mono (channels = 1) PCM16 audio capture is supported".into(),
            ));
        }
        if !matches!(request.sample_rate_hz, 16_000 | 24_000) {
            return Err(RuntimeError::Other(
                "unsupported audio sample_rate_hz (expected 16000 or 24000)".into(),
            ));
        }
        let frame_ms = if request.frame_ms == 0 {
            DEFAULT_AUDIO_FRAME_MS
        } else {
            request
                .frame_ms
                .clamp(MIN_AUDIO_FRAME_MS, MAX_AUDIO_FRAME_MS)
        };

        self.audio.ensure_pump(&self.bridge);

        struct PendingAudioStartGuard {
            armed: bool,
            session_id: String,
            hub: Arc<AudioStreamHub>,
        }

        impl PendingAudioStartGuard {
            fn disarm(&mut self) {
                self.armed = false;
            }
        }

        impl Drop for PendingAudioStartGuard {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                self.hub.remove_and_stop(&self.session_id);
            }
        }

        let session_id = format!("aud-{}", uuid::Uuid::new_v4().simple());
        let (tx, rx) = mpsc::channel(AUDIO_STREAM_CHANNEL_CAPACITY);
        let replaced = self
            .audio
            .register_exclusive(session_id.clone(), scope.clone(), tx)
            .map_err(RuntimeError::Other)?;

        let mut pending_guard = PendingAudioStartGuard {
            armed: true,
            session_id: session_id.clone(),
            hub: Arc::clone(&self.audio),
        };

        for handle in replaced {
            handle.stop();
        }

        let hub_weak = Arc::downgrade(&self.audio);
        let consent_for_cb = Arc::clone(&self.consent);
        let sid_for_cb = session_id.clone();
        let rate = request.sample_rate_hz;
        let on_frame: Box<dyn Fn(Vec<u8>) + Send + Sync> = Box::new(move |pcm_le| {
            if let Some(hub) = hub_weak.upgrade() {
                let _ = hub.dispatch_inbound_pcm_frame(
                    &consent_for_cb,
                    Some(&sid_for_cb),
                    rate,
                    pcm_le,
                );
            }
        });

        let backend = self.audio.backend();
        let hub_for_open = Arc::clone(&self.audio);
        let sid_for_open = session_id.clone();
        let open_res = tokio::task::spawn_blocking(move || {
            let handle = backend.open_mic(rate, u32::from(frame_ms), on_frame)?;
            if !hub_for_open.attach_mic_handle(&sid_for_open, handle) {
                return Err("audio capture stream cancelled before open completed".into());
            }
            Ok::<(), String>(())
        })
        .await;

        match open_res {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                self.audio.remove_and_stop(&session_id);
                pending_guard.disarm();
                return Err(RuntimeError::Other(err));
            }
            Err(join_err) => {
                self.audio.remove_and_stop(&session_id);
                pending_guard.disarm();
                return Err(RuntimeError::Other(format!(
                    "native audio capture open task failed: {join_err}"
                )));
            }
        }

        pending_guard.disarm();
        Ok(Box::new(HostDesktopAudioStream {
            session_id,
            scope,
            hub: Arc::clone(&self.audio),
            consent: Arc::clone(&self.consent),
            rx,
            closed: false,
        }))
    }
}
