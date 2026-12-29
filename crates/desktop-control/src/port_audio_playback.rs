//! Host-managed persistent native Rust mono PCM16 speaker playback, single-owner
//! lease isolation, [`PlaybackEchoGate`] tracking, `DesktopEpoch` flush, and
//! Approval-Window silence enforcement for [`DesktopControlPort`].

use std::sync::Arc;

use agistack_runtime::{DesktopAudioResponse, DesktopLeaseScope, RuntimeResult};
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use serde_json::json;

use crate::consent::ConsentTokenRegistry;
use crate::native_audio_out::NativeSpeakerHandle;
use crate::playback_echo::monotonic_now_ms;
use crate::port::audio::AudioStreamHub;
use crate::port::DesktopControlPort;

pub(crate) const MAX_PLAYBACK_PCM_BYTES: usize = 128 * 1024;
pub(crate) const MAX_PLAYBACK_BASE64_LEN: usize = MAX_PLAYBACK_PCM_BYTES.div_ceil(3) * 4 + 16;

/// Upper bound on cumulative estimated playback drain horizon (matches the ~4 s
/// native speaker buffer cap plus safety margin).
const MAX_PLAYBACK_DRAIN_HORIZON_MS: u64 = 4_500;

#[derive(Debug, Default)]
pub(crate) struct PlaybackHubState {
    pub(crate) next_epoch: u64,
    pub(crate) next_generation: u64,
    pub(crate) owner: Option<PlaybackOwnerState>,
}

#[derive(Debug, Clone)]
pub(crate) struct PlaybackOwnerState {
    pub(crate) epoch: u64,
    pub(crate) desktop_epoch: u64,
    pub(crate) generation: u64,
    pub(crate) scope: DesktopLeaseScope,
    pub(crate) confirmed_accepted: bool,
    pub(crate) in_flight_plays: usize,
    /// Monotonic millisecond timestamp when queued PCM chunks are estimated to
    /// finish playing (before the configured post-playback decay tail).
    pub(crate) estimated_end_ms: u64,
}

pub(crate) enum ClaimPlaybackOutcome {
    MutedByConsent,
    Claimed { epoch: u64, generation: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FinishPlayOutcome {
    Active,
    RevokedNeedsStop,
    RevokedSuperseded,
}

enum CheckedSpeakerWrite {
    Written,
    MutedByConsent,
    EpochBumped,
}

fn same_owner(a: &DesktopLeaseScope, b: &DesktopLeaseScope) -> bool {
    a.plugin_id == b.plugin_id && a.generation == b.generation
}

fn pcm16_duration_ms(byte_len: usize, sample_rate_hz: u32) -> u64 {
    let samples = (byte_len / 2) as u64;
    if samples == 0 {
        return 0;
    }
    samples
        .saturating_mul(1_000)
        .div_ceil(u64::from(sample_rate_hz.max(1)))
}

impl AudioStreamHub {
    /// Clears `hub.owner` once all accepted chunks and post-playback decay tail
    /// have naturally drained with no in-flight writes remaining.
    fn expire_drained_owner_locked(&self, hub: &mut PlaybackHubState, now_ms: u64) {
        let grace_ms = self.echo_gate.config().tail_ms;
        if hub.owner.as_ref().is_some_and(|owner| {
            owner.in_flight_plays == 0
                && owner.confirmed_accepted
                && now_ms >= owner.estimated_end_ms.saturating_add(grace_ms)
        }) {
            hub.owner = None;
        }
    }

    pub(crate) fn is_playback_active(&self) -> bool {
        let mut hub = self
            .playback_owner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.expire_drained_owner_locked(&mut hub, monotonic_now_ms());
        hub.owner.is_some()
    }

    /// Flushes the persistent native speaker handle (without destroying the handle
    /// unless the platform handle closes itself on flush) and immediately clears
    /// [`PlaybackEchoGate`] so microphone capture resumes with zero lag.
    pub(crate) fn flush_speaker_and_echo_gate(&self) {
        let speaker = self
            .speaker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(handle) = speaker {
            handle.flush();
        }
        self.echo_gate.flush_now(monotonic_now_ms());
    }

    /// Clears any active playback owner, flushes the persistent native speaker,
    /// and clears [`PlaybackEchoGate`].
    pub(crate) fn stop_and_flush_all_playback(&self) {
        let had_owner = self
            .playback_owner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .owner
            .take()
            .is_some();
        let has_speaker = self
            .speaker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        if had_owner || has_speaker {
            self.flush_speaker_and_echo_gate();
        } else {
            self.echo_gate.flush_now(monotonic_now_ms());
        }
    }

    /// Flushes playback and releases [`PlaybackEchoGate`] only when `current_desktop_epoch`
    /// has strictly advanced past the active playback owner's recorded epoch.
    /// Out-of-order stale epoch notifications leave newer-epoch playback and echo gating intact.
    pub(crate) fn flush_playback_for_epoch_change(&self, current_desktop_epoch: u64) {
        enum EpochFlushAction {
            FlushSpeakerAndGate,
            FlushGateOnly,
            SkipStaleOrNewer,
        }
        let action = {
            let mut hub = self
                .playback_owner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match hub.owner.as_ref() {
                Some(owner) if owner.desktop_epoch < current_desktop_epoch => {
                    hub.owner = None;
                    EpochFlushAction::FlushSpeakerAndGate
                }
                Some(_) => EpochFlushAction::SkipStaleOrNewer,
                None if self.arbiter.current_epoch() > current_desktop_epoch => {
                    EpochFlushAction::SkipStaleOrNewer
                }
                None => EpochFlushAction::FlushGateOnly,
            }
        };
        match action {
            EpochFlushAction::FlushSpeakerAndGate => self.flush_speaker_and_echo_gate(),
            EpochFlushAction::FlushGateOnly => self.echo_gate.flush_now(monotonic_now_ms()),
            EpochFlushAction::SkipStaleOrNewer => {}
        }
    }

    /// Synchronously reconciles active playback against `arbiter.current_epoch()`.
    pub(crate) fn sync_desktop_epoch(&self) {
        let current = self.arbiter.current_epoch();
        let stale = {
            let mut hub = self
                .playback_owner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if hub
                .owner
                .as_ref()
                .is_some_and(|owner| owner.desktop_epoch < current)
            {
                hub.owner = None;
                true
            } else {
                false
            }
        };
        if stale {
            self.flush_speaker_and_echo_gate();
        }
    }

    /// Atomically checks Approval-Window mute state and single-owner playback
    /// exclusivity inside `playback_owner`'s mutex, strictly linearizing claims
    /// against `consent_request()`'s `acquire_audio_mute() -> stop_and_flush_all_playback()`.
    pub(crate) fn claim_playback_owner(
        &self,
        scope: &DesktopLeaseScope,
        consent: &ConsentTokenRegistry,
        mute_epoch: u64,
        desktop_epoch: u64,
    ) -> Result<ClaimPlaybackOutcome, String> {
        let now_ms = monotonic_now_ms();
        let mut flush_stale = false;
        let outcome = {
            let mut hub = self
                .playback_owner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if consent.audio_muted() || consent.audio_mute_epoch() != mute_epoch {
                return Ok(ClaimPlaybackOutcome::MutedByConsent);
            }
            if hub
                .owner
                .as_ref()
                .is_some_and(|existing| existing.desktop_epoch < desktop_epoch)
            {
                hub.owner = None;
                flush_stale = true;
            }
            self.expire_drained_owner_locked(&mut hub, now_ms);
            let hub = &mut *hub;
            if let Some(existing) = hub.owner.as_mut() {
                if !same_owner(&existing.scope, scope) {
                    return Err(format!(
                        "desktop audio playback is already owned by {}:{}",
                        existing.scope.plugin_id, existing.scope.generation
                    ));
                }
                existing.in_flight_plays = existing.in_flight_plays.saturating_add(1);
                hub.next_generation = hub.next_generation.saturating_add(1);
                existing.generation = hub.next_generation;
                Ok(ClaimPlaybackOutcome::Claimed {
                    epoch: existing.epoch,
                    generation: existing.generation,
                })
            } else {
                hub.next_epoch = hub.next_epoch.saturating_add(1);
                hub.next_generation = hub.next_generation.saturating_add(1);
                let epoch = hub.next_epoch;
                let generation = hub.next_generation;
                hub.owner = Some(PlaybackOwnerState {
                    epoch,
                    desktop_epoch,
                    generation,
                    scope: scope.clone(),
                    confirmed_accepted: false,
                    in_flight_plays: 1,
                    estimated_end_ms: now_ms,
                });
                Ok(ClaimPlaybackOutcome::Claimed { epoch, generation })
            }
        };
        if flush_stale {
            self.flush_speaker_and_echo_gate();
        }
        outcome
    }

    pub(crate) fn finish_play_pcm_ok(
        &self,
        scope: &DesktopLeaseScope,
        claim_epoch: u64,
        accepted: bool,
        duration_ms: u64,
        now_ms: u64,
    ) -> FinishPlayOutcome {
        let mut hub = self
            .playback_owner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match hub.owner.as_mut() {
            Some(existing)
                if existing.epoch == claim_epoch && same_owner(&existing.scope, scope) =>
            {
                existing.in_flight_plays = existing.in_flight_plays.saturating_sub(1);
                if accepted {
                    existing.confirmed_accepted = true;
                    let start_ms = existing.estimated_end_ms.max(now_ms);
                    let max_end_ms = now_ms.saturating_add(MAX_PLAYBACK_DRAIN_HORIZON_MS);
                    existing.estimated_end_ms =
                        start_ms.saturating_add(duration_ms).min(max_end_ms);
                } else if existing.in_flight_plays == 0 && !existing.confirmed_accepted {
                    hub.owner = None;
                }
                FinishPlayOutcome::Active
            }
            Some(other) if same_owner(&other.scope, scope) => FinishPlayOutcome::RevokedSuperseded,
            _ => FinishPlayOutcome::RevokedNeedsStop,
        }
    }

    /// Finalizes an errored, consent-muted, or cancelled `PlayPcm` call.
    /// Returns `true` when the caller should flush speaker playback (never
    /// returning `true` if the same `(plugin_id, generation)` has already
    /// advanced to a newer `claim_epoch`).
    pub(crate) fn finish_play_pcm_abort(
        &self,
        scope: &DesktopLeaseScope,
        claim_epoch: u64,
        force_clear: bool,
    ) -> bool {
        let mut hub = self
            .playback_owner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match hub.owner.as_mut() {
            Some(existing)
                if existing.epoch == claim_epoch && same_owner(&existing.scope, scope) =>
            {
                existing.in_flight_plays = existing.in_flight_plays.saturating_sub(1);
                if force_clear || (existing.in_flight_plays == 0 && !existing.confirmed_accepted) {
                    hub.owner = None;
                }
                force_clear
            }
            Some(other) if same_owner(&other.scope, scope) => false,
            _ => force_clear,
        }
    }

    /// Enforces owner match on `StopPlayback`, clearing ownership if owned by `scope`.
    pub(crate) fn clear_playback_owner_for_scope(
        &self,
        scope: &DesktopLeaseScope,
    ) -> Result<bool, String> {
        self.sync_desktop_epoch();
        let mut hub = self
            .playback_owner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.expire_drained_owner_locked(&mut hub, monotonic_now_ms());
        match hub.owner.as_ref() {
            Some(existing) if !same_owner(&existing.scope, scope) => Err(format!(
                "desktop audio playback is owned by {}:{}",
                existing.scope.plugin_id, existing.scope.generation
            )),
            Some(_) => {
                hub.owner = None;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    pub(crate) fn stop_playback_generation(&self, plugin_id: &str, generation: u64) {
        let cleared = {
            let mut hub = self
                .playback_owner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if hub.owner.as_ref().is_some_and(|cur| {
                cur.scope.plugin_id == plugin_id && cur.scope.generation == generation
            }) {
                hub.owner = None;
                true
            } else {
                false
            }
        };
        if cleared {
            self.flush_speaker_and_echo_gate();
        }
    }

    pub(crate) fn stop_playback_plugin(&self, plugin_id: &str) {
        let cleared = {
            let mut hub = self
                .playback_owner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if hub
                .owner
                .as_ref()
                .is_some_and(|cur| cur.scope.plugin_id == plugin_id)
            {
                hub.owner = None;
                true
            } else {
                false
            }
        };
        if cleared {
            self.flush_speaker_and_echo_gate();
        }
    }

    fn ensure_persistent_speaker(
        &self,
        sample_rate_hz: u32,
    ) -> Result<Arc<dyn NativeSpeakerHandle>, String> {
        let existing = {
            let guard = self.speaker.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .as_ref()
                .filter(|h| h.sample_rate_hz() == sample_rate_hz && h.is_open())
                .cloned()
        };
        if let Some(handle) = existing {
            return Ok(handle);
        }

        let _open_guard = self
            .speaker_open_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let rechecked = {
            let guard = self.speaker.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .as_ref()
                .filter(|h| h.sample_rate_hz() == sample_rate_hz && h.is_open())
                .cloned()
        };
        if let Some(handle) = rechecked {
            return Ok(handle);
        }

        let opened: Arc<dyn NativeSpeakerHandle> =
            Arc::from(self.backend().open_speaker(sample_rate_hz)?);
        let previous = self
            .speaker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(Arc::clone(&opened));
        if let Some(old) = previous {
            old.flush();
        }
        Ok(opened)
    }

    /// Acquires/reuses the persistent [`NativeSpeakerHandle`], re-verifies
    /// `AudioMuteGuard` and `DesktopEpoch` immediately before recording in
    /// [`PlaybackEchoGate`] and writing PCM so a concurrent approval dialog or
    /// epoch bump never leaks audio bytes to hardware.
    fn write_persistent_speaker_checked(
        &self,
        consent: &ConsentTokenRegistry,
        mute_epoch: u64,
        desktop_epoch: u64,
        sample_rate_hz: u32,
        pcm_le: &[u8],
    ) -> Result<CheckedSpeakerWrite, String> {
        if consent.audio_muted() || consent.audio_mute_epoch() != mute_epoch {
            return Ok(CheckedSpeakerWrite::MutedByConsent);
        }
        if self.arbiter.current_epoch() != desktop_epoch {
            return Ok(CheckedSpeakerWrite::EpochBumped);
        }

        let handle = self.ensure_persistent_speaker(sample_rate_hz)?;

        // Re-check immediately before touching echo_gate or speaker hardware
        // (guards against mute/epoch changes while opening or switching devices).
        if consent.audio_muted() || consent.audio_mute_epoch() != mute_epoch {
            return Ok(CheckedSpeakerWrite::MutedByConsent);
        }
        if self.arbiter.current_epoch() != desktop_epoch {
            return Ok(CheckedSpeakerWrite::EpochBumped);
        }

        self.echo_gate
            .record_playback_chunk_at_rate(pcm_le, sample_rate_hz, monotonic_now_ms());
        handle.write_pcm(pcm_le)?;
        Ok(CheckedSpeakerWrite::Written)
    }
}

struct PendingPlayPcmGuard {
    armed: bool,
    claim_epoch: u64,
    scope: DesktopLeaseScope,
    hub: Arc<AudioStreamHub>,
}

impl PendingPlayPcmGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingPlayPcmGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let should_stop = self
            .hub
            .finish_play_pcm_abort(&self.scope, self.claim_epoch, true);
        if should_stop {
            self.hub.flush_speaker_and_echo_gate();
        }
    }
}

impl DesktopControlPort {
    pub(crate) async fn execute_play_pcm(
        &self,
        scope: DesktopLeaseScope,
        sample_rate_hz: u32,
        channels: u8,
        pcm_le_base64: String,
    ) -> RuntimeResult<DesktopAudioResponse> {
        if channels != 1 || !(8_000..=48_000).contains(&sample_rate_hz) {
            return Ok(DesktopAudioResponse::err(
                "invalid_audio_playback_format: expected mono PCM16 at 8000..=48000 Hz",
            ));
        }
        let clean = pcm_le_base64.trim();
        if clean.is_empty() {
            return Ok(DesktopAudioResponse::err("empty_audio_playback_frame"));
        }
        if clean.len() > MAX_PLAYBACK_BASE64_LEN {
            return Ok(DesktopAudioResponse::err("audio_playback_frame_too_large"));
        }
        let Ok(decoded) = BASE64_STANDARD.decode(clean) else {
            return Ok(DesktopAudioResponse::err("invalid_audio_playback_base64"));
        };
        if decoded.is_empty()
            || !decoded.len().is_multiple_of(2)
            || decoded.len() > MAX_PLAYBACK_PCM_BYTES
        {
            return Ok(DesktopAudioResponse::err(
                "invalid_audio_playback_pcm16_length",
            ));
        }

        // Capture mute & desktop epochs BEFORE locking playback_owner so claims
        // linearize strictly against consent_request() and DesktopEpoch bumps.
        let mute_epoch = self.consent.audio_mute_epoch();
        let desktop_epoch = self.arbiter.current_epoch();
        let (claim_epoch, playback_gen) =
            match self
                .audio
                .claim_playback_owner(&scope, &self.consent, mute_epoch, desktop_epoch)
            {
                Ok(ClaimPlaybackOutcome::MutedByConsent) => {
                    return Ok(DesktopAudioResponse::ok(json!({
                        "accepted": false,
                        "muted_by_consent": true,
                        "sample_rate_hz": sample_rate_hz,
                        "channels": channels,
                    })));
                }
                Ok(ClaimPlaybackOutcome::Claimed { epoch, generation }) => (epoch, generation),
                Err(err) => return Ok(DesktopAudioResponse::err(err)),
            };

        // Arm cancel-safety guard BEFORE awaiting blocking write so dropping
        // the future mid-flight releases ownership and flushes speaker output.
        let mut pending_guard = PendingPlayPcmGuard {
            armed: true,
            claim_epoch,
            scope: scope.clone(),
            hub: Arc::clone(&self.audio),
        };

        self.audio.ensure_pump(&self.bridge);

        // Pre-write TOCTOU check BEFORE scheduling blocking speaker write.
        if self.consent.audio_muted() || self.consent.audio_mute_epoch() != mute_epoch {
            let should_stop = self.audio.finish_play_pcm_abort(&scope, claim_epoch, true);
            if should_stop {
                self.audio.flush_speaker_and_echo_gate();
            }
            pending_guard.disarm();
            return Ok(DesktopAudioResponse::ok(json!({
                "accepted": false,
                "muted_by_consent": true,
                "sample_rate_hz": sample_rate_hz,
                "channels": channels,
            })));
        }
        if self.arbiter.current_epoch() != desktop_epoch {
            let should_stop = self.audio.finish_play_pcm_abort(&scope, claim_epoch, true);
            if should_stop {
                self.audio.flush_speaker_and_echo_gate();
            }
            pending_guard.disarm();
            return Ok(DesktopAudioResponse::ok(json!({
                "accepted": false,
                "stopped": true,
                "sample_rate_hz": sample_rate_hz,
                "channels": channels,
            })));
        }

        let byte_length = decoded.len();
        let chunk_duration_ms = pcm16_duration_ms(byte_length, sample_rate_hz);
        let hub_for_write = Arc::clone(&self.audio);
        let consent_for_write = Arc::clone(&self.consent);
        let write_res = tokio::task::spawn_blocking(move || {
            hub_for_write.write_persistent_speaker_checked(
                &consent_for_write,
                mute_epoch,
                desktop_epoch,
                sample_rate_hz,
                &decoded,
            )
        })
        .await;

        match write_res {
            Ok(Ok(CheckedSpeakerWrite::Written)) => {}
            Ok(Ok(CheckedSpeakerWrite::MutedByConsent)) => {
                let should_stop = self.audio.finish_play_pcm_abort(&scope, claim_epoch, true);
                if should_stop {
                    self.audio.flush_speaker_and_echo_gate();
                }
                pending_guard.disarm();
                return Ok(DesktopAudioResponse::ok(json!({
                    "accepted": false,
                    "muted_by_consent": true,
                    "sample_rate_hz": sample_rate_hz,
                    "channels": channels,
                })));
            }
            Ok(Ok(CheckedSpeakerWrite::EpochBumped)) => {
                let should_stop = self.audio.finish_play_pcm_abort(&scope, claim_epoch, true);
                if should_stop {
                    self.audio.flush_speaker_and_echo_gate();
                }
                pending_guard.disarm();
                return Ok(DesktopAudioResponse::ok(json!({
                    "accepted": false,
                    "stopped": true,
                    "sample_rate_hz": sample_rate_hz,
                    "channels": channels,
                })));
            }
            Ok(Err(err)) => {
                let _ = self.audio.finish_play_pcm_abort(&scope, claim_epoch, false);
                if !self.audio.is_playback_active() {
                    self.audio.echo_gate.flush_now(monotonic_now_ms());
                }
                pending_guard.disarm();
                return Ok(DesktopAudioResponse::err(err));
            }
            Err(join_err) => {
                let should_stop = self.audio.finish_play_pcm_abort(&scope, claim_epoch, true);
                if should_stop {
                    self.audio.flush_speaker_and_echo_gate();
                }
                pending_guard.disarm();
                return Ok(DesktopAudioResponse::err(format!(
                    "native_audio_playback_task_failed: {join_err}"
                )));
            }
        }

        // Post-write defense-in-depth: if an Approval Window opened or epoch bumped
        // while writing PCM, flush speaker output immediately and report suppression.
        if self.consent.audio_muted() || self.consent.audio_mute_epoch() != mute_epoch {
            let should_stop = self.audio.finish_play_pcm_abort(&scope, claim_epoch, true);
            if should_stop {
                self.audio.flush_speaker_and_echo_gate();
            }
            pending_guard.disarm();
            return Ok(DesktopAudioResponse::ok(json!({
                "accepted": false,
                "muted_by_consent": true,
                "sample_rate_hz": sample_rate_hz,
                "channels": channels,
            })));
        }

        if self.arbiter.current_epoch() != desktop_epoch {
            let should_stop = self.audio.finish_play_pcm_abort(&scope, claim_epoch, true);
            if should_stop {
                self.audio.flush_speaker_and_echo_gate();
            }
            pending_guard.disarm();
            return Ok(DesktopAudioResponse::ok(json!({
                "accepted": false,
                "stopped": true,
                "sample_rate_hz": sample_rate_hz,
                "channels": channels,
            })));
        }

        match self.audio.finish_play_pcm_ok(
            &scope,
            claim_epoch,
            true,
            chunk_duration_ms,
            monotonic_now_ms(),
        ) {
            FinishPlayOutcome::Active => {
                pending_guard.disarm();
            }
            FinishPlayOutcome::RevokedNeedsStop => {
                self.audio.flush_speaker_and_echo_gate();
                pending_guard.disarm();
                return Ok(DesktopAudioResponse::ok(json!({
                    "accepted": false,
                    "stopped": true,
                    "sample_rate_hz": sample_rate_hz,
                    "channels": channels,
                })));
            }
            FinishPlayOutcome::RevokedSuperseded => {
                pending_guard.disarm();
                return Ok(DesktopAudioResponse::ok(json!({
                    "accepted": false,
                    "stopped": true,
                    "sample_rate_hz": sample_rate_hz,
                    "channels": channels,
                })));
            }
        }

        Ok(DesktopAudioResponse::ok(json!({
            "accepted": true,
            "sample_rate_hz": sample_rate_hz,
            "channels": channels,
            "byte_length": byte_length,
            "generation": playback_gen,
        })))
    }

    pub(crate) async fn execute_stop_playback(
        &self,
        scope: DesktopLeaseScope,
    ) -> RuntimeResult<DesktopAudioResponse> {
        let was_active = match self.audio.clear_playback_owner_for_scope(&scope) {
            Ok(flag) => flag,
            Err(err) => return Ok(DesktopAudioResponse::err(err)),
        };
        self.audio.flush_speaker_and_echo_gate();
        Ok(DesktopAudioResponse::ok(json!({
            "stopped": true,
            "was_active": was_active,
        })))
    }
}
