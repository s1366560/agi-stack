//! Deterministic in-memory [`NativeAudioBackend`] for unit and integration tests.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use crate::native_audio_in::{NativeAudioBackend, NativeMicFrameCallback, NativeMicHandle};
use crate::native_audio_out::NativeSpeakerHandle;
use crate::playback_echo::AudioOutputTopology;

type FakeOpenHook = Arc<dyn Fn() + Send + Sync>;
type FakeWriteHook = Arc<dyn Fn(u32, &[u8]) + Send + Sync>;

struct FakeMicSlot {
    id: usize,
    callback: Arc<dyn Fn(Vec<u8>) + Send + Sync>,
}

struct FakeAudioState {
    topology: AudioOutputTopology,
    active_mic: Option<FakeMicSlot>,
    next_mic_id: usize,
    last_mic_sample_rate_hz: Option<u32>,
    last_mic_frame_ms: Option<u32>,
    written_speaker_chunks: Vec<(u32, Vec<u8>)>,
    active_speaker_open: Option<Arc<AtomicBool>>,
    fail_open_mic: Option<String>,
    fail_open_speaker: Option<String>,
    fail_write_pcm: Option<String>,
    on_open_mic_hook: Option<FakeOpenHook>,
    on_open_speaker_hook: Option<FakeOpenHook>,
    on_write_pcm_hook: Option<FakeWriteHook>,
}

/// Deterministic in-memory [`NativeAudioBackend`] for unit and integration tests.
pub struct FakeNativeAudioBackend {
    state: Arc<StdMutex<FakeAudioState>>,
    mic_open_count: Arc<AtomicUsize>,
    mic_stop_count: Arc<AtomicUsize>,
    speaker_open_count: Arc<AtomicUsize>,
    speaker_flush_count: Arc<AtomicUsize>,
}

impl Default for FakeNativeAudioBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeNativeAudioBackend {
    pub fn new() -> Self {
        Self::with_topology(AudioOutputTopology::SharedSpeaker)
    }

    pub fn with_topology(topology: AudioOutputTopology) -> Self {
        Self {
            state: Arc::new(StdMutex::new(FakeAudioState {
                topology,
                active_mic: None,
                next_mic_id: 0,
                last_mic_sample_rate_hz: None,
                last_mic_frame_ms: None,
                written_speaker_chunks: Vec::new(),
                active_speaker_open: None,
                fail_open_mic: None,
                fail_open_speaker: None,
                fail_write_pcm: None,
                on_open_mic_hook: None,
                on_open_speaker_hook: None,
                on_write_pcm_hook: None,
            })),
            mic_open_count: Arc::new(AtomicUsize::new(0)),
            mic_stop_count: Arc::new(AtomicUsize::new(0)),
            speaker_open_count: Arc::new(AtomicUsize::new(0)),
            speaker_flush_count: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn set_output_topology(&self, topology: AudioOutputTopology) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .topology = topology;
    }

    pub fn set_fail_open_mic(&self, err: Option<String>) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fail_open_mic = err;
    }

    pub fn set_fail_open_speaker(&self, err: Option<String>) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fail_open_speaker = err;
    }

    pub fn set_fail_write_pcm(&self, err: Option<String>) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fail_write_pcm = err;
    }

    /// Registers a synchronous hook invoked inside `open_mic` (useful for
    /// deterministic cancellation tests).
    pub fn set_open_mic_hook(&self, hook: Option<FakeOpenHook>) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .on_open_mic_hook = hook;
    }

    /// Registers a synchronous hook invoked inside `open_speaker` (useful for
    /// deterministic pre-write TOCTOU tests).
    pub fn set_open_speaker_hook(&self, hook: Option<FakeOpenHook>) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .on_open_speaker_hook = hook;
    }

    /// Registers a synchronous hook invoked inside `NativeSpeakerHandle::write_pcm`
    /// (useful for deterministic in-flight cancellation / race tests).
    pub fn set_write_pcm_hook(&self, hook: Option<FakeWriteHook>) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .on_write_pcm_hook = hook;
    }

    /// Emits a simulated microphone PCM16 frame through the active mic callback.
    /// Returns `false` if no microphone stream is currently open.
    pub fn emit_mic_frame(&self, pcm_le: Vec<u8>) -> bool {
        let cb = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_mic
            .as_ref()
            .map(|slot| Arc::clone(&slot.callback));
        let Some(callback) = cb else {
            return false;
        };
        callback(pcm_le);
        true
    }

    pub fn mic_open_count(&self) -> usize {
        self.mic_open_count.load(Ordering::SeqCst)
    }

    pub fn mic_stop_count(&self) -> usize {
        self.mic_stop_count.load(Ordering::SeqCst)
    }

    pub fn is_mic_active(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_mic
            .is_some()
    }

    pub fn last_mic_sample_rate_hz(&self) -> Option<u32> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_mic_sample_rate_hz
    }

    pub fn last_mic_frame_ms(&self) -> Option<u32> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_mic_frame_ms
    }

    pub fn speaker_open_count(&self) -> usize {
        self.speaker_open_count.load(Ordering::SeqCst)
    }

    pub fn speaker_flush_count(&self) -> usize {
        self.speaker_flush_count.load(Ordering::SeqCst)
    }

    pub fn written_speaker_chunks(&self) -> Vec<(u32, Vec<u8>)> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .written_speaker_chunks
            .clone()
    }

    pub fn clear_written_speaker_chunks(&self) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .written_speaker_chunks
            .clear();
    }

    pub fn close_active_speaker(&self) {
        if let Some(flag) = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_speaker_open
            .as_ref()
        {
            flag.store(false, Ordering::Release);
        }
    }
}

struct FakeMicHandle {
    id: usize,
    stopped: AtomicBool,
    state: Arc<StdMutex<FakeAudioState>>,
    stop_count: Arc<AtomicUsize>,
}

impl NativeMicHandle for FakeMicHandle {
    fn stop(&self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        self.stop_count.fetch_add(1, Ordering::SeqCst);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st
            .active_mic
            .as_ref()
            .is_some_and(|slot| slot.id == self.id)
        {
            st.active_mic = None;
        }
    }
}

impl Drop for FakeMicHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

struct FakeSpeakerHandle {
    sample_rate_hz: u32,
    open: Arc<AtomicBool>,
    state: Arc<StdMutex<FakeAudioState>>,
    flush_count: Arc<AtomicUsize>,
}

impl NativeSpeakerHandle for FakeSpeakerHandle {
    fn write_pcm(&self, pcm_le: &[u8]) -> Result<(), String> {
        if !self.open.load(Ordering::Acquire) {
            return Err("audio_device_unavailable: fake speaker closed".into());
        }
        let (hook, err) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (st.on_write_pcm_hook.clone(), st.fail_write_pcm.clone())
        };
        if let Some(hook) = hook {
            hook(self.sample_rate_hz, pcm_le);
        }
        if let Some(err) = err {
            return Err(err);
        }
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .written_speaker_chunks
            .push((self.sample_rate_hz, pcm_le.to_vec()));
        Ok(())
    }

    fn flush(&self) {
        self.flush_count.fetch_add(1, Ordering::SeqCst);
    }

    fn sample_rate_hz(&self) -> u32 {
        self.sample_rate_hz
    }

    fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }
}

impl NativeAudioBackend for FakeNativeAudioBackend {
    fn open_mic(
        &self,
        sample_rate_hz: u32,
        frame_ms: u32,
        on_frame: NativeMicFrameCallback,
    ) -> Result<Box<dyn NativeMicHandle>, String> {
        let (hook, fail_err) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (st.on_open_mic_hook.clone(), st.fail_open_mic.clone())
        };
        if let Some(hook) = hook {
            hook();
        }
        if let Some(err) = fail_err {
            return Err(err);
        }
        self.mic_open_count.fetch_add(1, Ordering::SeqCst);
        let id = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.next_mic_id = st.next_mic_id.saturating_add(1);
            let id = st.next_mic_id;
            st.last_mic_sample_rate_hz = Some(sample_rate_hz);
            st.last_mic_frame_ms = Some(frame_ms);
            st.active_mic = Some(FakeMicSlot {
                id,
                callback: Arc::from(on_frame),
            });
            id
        };
        Ok(Box::new(FakeMicHandle {
            id,
            stopped: AtomicBool::new(false),
            state: Arc::clone(&self.state),
            stop_count: Arc::clone(&self.mic_stop_count),
        }))
    }

    fn open_speaker(&self, sample_rate_hz: u32) -> Result<Box<dyn NativeSpeakerHandle>, String> {
        let (hook, fail_err) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                st.on_open_speaker_hook.clone(),
                st.fail_open_speaker.clone(),
            )
        };
        if let Some(hook) = hook {
            hook();
        }
        if let Some(err) = fail_err {
            return Err(err);
        }
        self.speaker_open_count.fetch_add(1, Ordering::SeqCst);
        let open = Arc::new(AtomicBool::new(true));
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_speaker_open = Some(Arc::clone(&open));
        Ok(Box::new(FakeSpeakerHandle {
            sample_rate_hz,
            open,
            state: Arc::clone(&self.state),
            flush_count: Arc::clone(&self.speaker_flush_count),
        }))
    }

    fn detect_output_topology(&self) -> AudioOutputTopology {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .topology
    }
}
