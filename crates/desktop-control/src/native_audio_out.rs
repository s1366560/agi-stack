//! Persistent native Rust audio speaker playback (`NativeSpeakerHandle`).
//!
//! - **Linux**: Zero-`libasound2-dev` persistent playback via fixed-path
//!   PipeWire (`pw-play`) -> PulseAudio (`paplay`) -> ALSA (`aplay`) with
//!   `env_clear()`, allowlisted audio runtime env vars, and clean process-group
//!   teardown on [`NativeSpeakerHandle::flush`].
//! - **macOS / Windows**: Persistent `cpal` (`0.18.2`) output stream writing
//!   directly from a bounded ring buffer with zero teardown pops between
//!   back-to-back TTS chunks and instantaneous buffer flush on barge-in.

/// Persistent native audio output stream handle.
pub trait NativeSpeakerHandle: Send + Sync {
    /// Writes mono little-endian PCM16 audio bytes to the speaker stream.
    fn write_pcm(&self, pcm_le: &[u8]) -> Result<(), String>;
    /// Immediately discards buffered playback audio (barge-in / stop / epoch bump).
    fn flush(&self);
    /// Sample rate in Hz configured for this output handle.
    fn sample_rate_hz(&self) -> u32;
    /// Returns `true` while this output handle remains healthy and reusable.
    fn is_open(&self) -> bool;
}

/// Strict environment variable allowlist forwarded to Linux native audio tools.
/// Host secrets, IPC tokens, and LLM credentials are never passed through.
#[cfg(target_os = "linux")]
pub const LINUX_AUDIO_ALLOWED_ENV_VARS: &[&str] = &[
    "XDG_RUNTIME_DIR",
    "PULSE_SERVER",
    "PULSE_COOKIE",
    "PIPEWIRE_REMOTE",
    "PIPEWIRE_RUNTIME_DIR",
    "HOME",
];

#[cfg(target_os = "linux")]
pub(crate) fn resolve_fixed_linux_tool(candidates: &[&str]) -> Option<std::path::PathBuf> {
    candidates
        .iter()
        .map(std::path::Path::new)
        .find(|path| path.is_file())
        .map(std::path::Path::to_path_buf)
}

#[cfg(target_os = "linux")]
pub(crate) fn build_linux_audio_command(program: &std::path::Path) -> std::process::Command {
    use std::os::unix::process::CommandExt as _;

    let mut cmd = std::process::Command::new(program);
    cmd.env_clear();
    for key in LINUX_AUDIO_ALLOWED_ENV_VARS {
        if let Ok(val) = std::env::var(key) {
            if !val.trim().is_empty() {
                cmd.env(key, val);
            }
        }
    }
    // SAFETY: `setpgid` and `prctl(PR_SET_PDEATHSIG)` are async-signal-safe
    // syscalls invoked after fork and before exec to isolate the audio child
    // in its own process group and guarantee cleanup if Host dies.
    unsafe {
        cmd.pre_exec(|| {
            let _ = libc::setpgid(0, 0);
            let _ = libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
    cmd
}

#[cfg(target_os = "linux")]
pub(crate) fn kill_and_reap_process_group(child: &mut std::process::Child) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    let pid = child.id() as libc::pid_t;
    if pid > 0 {
        // SAFETY: sending SIGKILL to the child's own process group (`-pid`,
        // created via `setpgid(0, 0)`) terminates the audio helper cleanly.
        unsafe {
            let _ = libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    for _ in 0..50 {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(1)),
        }
    }
    let _ = child.wait();
}

#[cfg(target_os = "linux")]
mod linux_out {
    use std::io::Write as _;
    use std::path::{Path, PathBuf};
    use std::process::{Child, ChildStdin, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex as StdMutex;

    use super::{
        build_linux_audio_command, kill_and_reap_process_group, resolve_fixed_linux_tool,
        NativeSpeakerHandle,
    };

    /// Persistent Linux audio subprocess speaker handle.
    ///
    /// `stdin` and `child` use separate mutexes (never nested) so [`Self::flush`]
    /// can kill the process group immediately even while [`Self::write_pcm`] is
    /// blocked in `write(2)` on a full pipe buffer (`SIGKILL` closes the read end
    /// and unblocks `write_all` with `EPIPE` in microseconds).
    pub(crate) struct LinuxSpeakerHandle {
        sample_rate_hz: u32,
        open: AtomicBool,
        stdin: StdMutex<Option<ChildStdin>>,
        child: StdMutex<Option<Child>>,
    }

    impl LinuxSpeakerHandle {
        fn kill_child(&self) {
            let child = self.child.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(mut child) = child {
                kill_and_reap_process_group(&mut child);
            }
        }
    }

    impl Drop for LinuxSpeakerHandle {
        fn drop(&mut self) {
            self.flush();
        }
    }

    impl NativeSpeakerHandle for LinuxSpeakerHandle {
        fn write_pcm(&self, pcm_le: &[u8]) -> Result<(), String> {
            if !self.open.load(Ordering::Acquire) {
                return Err("audio_device_unavailable: speaker stream is closed".into());
            }
            let write_res = {
                let mut stdin_guard = self.stdin.lock().unwrap_or_else(|e| e.into_inner());
                if !self.open.load(Ordering::Acquire) {
                    stdin_guard.take();
                    return Err("audio_device_unavailable: speaker stream is closed".into());
                }
                let Some(stdin) = stdin_guard.as_mut() else {
                    self.open.store(false, Ordering::Release);
                    return Err("audio_device_unavailable: speaker pipe closed".into());
                };
                let res = stdin.write_all(pcm_le).and_then(|()| stdin.flush());
                if res.is_err() {
                    stdin_guard.take();
                }
                res
            };
            if let Err(err) = write_res {
                self.open.store(false, Ordering::Release);
                self.kill_child();
                return Err(format!("audio_playback_write_failed: {err}"));
            }
            Ok(())
        }

        fn flush(&self) {
            self.open.store(false, Ordering::Release);
            // Kill the child process group first so any blocked `write_all` on
            // `self.stdin` receives `EPIPE` immediately without waiting on pipe drain.
            self.kill_child();
            if let Ok(mut stdin_guard) = self.stdin.try_lock() {
                stdin_guard.take();
            }
        }

        fn sample_rate_hz(&self) -> u32 {
            self.sample_rate_hz
        }

        fn is_open(&self) -> bool {
            self.open.load(Ordering::Acquire)
        }
    }

    fn detect_linux_player(sample_rate_hz: u32) -> Option<(PathBuf, Vec<String>)> {
        let rate = sample_rate_hz.to_string();
        if let Some(bin) = resolve_fixed_linux_tool(&["/usr/bin/pw-play", "/bin/pw-play"]) {
            return Some((
                bin,
                vec![
                    "--raw".into(),
                    "--rate".into(),
                    rate,
                    "--channels".into(),
                    "1".into(),
                    "--format".into(),
                    "s16".into(),
                    "-".into(),
                ],
            ));
        }
        if let Some(bin) = resolve_fixed_linux_tool(&["/usr/bin/paplay", "/bin/paplay"]) {
            return Some((
                bin,
                vec![
                    "--raw".into(),
                    "--format=s16le".into(),
                    format!("--rate={rate}"),
                    "--channels=1".into(),
                ],
            ));
        }
        if let Some(bin) = resolve_fixed_linux_tool(&["/usr/bin/aplay", "/bin/aplay"]) {
            return Some((
                bin,
                vec![
                    "-q".into(),
                    "-f".into(),
                    "S16_LE".into(),
                    "-r".into(),
                    rate,
                    "-c".into(),
                    "1".into(),
                    "-t".into(),
                    "raw".into(),
                ],
            ));
        }
        None
    }

    pub(crate) fn open_linux_speaker_with_program(
        program: &Path,
        args: &[String],
        sample_rate_hz: u32,
    ) -> Result<Box<dyn NativeSpeakerHandle>, String> {
        let mut child = build_linux_audio_command(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| format!("audio_device_unavailable: {}: {err}", program.display()))?;
        let stdin = child.stdin.take().ok_or_else(|| {
            kill_and_reap_process_group(&mut child);
            format!(
                "audio_device_unavailable: {} stdin unavailable",
                program.display()
            )
        })?;
        Ok(Box::new(LinuxSpeakerHandle {
            sample_rate_hz,
            open: AtomicBool::new(true),
            stdin: StdMutex::new(Some(stdin)),
            child: StdMutex::new(Some(child)),
        }))
    }

    pub(crate) fn open_linux_speaker(
        sample_rate_hz: u32,
    ) -> Result<Box<dyn NativeSpeakerHandle>, String> {
        let (program, args) = detect_linux_player(sample_rate_hz).ok_or_else(|| {
            "audio_device_unavailable: none of pw-play, paplay, or aplay found under /usr/bin or /bin"
                .to_string()
        })?;
        open_linux_speaker_with_program(&program, &args, sample_rate_hz)
    }
}

#[cfg(target_os = "linux")]
pub(crate) use linux_out::open_linux_speaker;

/// Lock-minimal playback ring buffer and real-time callback batch renderer
/// shared by macOS/Windows `cpal` output streams and cross-platform unit tests.
#[cfg(any(test, target_os = "macos", target_os = "windows"))]
pub(crate) mod ring_render {
    use std::collections::VecDeque;
    #[cfg(test)]
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Mutex as StdMutex;

    use crate::native_audio_rate::RateConverter;

    /// Cap buffered mono samples to ~4 seconds so a stalled output device
    /// cannot grow Host RSS unboundedly.
    pub(crate) const MAX_BUFFERED_SECONDS: usize = 4;

    pub(crate) struct SharedPlaybackQueue {
        samples: StdMutex<VecDeque<i16>>,
        max_samples: usize,
        flush_epoch: AtomicU64,
        open: AtomicBool,
        #[cfg(test)]
        try_lock_attempts: AtomicUsize,
    }

    impl SharedPlaybackQueue {
        pub(crate) fn new(sample_rate_hz: u32) -> Self {
            let max_samples = (sample_rate_hz as usize)
                .saturating_mul(MAX_BUFFERED_SECONDS)
                .max(16_000);
            Self {
                // Pre-allocate full bounded capacity so `write_pcm` never
                // reallocates the ring buffer while holding the mutex.
                samples: StdMutex::new(VecDeque::with_capacity(max_samples)),
                max_samples,
                flush_epoch: AtomicU64::new(0),
                open: AtomicBool::new(true),
                #[cfg(test)]
                try_lock_attempts: AtomicUsize::new(0),
            }
        }

        pub(crate) fn write_pcm(&self, pcm_le: &[u8]) -> Result<(), String> {
            if !self.open.load(Ordering::Acquire) {
                return Err("audio_device_unavailable: output stream invalidated".into());
            }
            let chunks = pcm_le.as_chunks::<2>().0;
            if chunks.is_empty() {
                return Ok(());
            }
            let start = chunks.len().saturating_sub(self.max_samples);
            let tail = &chunks[start..];
            let mut q = self.samples.lock().unwrap_or_else(|e| e.into_inner());
            let overflow = q
                .len()
                .saturating_add(tail.len())
                .saturating_sub(self.max_samples);
            let drop_n = overflow.min(q.len());
            if drop_n > 0 {
                q.drain(..drop_n);
            }
            for &[lo, hi] in tail {
                q.push_back(i16::from_le_bytes([lo, hi]));
            }
            Ok(())
        }

        pub(crate) fn flush(&self) {
            self.flush_epoch.fetch_add(1, Ordering::SeqCst);
            self.samples
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }

        pub(crate) fn is_open(&self) -> bool {
            self.open.load(Ordering::Acquire)
        }

        pub(crate) fn mark_closed(&self) {
            self.open.store(false, Ordering::Release);
        }

        pub(crate) fn flush_epoch(&self) -> u64 {
            self.flush_epoch.load(Ordering::Acquire)
        }

        /// Attempts at most ONE non-blocking lock to drain up to `max_take`
        /// queued mono samples into a callback-local pre-allocated buffer.
        pub(crate) fn try_drain_batch(&self, dest: &mut VecDeque<i16>, max_take: usize) {
            if max_take == 0 {
                return;
            }
            #[cfg(test)]
            self.try_lock_attempts.fetch_add(1, Ordering::Relaxed);
            if let Ok(mut guard) = self.samples.try_lock() {
                let take_n = max_take.min(guard.len());
                if take_n > 0 {
                    dest.extend(guard.drain(..take_n));
                }
            }
        }

        #[cfg(test)]
        pub(crate) fn capacity(&self) -> usize {
            self.samples
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .capacity()
        }

        #[cfg(test)]
        pub(crate) fn max_samples(&self) -> usize {
            self.max_samples
        }

        #[cfg(test)]
        pub(crate) fn try_lock_attempts(&self) -> usize {
            self.try_lock_attempts.load(Ordering::Relaxed)
        }
    }

    /// Real-time audio callback state acquiring `SharedPlaybackQueue::samples`
    /// at most ONCE per callback into a pre-allocated local sample queue.
    pub(crate) struct PlaybackCallbackRenderer {
        source_rate_hz: u32,
        target_rate_hz: u32,
        converter: RateConverter,
        local_in: VecDeque<i16>,
        local_in_cap: usize,
        resampled: VecDeque<f32>,
        seen_flush: u64,
    }

    impl PlaybackCallbackRenderer {
        pub(crate) fn new(
            source_rate_hz: u32,
            target_rate_hz: u32,
            initial_flush_epoch: u64,
        ) -> Self {
            let safe_src = source_rate_hz.max(1);
            let safe_dst = target_rate_hz.max(1);
            let local_in_cap = ((safe_src as usize) / 4).max(8_192);
            Self {
                source_rate_hz: safe_src,
                target_rate_hz: safe_dst,
                converter: RateConverter::new(safe_src, safe_dst),
                local_in: VecDeque::with_capacity(local_in_cap),
                local_in_cap,
                resampled: VecDeque::with_capacity((safe_dst.div_ceil(safe_src) as usize).max(16)),
                seen_flush: initial_flush_epoch,
            }
        }

        pub(crate) fn render_frames<F>(
            &mut self,
            queue: &SharedPlaybackQueue,
            frame_count: usize,
            mut emit_frame: F,
        ) where
            F: FnMut(Option<f32>),
        {
            let current_flush = queue.flush_epoch();
            if current_flush != self.seen_flush {
                self.seen_flush = current_flush;
                self.local_in.clear();
                self.resampled.clear();
                self.converter.reset();
            }

            let needed_in = ((frame_count as u64)
                .saturating_mul(u64::from(self.source_rate_hz))
                .div_ceil(u64::from(self.target_rate_hz)) as usize)
                .saturating_add(4);
            if self.local_in.len() < needed_in {
                let spare = self.local_in_cap.saturating_sub(self.local_in.len());
                let want = needed_in.saturating_sub(self.local_in.len()).min(spare);
                queue.try_drain_batch(&mut self.local_in, want);
            }

            for _ in 0..frame_count {
                while self.resampled.is_empty() {
                    let Some(sample_i16) = self.local_in.pop_front() else {
                        break;
                    };
                    let norm = f32::from(sample_i16) / 32_768.0;
                    self.converter
                        .push(norm, |out| self.resampled.push_back(out));
                }
                emit_frame(self.resampled.pop_front());
            }
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod cpal_out {
    use std::sync::{Arc, Mutex as StdMutex};

    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{Device, ErrorKind, FromSample, SampleFormat, SizedSample, Stream, StreamConfig};

    use super::ring_render::{PlaybackCallbackRenderer, SharedPlaybackQueue};
    use super::NativeSpeakerHandle;

    pub(crate) struct CpalSpeakerHandle {
        sample_rate_hz: u32,
        queue: Arc<SharedPlaybackQueue>,
        _stream: StdMutex<Option<Stream>>,
    }

    impl NativeSpeakerHandle for CpalSpeakerHandle {
        fn write_pcm(&self, pcm_le: &[u8]) -> Result<(), String> {
            self.queue.write_pcm(pcm_le)
        }

        fn flush(&self) {
            self.queue.flush();
        }

        fn sample_rate_hz(&self) -> u32 {
            self.sample_rate_hz
        }

        fn is_open(&self) -> bool {
            self.queue.is_open()
        }
    }

    fn build_typed_output<T: SizedSample + FromSample<f32>>(
        device: &Device,
        config: StreamConfig,
        source_rate_hz: u32,
        queue: Arc<SharedPlaybackQueue>,
    ) -> Result<Stream, cpal::Error> {
        let channels = usize::from(config.channels.max(1));
        let target_rate_hz = config.sample_rate.max(1);
        let q_render = Arc::clone(&queue);
        let q_err = Arc::clone(&queue);
        let mut renderer =
            PlaybackCallbackRenderer::new(source_rate_hz, target_rate_hz, q_render.flush_epoch());

        device.build_output_stream(
            config,
            move |data: &mut [T], _info: &cpal::OutputCallbackInfo| {
                let mut frames = data.chunks_exact_mut(channels);
                let frame_count = frames.len();
                renderer.render_frames(&q_render, frame_count, |sample| {
                    if let Some(frame) = frames.next() {
                        let out_sample = match sample {
                            Some(s) => T::from_sample(s.clamp(-1.0, 0.999_999_9)),
                            None => T::EQUILIBRIUM,
                        };
                        frame.fill(out_sample);
                    }
                });
            },
            move |error| {
                if !matches!(error.kind(), ErrorKind::Xrun | ErrorKind::DeviceChanged) {
                    q_err.mark_closed();
                }
            },
            None,
        )
    }

    pub(crate) fn open_cpal_speaker(
        sample_rate_hz: u32,
    ) -> Result<Box<dyn NativeSpeakerHandle>, String> {
        let host = cpal::default_host();
        let device = host.default_output_device().ok_or_else(|| {
            "audio_device_unavailable: no default audio output device".to_string()
        })?;
        let supported = device
            .default_output_config()
            .map_err(|err| format!("audio_device_unavailable: default output config: {err}"))?;
        let config = supported.config();
        let queue = Arc::new(SharedPlaybackQueue::new(sample_rate_hz));

        let stream = match supported.sample_format() {
            SampleFormat::F32 => {
                build_typed_output::<f32>(&device, config, sample_rate_hz, Arc::clone(&queue))
            }
            SampleFormat::F64 => {
                build_typed_output::<f64>(&device, config, sample_rate_hz, Arc::clone(&queue))
            }
            SampleFormat::I16 => {
                build_typed_output::<i16>(&device, config, sample_rate_hz, Arc::clone(&queue))
            }
            SampleFormat::I24 => {
                build_typed_output::<cpal::I24>(&device, config, sample_rate_hz, Arc::clone(&queue))
            }
            SampleFormat::I32 => {
                build_typed_output::<i32>(&device, config, sample_rate_hz, Arc::clone(&queue))
            }
            SampleFormat::U16 => {
                build_typed_output::<u16>(&device, config, sample_rate_hz, Arc::clone(&queue))
            }
            other => {
                return Err(format!(
                    "audio_device_unavailable: unsupported output sample format {other:?}"
                ));
            }
        }
        .map_err(|err| format!("audio_device_unavailable: failed to build output stream: {err}"))?;

        stream.play().map_err(|err| {
            format!("audio_device_unavailable: failed to start output stream: {err}")
        })?;

        Ok(Box::new(CpalSpeakerHandle {
            sample_rate_hz,
            queue,
            _stream: StdMutex::new(Some(stream)),
        }))
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
pub(crate) use cpal_out::open_cpal_speaker;

#[cfg(test)]
mod tests {
    use super::ring_render::{PlaybackCallbackRenderer, SharedPlaybackQueue};

    #[test]
    fn playback_ring_renderer_acquires_lock_at_most_once_per_callback_without_reallocating() {
        let queue = SharedPlaybackQueue::new(48_000);
        let initial_cap = queue.capacity();
        assert!(
            initial_cap >= queue.max_samples(),
            "queue must pre-allocate full max_samples capacity upfront"
        );

        // Write more than max_samples to prove bounded drop never grows capacity.
        let mut pcm = Vec::with_capacity(queue.max_samples() * 2);
        for i in 0..queue.max_samples() {
            let s: i16 = if i % 2 == 0 { 16_384 } else { -16_384 };
            pcm.extend_from_slice(&s.to_le_bytes());
        }
        queue.write_pcm(&pcm).unwrap();
        queue.write_pcm(&pcm).unwrap();
        assert_eq!(
            queue.capacity(),
            initial_cap,
            "write_pcm must never reallocate the pre-allocated ring buffer under lock"
        );

        let mut renderer = PlaybackCallbackRenderer::new(48_000, 48_000, queue.flush_epoch());
        let mut out = Vec::with_capacity(1_024);
        renderer.render_frames(&queue, 1_024, |s| out.push(s.unwrap_or(0.0)));
        assert_eq!(out.len(), 1_024);
        assert!(out.iter().any(|&v| v.abs() > 0.25));
        assert_eq!(
            queue.try_lock_attempts(),
            1,
            "real-time callback must acquire try_lock at most once per callback, not per sample"
        );

        // Flush must immediately clear callback-local and shared buffers.
        queue.flush();
        let mut after_flush = Vec::with_capacity(64);
        renderer.render_frames(&queue, 64, |s| after_flush.push(s));
        assert!(
            after_flush.iter().all(Option::is_none),
            "flush must immediately silence buffered callback-local audio"
        );

        queue.mark_closed();
        assert!(!queue.is_open());
        assert!(queue.write_pcm(&[1, 2]).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_speaker_persists_pipe_across_chunks_and_cleans_env_and_tears_down_on_flush() {
        use super::linux_out::open_linux_speaker_with_program;

        let dir = tempfile::tempdir().unwrap();
        let out_file = dir.path().join("played.pcm");
        let env_file = dir.path().join("env.txt");
        let script = dir.path().join("mock_play.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nenv > '{}'\ncat > '{}'\n",
                env_file.display(),
                out_file.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        }

        std::env::set_var("AGISTACK_TEST_LEAK_SECRET", "super-secret-token");
        let handle = open_linux_speaker_with_program(&script, &[], 24_000).unwrap();
        assert_eq!(handle.sample_rate_hz(), 24_000);
        assert!(handle.is_open());

        handle.write_pcm(&[1u8, 2, 3, 4]).unwrap();
        handle.write_pcm(&[5u8, 6, 7, 8]).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        handle.flush();
        assert!(!handle.is_open());
        assert!(handle.write_pcm(&[9u8, 10]).is_err());

        let env_dump = std::fs::read_to_string(&env_file).unwrap_or_default();
        assert!(
            !env_dump.contains("AGISTACK_TEST_LEAK_SECRET"),
            "env_clear() must prevent non-allowlisted secrets from reaching audio subprocesses"
        );
        let played = std::fs::read(&out_file).unwrap_or_default();
        assert_eq!(played, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_speaker_flush_unblocks_blocked_pipe_write_promptly() {
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        use super::linux_out::open_linux_speaker_with_program;
        use super::NativeSpeakerHandle;

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("stalled_play.sh");
        // Child deliberately never reads stdin so >64 KiB pipe writes block in kernel write(2).
        std::fs::write(&script, "#!/bin/sh\nexec sleep 30\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        }

        let handle: Arc<dyn NativeSpeakerHandle> =
            Arc::from(open_linux_speaker_with_program(&script, &[], 24_000).unwrap());
        let writer_handle = Arc::clone(&handle);
        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let started_w = Arc::clone(&started);

        let writer = std::thread::spawn(move || {
            started_w.store(true, std::sync::atomic::Ordering::SeqCst);
            // 256 KiB exceeds default 64 KiB Linux pipe capacity and blocks until flush kills child.
            let big_chunk = vec![0x55u8; 256 * 1024];
            writer_handle.write_pcm(&big_chunk)
        });

        while !started.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(2));
        }
        // Let write_pcm enter the blocking write(2) syscall on the full pipe.
        std::thread::sleep(Duration::from_millis(30));

        let t0 = Instant::now();
        handle.flush();
        let flush_elapsed = t0.elapsed();
        assert!(
            flush_elapsed < Duration::from_millis(200),
            "flush() must not block behind write_pcm() pipe write (took {flush_elapsed:?})"
        );

        let write_res = writer.join().expect("writer thread must not panic");
        let total_elapsed = t0.elapsed();
        assert!(
            write_res.is_err(),
            "blocked write_pcm() must terminate with EPIPE error after flush()"
        );
        assert!(
            total_elapsed < Duration::from_millis(200),
            "flush() must unblock write_pcm() promptly (took {total_elapsed:?})"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_speaker_missing_binary_fails_closed_with_audio_device_unavailable() {
        use std::path::Path;

        use super::linux_out::open_linux_speaker_with_program;

        let err = open_linux_speaker_with_program(Path::new("/nonexistent/pw-play"), &[], 24_000)
            .err()
            .expect("missing binary must fail closed");
        assert!(err.contains("audio_device_unavailable"), "got: {err}");
    }
}
