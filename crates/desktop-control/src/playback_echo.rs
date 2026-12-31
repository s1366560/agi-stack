//! Topology-aware playback echo gating derived from DeskDive's `PlaybackEcho`
//! (`src/models/brain/echo.rs`, dual `MIT OR Apache-2.0`).
//!
//! Under [`AudioOutputTopology::SharedSpeaker`] (safe default), tracks active
//! TTS playback chunk RMS and a configurable post-playback decay tail (default
//! `250 ms`) so speaker acoustic bleed cannot trigger self-interruption loops
//! while preserving full-duplex barge-in under [`AudioOutputTopology::Headphones`]
//! and instantaneous release on [`PlaybackEchoGate::flush_now`].

use std::collections::VecDeque;
use std::sync::{Mutex as StdMutex, OnceLock};
use std::time::Instant;

use serde::{Deserialize, Serialize};

/// Default post-playback reverb decay tail in milliseconds (`250 ms`).
pub const DEFAULT_ECHO_TAIL_MS: u64 = 250;
/// Default normalized RMS floor used alongside DeskDive's 1.5x dominance ratio.
pub const DEFAULT_ECHO_GATE_RMS_THRESHOLD: f32 = 0.015;
/// Default TTS sample rate assumed by [`PlaybackEchoGate::record_playback_chunk`].
const DEFAULT_PLAYBACK_RATE_HZ: u32 = 24_000;
/// Minimum playback RMS considered acoustically audible (matches DeskDive `64 / 32768`).
const PLAYBACK_SILENCE_RMS: f32 = 64.0 / 32_768.0;
/// Near-end speech dominance ratio over active speaker RMS (DeskDive `1.5x` RMS == `2.25x` power).
const NEAR_END_DOMINANCE_RATIO: f32 = 1.5;
/// Hard bound on queued playback timing chunks to prevent unbounded Host memory growth.
const MAX_ECHO_CHUNKS: usize = 1024;

/// Acoustic coupling topology between desktop speaker output and microphone capture.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioOutputTopology {
    /// Speakers and microphone share acoustic space (laptop speakers / desk monitors).
    #[default]
    SharedSpeaker,
    /// Isolated output (headphones / headset) allowing full-duplex voice barge-in.
    Headphones,
}

/// Configuration controlling topology-aware echo gating in [`PlaybackEchoGate`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AudioTopologyConfig {
    pub topology: AudioOutputTopology,
    pub tail_ms: u64,
    pub gate_rms_threshold: f32,
}

impl Default for AudioTopologyConfig {
    fn default() -> Self {
        Self {
            topology: AudioOutputTopology::SharedSpeaker,
            tail_ms: DEFAULT_ECHO_TAIL_MS,
            gate_rms_threshold: DEFAULT_ECHO_GATE_RMS_THRESHOLD,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct PlaybackChunk {
    start_ms: u64,
    end_ms: u64,
    rms: f32,
}

#[derive(Debug)]
struct EchoGateState {
    config: AudioTopologyConfig,
    playback: VecDeque<PlaybackChunk>,
    tail_end_ms: Option<u64>,
    suppressed_count: u64,
}

/// Computes normalized root-mean-square energy `[0.0, 1.0]` for little-endian PCM16 audio.
pub(crate) fn compute_pcm16_rms(pcm_le: &[u8]) -> f32 {
    let sample_count = pcm_le.len() / 2;
    if sample_count == 0 {
        return 0.0;
    }
    let mut sum_sq: f64 = 0.0;
    for &[lo, hi] in pcm_le.as_chunks::<2>().0 {
        let sample = i16::from_le_bytes([lo, hi]);
        let norm = f64::from(sample) / 32_768.0;
        sum_sq += norm * norm;
    }
    (sum_sq / (sample_count as f64)).sqrt().clamp(0.0, 1.0) as f32
}

/// Returns strictly monotonic milliseconds since process audio clock init.
pub(crate) fn monotonic_now_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let origin = EPOCH.get_or_init(Instant::now);
    origin.elapsed().as_millis() as u64
}

/// Thread-safe, zero-recording playback echo gate tracking only chunk timing
/// intervals and normalized RMS levels.
pub struct PlaybackEchoGate {
    state: StdMutex<EchoGateState>,
}

impl Default for PlaybackEchoGate {
    fn default() -> Self {
        Self::new(AudioTopologyConfig::default())
    }
}

impl PlaybackEchoGate {
    pub fn new(config: AudioTopologyConfig) -> Self {
        Self {
            state: StdMutex::new(EchoGateState {
                config,
                playback: VecDeque::new(),
                tail_end_ms: None,
                suppressed_count: 0,
            }),
        }
    }

    pub fn config(&self) -> AudioTopologyConfig {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).config
    }

    pub fn set_config(&self, config: AudioTopologyConfig) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).config = config;
    }

    pub fn set_topology(&self, topology: AudioOutputTopology) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .config
            .topology = topology;
    }

    pub fn suppressed_count(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .suppressed_count
    }

    /// Records a 24 kHz mono PCM16 TTS playback chunk's timing interval and RMS
    /// without storing audio samples.
    pub fn record_playback_chunk(&self, pcm_le: &[u8], now_ms: u64) {
        self.record_playback_chunk_at_rate(pcm_le, DEFAULT_PLAYBACK_RATE_HZ, now_ms);
    }

    /// Records a mono PCM16 TTS playback chunk at an explicit `sample_rate_hz`.
    pub fn record_playback_chunk_at_rate(&self, pcm_le: &[u8], sample_rate_hz: u32, now_ms: u64) {
        let samples = (pcm_le.len() / 2) as u64;
        if samples == 0 {
            return;
        }
        let rate = u64::from(sample_rate_hz.max(1));
        let duration_ms = samples.saturating_mul(1_000).div_ceil(rate);
        let rms = compute_pcm16_rms(pcm_le);

        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        expire_chunks(&mut st, now_ms);

        let start_ms = st.tail_end_ms.map_or(now_ms, |end| end.max(now_ms));
        let end_ms = start_ms.saturating_add(duration_ms);
        st.tail_end_ms = Some(end_ms);

        if rms < PLAYBACK_SILENCE_RMS {
            return;
        }
        if st.playback.len() >= MAX_ECHO_CHUNKS {
            if let Some(last) = st.playback.back_mut() {
                last.end_ms = end_ms;
                last.rms = last.rms.max(rms);
                return;
            }
        }
        st.playback.push_back(PlaybackChunk {
            start_ms,
            end_ms,
            rms,
        });
    }

    /// Immediately clears all queued TTS playback history and decay tails so
    /// microphone capture resumes with zero lag after `StopPlayback`, barge-in,
    /// or `DesktopEpoch` bumps.
    pub fn flush_now(&self, _now_ms: u64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.playback.clear();
        st.tail_end_ms = None;
    }

    /// Returns `true` when an inbound microphone frame should be gated as likely
    /// speaker echo. Always returns `false` under [`AudioOutputTopology::Headphones`].
    pub fn should_gate_mic_frame(&self, mic_rms: f32, now_ms: u64) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        expire_chunks(&mut st, now_ms);

        if st.config.topology == AudioOutputTopology::Headphones {
            return false;
        }

        let speaker_rms = active_speaker_rms(&st, now_ms);
        if speaker_rms < PLAYBACK_SILENCE_RMS {
            return false;
        }

        if !mic_rms.is_finite() {
            st.suppressed_count = st.suppressed_count.saturating_add(1);
            return true;
        }

        let floor = if st.config.gate_rms_threshold.is_finite() {
            st.config.gate_rms_threshold.max(0.0)
        } else {
            DEFAULT_ECHO_GATE_RMS_THRESHOLD
        };
        let dominance_threshold = (speaker_rms * NEAR_END_DOMINANCE_RATIO).max(floor);
        if mic_rms > dominance_threshold {
            return false;
        }

        st.suppressed_count = st.suppressed_count.saturating_add(1);
        true
    }
}

fn expire_chunks(st: &mut EchoGateState, now_ms: u64) {
    let tail_ms = st.config.tail_ms;
    while st
        .playback
        .front()
        .is_some_and(|chunk| now_ms >= chunk.end_ms.saturating_add(tail_ms))
    {
        st.playback.pop_front();
    }
    if st
        .tail_end_ms
        .is_some_and(|end| now_ms >= end.saturating_add(tail_ms))
    {
        st.tail_end_ms = None;
    }
}

fn active_speaker_rms(st: &EchoGateState, now_ms: u64) -> f32 {
    st.playback
        .iter()
        .take_while(|chunk| chunk.start_ms <= now_ms)
        .map(|chunk| chunk.rms)
        .fold(0.0f32, f32::max)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_pcm16_tone(amplitude: i16, samples: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(samples * 2);
        for i in 0..samples {
            let sample = if i % 2 == 0 { amplitude } else { -amplitude };
            out.extend_from_slice(&sample.to_le_bytes());
        }
        out
    }

    #[test]
    fn shared_speaker_suppresses_mic_during_tts_and_250ms_tail_while_headphones_stays_full_duplex()
    {
        let default_cfg = AudioTopologyConfig::default();
        assert_eq!(default_cfg.topology, AudioOutputTopology::SharedSpeaker);
        assert_eq!(default_cfg.tail_ms, 250);

        let shared_gate = PlaybackEchoGate::new(default_cfg);
        let headphones_gate = PlaybackEchoGate::new(AudioTopologyConfig {
            topology: AudioOutputTopology::Headphones,
            ..default_cfg
        });

        // 200 ms of loud 24 kHz mono TTS playback (4800 samples).
        let tts_pcm = make_pcm16_tone(10_000, 4_800);
        shared_gate.record_playback_chunk(&tts_pcm, 1_000);
        headphones_gate.record_playback_chunk(&tts_pcm, 1_000);

        // During active TTS playback (1000..1200ms): SharedSpeaker gates speaker bleed,
        // Headphones remains full-duplex.
        assert!(
            shared_gate.should_gate_mic_frame(0.15, 1_050),
            "SharedSpeaker must suppress mic bleed during active TTS playback"
        );
        assert!(
            !headphones_gate.should_gate_mic_frame(0.15, 1_050),
            "Headphones topology must remain full-duplex during TTS playback"
        );

        // Inside 250 ms post-playback reverb tail (1200..1450ms): SharedSpeaker stays gated.
        assert!(
            shared_gate.should_gate_mic_frame(0.12, 1_250),
            "SharedSpeaker must suppress mic bleed during 250ms post-playback tail"
        );
        assert!(
            shared_gate.should_gate_mic_frame(0.12, 1_449),
            "SharedSpeaker must remain gated up to tail_ms (250ms)"
        );
        assert!(
            !headphones_gate.should_gate_mic_frame(0.12, 1_300),
            "Headphones must never gate during tail"
        );

        // Once 250 ms tail expires (1200 + 250 = 1450ms), mic resumes cleanly.
        assert!(
            !shared_gate.should_gate_mic_frame(0.12, 1_450),
            "SharedSpeaker must release mic gate once 250ms tail expires"
        );

        // Immediate flush_now() clears active playback and tail with zero lag.
        shared_gate.record_playback_chunk(&tts_pcm, 2_000);
        assert!(shared_gate.should_gate_mic_frame(0.12, 2_020));
        shared_gate.flush_now(2_025);
        assert!(
            !shared_gate.should_gate_mic_frame(0.12, 2_025),
            "flush_now must release echo gate immediately on barge-in/stop"
        );
        assert_eq!(headphones_gate.suppressed_count(), 0);
        assert!(shared_gate.suppressed_count() >= 4);
    }

    #[test]
    fn queued_chunks_near_end_dominance_silence_and_bounded_queue() {
        let gate = PlaybackEchoGate::new(AudioTopologyConfig::default());

        // Leading 100 ms of silence followed by 200 ms of moderate TTS (RMS ~ 0.125).
        gate.record_playback_chunk(&make_pcm16_tone(0, 2_400), 1_000);
        gate.record_playback_chunk(&make_pcm16_tone(4_096, 4_800), 1_000);

        // During leading silence (1000..1100ms), mic is not yet gated.
        assert!(!gate.should_gate_mic_frame(0.08, 1_050));
        // During active chunk (1100..1300ms): bleed (<= 1.5x speaker RMS) is gated.
        assert!(gate.should_gate_mic_frame(0.15, 1_150));
        // Strong near-end voice (> 1.5x speaker RMS ~ 0.1875) passes through cleanly.
        assert!(!gate.should_gate_mic_frame(0.35, 1_150));
        // At end + 250ms (1550ms), gate expires.
        assert!(gate.should_gate_mic_frame(0.15, 1_549));
        assert!(!gate.should_gate_mic_frame(0.15, 1_550));

        // Queue remains strictly bounded under bursty TTS submission.
        let chunk = make_pcm16_tone(4_096, 480);
        for i in 0..(MAX_ECHO_CHUNKS + 64) {
            gate.record_playback_chunk(&chunk, 5_000 + i as u64);
        }
        assert!(gate.state.lock().unwrap().playback.len() <= MAX_ECHO_CHUNKS);
    }
}
