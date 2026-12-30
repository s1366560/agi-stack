//! Native Rust microphone capture (`NativeMicHandle`), [`NativeAudioBackend`],
//! platform [`DefaultNativeAudioBackend`], and deterministic [`FakeNativeAudioBackend`].
//!
//! - **Linux**: Zero-`libasound2-dev` capture via fixed-path PipeWire (`pw-record`)
//!   -> PulseAudio (`parec`) -> ALSA (`arecord`) with `env_clear()`, allowlisted
//!   audio runtime env vars, and process-group teardown.
//! - **macOS / Windows**: Direct `cpal` (`0.18.2`) capture downmixed to mono and
//!   resampled cleanly via [`crate::native_audio_rate::RateConverter`].

use crate::native_audio_out::NativeSpeakerHandle;
use crate::playback_echo::AudioOutputTopology;

pub use crate::native_audio_fake::FakeNativeAudioBackend;

/// Active native microphone capture stream handle.
pub trait NativeMicHandle: Send + Sync {
    /// Immediately stops microphone capture and releases hardware resources.
    fn stop(&self);
}

/// Callback invoked for each captured mono PCM16 little-endian audio frame.
pub type NativeMicFrameCallback = Box<dyn Fn(Vec<u8>) + Send + Sync>;

/// Platform audio capture and persistent speaker playback abstraction.
pub trait NativeAudioBackend: Send + Sync {
    /// Opens a mono PCM16 microphone capture stream delivering frames of
    /// approximately `frame_ms` milliseconds at `sample_rate_hz`.
    fn open_mic(
        &self,
        sample_rate_hz: u32,
        frame_ms: u32,
        on_frame: NativeMicFrameCallback,
    ) -> Result<Box<dyn NativeMicHandle>, String>;

    /// Opens a persistent mono PCM16 speaker output stream at `sample_rate_hz`.
    fn open_speaker(&self, sample_rate_hz: u32) -> Result<Box<dyn NativeSpeakerHandle>, String>;

    /// Reports the active output topology for [`crate::PlaybackEchoGate`].
    /// Defaults to [`AudioOutputTopology::SharedSpeaker`] (fail-safe echo suppression).
    fn detect_output_topology(&self) -> AudioOutputTopology {
        AudioOutputTopology::SharedSpeaker
    }
}

/// Default OS-native audio backend (`pw-record`/`parec`/`arecord` + `pw-play`/`paplay`/`aplay`
/// on Linux; `cpal` CoreAudio/WASAPI on macOS and Windows).
#[derive(Debug, Default)]
pub struct DefaultNativeAudioBackend;

impl DefaultNativeAudioBackend {
    pub fn new() -> Self {
        Self
    }
}

impl NativeAudioBackend for DefaultNativeAudioBackend {
    fn open_mic(
        &self,
        sample_rate_hz: u32,
        frame_ms: u32,
        on_frame: NativeMicFrameCallback,
    ) -> Result<Box<dyn NativeMicHandle>, String> {
        #[cfg(target_os = "linux")]
        {
            linux_in::open_linux_mic(sample_rate_hz, frame_ms, on_frame)
        }
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            cpal_in::open_cpal_mic(sample_rate_hz, frame_ms, on_frame)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            let _ = (sample_rate_hz, frame_ms, on_frame);
            Err(format!(
                "audio_device_unavailable: unsupported platform '{}'",
                std::env::consts::OS
            ))
        }
    }

    fn open_speaker(&self, sample_rate_hz: u32) -> Result<Box<dyn NativeSpeakerHandle>, String> {
        #[cfg(target_os = "linux")]
        {
            crate::native_audio_out::open_linux_speaker(sample_rate_hz)
        }
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            crate::native_audio_out::open_cpal_speaker(sample_rate_hz)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            let _ = sample_rate_hz;
            Err(format!(
                "audio_device_unavailable: unsupported platform '{}'",
                std::env::consts::OS
            ))
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_in {
    use std::io::Read as _;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};
    use std::thread::JoinHandle;

    use super::{NativeMicFrameCallback, NativeMicHandle};
    use crate::native_audio_out::{
        build_linux_audio_command, kill_and_reap_process_group, resolve_fixed_linux_tool,
    };

    pub(crate) struct LinuxMicHandle {
        stopped: Arc<AtomicBool>,
        child: StdMutex<Option<Child>>,
        reader: StdMutex<Option<JoinHandle<()>>>,
    }

    impl NativeMicHandle for LinuxMicHandle {
        fn stop(&self) {
            if self.stopped.swap(true, Ordering::SeqCst) {
                return;
            }
            if let Some(mut child) = self.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
                kill_and_reap_process_group(&mut child);
            }
            if let Some(handle) = self.reader.lock().unwrap_or_else(|e| e.into_inner()).take() {
                if handle.thread().id() != std::thread::current().id() {
                    let _ = handle.join();
                }
            }
        }
    }

    impl Drop for LinuxMicHandle {
        fn drop(&mut self) {
            self.stop();
        }
    }

    fn detect_linux_recorder(sample_rate_hz: u32) -> Option<(PathBuf, Vec<String>)> {
        let rate = sample_rate_hz.to_string();
        if let Some(bin) = resolve_fixed_linux_tool(&["/usr/bin/pw-record", "/bin/pw-record"]) {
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
        if let Some(bin) = resolve_fixed_linux_tool(&["/usr/bin/parec", "/bin/parec"]) {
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
        if let Some(bin) = resolve_fixed_linux_tool(&["/usr/bin/arecord", "/bin/arecord"]) {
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

    pub(crate) fn open_linux_mic_with_program(
        program: &Path,
        args: &[String],
        sample_rate_hz: u32,
        frame_ms: u32,
        on_frame: NativeMicFrameCallback,
    ) -> Result<Box<dyn NativeMicHandle>, String> {
        let samples_per_frame =
            ((u64::from(sample_rate_hz) * u64::from(frame_ms.max(1))) / 1_000).max(1) as usize;
        let frame_bytes = samples_per_frame * 2;

        let mut child = build_linux_audio_command(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| format!("audio_device_unavailable: {}: {err}", program.display()))?;
        let mut stdout = child.stdout.take().ok_or_else(|| {
            kill_and_reap_process_group(&mut child);
            format!(
                "audio_device_unavailable: {} stdout unavailable",
                program.display()
            )
        })?;

        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_reader = Arc::clone(&stopped);
        let reader = std::thread::Builder::new()
            .name("agistack-linux-mic".into())
            .spawn(move || {
                let mut buf = vec![0u8; frame_bytes];
                let mut filled = 0usize;
                while !stopped_reader.load(Ordering::Acquire) {
                    match stdout.read(&mut buf[filled..]) {
                        Ok(0) => break,
                        Ok(n) => {
                            filled += n;
                            if filled == frame_bytes {
                                if !stopped_reader.load(Ordering::Acquire) {
                                    on_frame(buf.clone());
                                }
                                filled = 0;
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            })
            .map_err(|err| {
                kill_and_reap_process_group(&mut child);
                format!("audio_device_unavailable: mic reader thread spawn failed: {err}")
            })?;

        Ok(Box::new(LinuxMicHandle {
            stopped,
            child: StdMutex::new(Some(child)),
            reader: StdMutex::new(Some(reader)),
        }))
    }

    pub(crate) fn open_linux_mic(
        sample_rate_hz: u32,
        frame_ms: u32,
        on_frame: NativeMicFrameCallback,
    ) -> Result<Box<dyn NativeMicHandle>, String> {
        let (program, args) = detect_linux_recorder(sample_rate_hz).ok_or_else(|| {
            "audio_device_unavailable: none of pw-record, parec, or arecord found under /usr/bin or /bin"
                .to_string()
        })?;
        open_linux_mic_with_program(&program, &args, sample_rate_hz, frame_ms, on_frame)
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod cpal_in {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};

    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{Device, FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig};

    use super::{NativeMicFrameCallback, NativeMicHandle};
    use crate::native_audio_rate::RateConverter;

    pub(crate) struct CpalMicHandle {
        stopped: Arc<AtomicBool>,
        stream: StdMutex<Option<Stream>>,
    }

    impl NativeMicHandle for CpalMicHandle {
        fn stop(&self) {
            self.stopped.store(true, Ordering::SeqCst);
            self.stream.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
    }

    impl Drop for CpalMicHandle {
        fn drop(&mut self) {
            self.stop();
        }
    }

    fn build_typed_input<T: SizedSample>(
        device: &Device,
        config: StreamConfig,
        target_rate_hz: u32,
        frame_samples: usize,
        stopped: Arc<AtomicBool>,
        on_frame: NativeMicFrameCallback,
    ) -> Result<Stream, cpal::Error>
    where
        f32: FromSample<T>,
    {
        let channels = usize::from(config.channels.max(1));
        let mut converter = RateConverter::new(config.sample_rate.max(1), target_rate_hz);
        let mut frame_bytes = Vec::with_capacity(frame_samples * 2);

        device.build_input_stream(
            config,
            move |data: &[T], _info: &cpal::InputCallbackInfo| {
                if stopped.load(Ordering::Acquire) {
                    return;
                }
                for frame in data.chunks_exact(channels) {
                    let mono = frame
                        .iter()
                        .map(|&sample| f32::from_sample(sample))
                        .sum::<f32>()
                        / (channels as f32);
                    converter.push(mono, |resampled| {
                        let sample_i16 = (resampled.clamp(-1.0, 1.0) * 32_767.0).round() as i16;
                        frame_bytes.extend_from_slice(&sample_i16.to_le_bytes());
                        if frame_bytes.len() == frame_samples * 2 {
                            let complete = std::mem::replace(
                                &mut frame_bytes,
                                Vec::with_capacity(frame_samples * 2),
                            );
                            if !stopped.load(Ordering::Acquire) {
                                on_frame(complete);
                            }
                        }
                    });
                }
            },
            move |error| {
                tracing::debug!(error = %error, "cpal input stream callback error");
            },
            None,
        )
    }

    pub(crate) fn open_cpal_mic(
        sample_rate_hz: u32,
        frame_ms: u32,
        on_frame: NativeMicFrameCallback,
    ) -> Result<Box<dyn NativeMicHandle>, String> {
        let host = cpal::default_host();
        let device = host
            .default_input_device()
            .ok_or_else(|| "audio_device_unavailable: no default audio input device".to_string())?;
        let supported = device
            .default_input_config()
            .map_err(|err| format!("audio_device_unavailable: default input config: {err}"))?;
        let config = supported.config();
        let frame_samples =
            ((u64::from(sample_rate_hz) * u64::from(frame_ms.max(1))) / 1_000).max(1) as usize;
        let stopped = Arc::new(AtomicBool::new(false));

        let stream = match supported.sample_format() {
            SampleFormat::F32 => build_typed_input::<f32>(
                &device,
                config,
                sample_rate_hz,
                frame_samples,
                Arc::clone(&stopped),
                on_frame,
            ),
            SampleFormat::F64 => build_typed_input::<f64>(
                &device,
                config,
                sample_rate_hz,
                frame_samples,
                Arc::clone(&stopped),
                on_frame,
            ),
            SampleFormat::I16 => build_typed_input::<i16>(
                &device,
                config,
                sample_rate_hz,
                frame_samples,
                Arc::clone(&stopped),
                on_frame,
            ),
            SampleFormat::I24 => build_typed_input::<cpal::I24>(
                &device,
                config,
                sample_rate_hz,
                frame_samples,
                Arc::clone(&stopped),
                on_frame,
            ),
            SampleFormat::I32 => build_typed_input::<i32>(
                &device,
                config,
                sample_rate_hz,
                frame_samples,
                Arc::clone(&stopped),
                on_frame,
            ),
            SampleFormat::U16 => build_typed_input::<u16>(
                &device,
                config,
                sample_rate_hz,
                frame_samples,
                Arc::clone(&stopped),
                on_frame,
            ),
            other => {
                return Err(format!(
                    "audio_device_unavailable: unsupported input sample format {other:?}"
                ));
            }
        }
        .map_err(|err| format!("audio_device_unavailable: failed to build input stream: {err}"))?;

        stream.play().map_err(|err| {
            format!("audio_device_unavailable: failed to start input stream: {err}")
        })?;

        Ok(Box::new(CpalMicHandle {
            stopped,
            stream: StdMutex::new(Some(stream)),
        }))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::path::Path;
    use std::sync::{Arc, Mutex as StdMutex};

    use super::linux_in::open_linux_mic_with_program;

    #[test]
    fn linux_mic_reads_framed_pcm16_with_sanitized_env_and_stops_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let env_file = dir.path().join("mic_env.txt");
        let script = dir.path().join("mock_record.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nenv > '{}'\nhead -c 640 /dev/zero\nexec sleep 30\n",
                env_file.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        }

        std::env::set_var("AGISTACK_TEST_MIC_SECRET", "do-not-leak");
        let received: Arc<StdMutex<Vec<Vec<u8>>>> = Arc::new(StdMutex::new(Vec::new()));
        let rx_clone = Arc::clone(&received);
        let handle = open_linux_mic_with_program(
            &script,
            &[],
            16_000,
            20,
            Box::new(move |frame| {
                rx_clone.lock().unwrap().push(frame);
            }),
        )
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while received.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(received.lock().unwrap().len(), 1);
        assert_eq!(received.lock().unwrap()[0].len(), 640);

        // Stopping must immediately kill the sleeping subprocess and join cleanly.
        handle.stop();
        let env_dump = std::fs::read_to_string(&env_file).unwrap_or_default();
        assert!(!env_dump.contains("AGISTACK_TEST_MIC_SECRET"));
    }

    #[test]
    fn linux_mic_stop_called_from_callback_thread_does_not_deadlock() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Condvar;
        use std::time::{Duration, Instant};

        use super::NativeMicHandle;

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("self_stop_record.sh");
        std::fs::write(&script, "#!/bin/sh\nhead -c 640 /dev/zero\nexec sleep 30\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        }

        type MicHandleSlot = Arc<(StdMutex<Option<Arc<dyn NativeMicHandle>>>, Condvar)>;

        let slot: MicHandleSlot = Arc::new((StdMutex::new(None), Condvar::new()));
        let slot_cb = Arc::clone(&slot);
        let done = Arc::new(AtomicBool::new(false));
        let done_cb = Arc::clone(&done);

        let handle: Arc<dyn NativeMicHandle> = Arc::from(
            open_linux_mic_with_program(
                &script,
                &[],
                16_000,
                20,
                Box::new(move |_frame| {
                    let (lock, cv) = &*slot_cb;
                    let guard = lock.lock().unwrap();
                    let (guard, _) = cv
                        .wait_timeout_while(guard, Duration::from_secs(2), |opt| opt.is_none())
                        .unwrap();
                    let maybe = guard.clone();
                    drop(guard);
                    if let Some(h) = maybe {
                        h.stop();
                        done_cb.store(true, Ordering::SeqCst);
                    }
                }),
            )
            .unwrap(),
        );
        {
            let (lock, cv) = &*slot;
            *lock.lock().unwrap() = Some(Arc::clone(&handle));
            cv.notify_all();
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        while !done.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "LinuxMicHandle::stop called from reader thread must not self-join deadlock"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        handle.stop();
    }

    #[test]
    fn linux_mic_missing_binary_fails_closed_with_audio_device_unavailable() {
        let err = open_linux_mic_with_program(
            Path::new("/nonexistent/pw-record"),
            &[],
            16_000,
            20,
            Box::new(|_| {}),
        )
        .err()
        .expect("missing binary must fail closed");
        assert!(err.contains("audio_device_unavailable"), "got: {err}");
    }
}
