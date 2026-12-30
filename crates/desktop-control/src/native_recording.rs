//! Cross-platform native screen recording (`video/mp4`) backend, handle trait,
//! OS encoder dispatch, and deterministic [`FakeNativeRecorderBackend`].
//!
//! - **Linux**: Strictly `/usr/bin/ffmpeg` (or `/bin/ffmpeg`), zero shell,
//!   `env_clear()` + display allowlist (`DISPLAY`, `XAUTHORITY`,
//!   `WAYLAND_DISPLAY`, `XDG_RUNTIME_DIR`, `HOME`), process-group isolation
//!   (`setpgid` + `PR_SET_PDEATHSIG`), `libx264` probe, clean `SIGINT` finalize
//!   with `SIGKILL` fallback. Fails closed with `recording_encoder_unavailable`
//!   when `ffmpeg` or `libx264` is absent.
//! - **macOS**: Fixed-path `/usr/sbin/screencapture -v` (AVFoundation /
//!   VideoToolbox H.264), `env_clear()`, process-group isolation, clean
//!   `SIGINT` finalize with `SIGKILL` fallback.
//! - **Windows**: Native Media Foundation (`IMFSinkWriter` H.264) + GDI screen
//!   capture via dynamically loaded `mfplat.dll` / `mfreadwrite.dll`.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use crate::driver::DisplayInfo;

#[cfg(target_os = "linux")]
#[path = "native_recording_linux.rs"]
mod linux_rec;

#[cfg(target_os = "macos")]
#[path = "native_recording_macos.rs"]
mod macos_rec;

#[cfg(target_os = "windows")]
#[path = "native_recording_windows.rs"]
mod windows_rec;

/// Canonical machine-readable error prefix returned when a host lacks a working
/// native `video/mp4` screen recording encoder (for example missing `ffmpeg` or
/// `libx264` on Linux).
pub const RECORDING_ENCODER_UNAVAILABLE: &str = "recording_encoder_unavailable";

/// Canonical machine-readable error prefix returned when a `WindowLock` or
/// explicit `window_id` recording cannot enforce window-scoped capture (never
/// silently widens to full screen).
pub const RECORDING_WINDOW_CAPTURE_UNAVAILABLE: &str = "recording_window_capture_unavailable";

/// Reserved headroom (`512 KiB`) subtracted from the encoder write budget so
/// the finalized MP4 `moov` atom never pushes output past `MAX_RECORDING_BYTES`.
pub const RECORDING_MOOV_HEADROOM_BYTES: usize = 512 * 1024;

/// Maximum encoded stream budget passed to native encoders (`32 MiB - 512 KiB`).
pub const MAX_RECORDING_ENCODE_BYTES: usize =
    crate::port::recording::MAX_RECORDING_BYTES - RECORDING_MOOV_HEADROOM_BYTES;

/// Strict environment variable allowlist forwarded to Linux `ffmpeg` recording
/// processes. Host secrets, IPC tokens, and LLM keys are never passed through.
#[cfg(target_os = "linux")]
pub const LINUX_RECORDING_ALLOWED_ENV_VARS: &[&str] = &[
    "DISPLAY",
    "XAUTHORITY",
    "WAYLAND_DISPLAY",
    "XDG_RUNTIME_DIR",
    "HOME",
];

/// Even-aligned screen-space rectangle describing a resolved target window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordingRegion {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Parameters passed to [`NativeRecorderBackend::start`].
#[derive(Debug, Clone)]
pub struct NativeRecordingRequest {
    pub recording_id: String,
    pub display_id: Option<String>,
    pub window_id: Option<String>,
    pub window_bounds: Option<RecordingRegion>,
    pub display_geometry: Option<DisplayInfo>,
    pub fps: u16,
    pub max_duration_ms: u64,
    /// Host-owned partial staging path strictly inside the managed recordings
    /// directory (mode `0o600` on Unix).
    pub staging_path: PathBuf,
}

/// Completed recording payload returned by [`NativeRecordingHandle::stop`].
#[derive(Debug, Clone)]
pub struct NativeRecordingOutput {
    pub mime_type: String,
    pub bytes: Vec<u8>,
    pub duration_ms: u64,
}

/// Active native screen recording handle owned by [`crate::DesktopControlPort`].
pub trait NativeRecordingHandle: Send + Sync {
    /// Gracefully finalizes container encoding and returns the encoded video bytes.
    fn stop(&self) -> Result<NativeRecordingOutput, String>;

    /// Immediately terminates encoding and unlinks any partial staging file.
    fn abort(&self);

    /// Returns the encoder's staging file path, if any.
    fn staging_path(&self) -> Option<&Path> {
        None
    }
}

/// Platform-native screen recording backend producing validated `video/mp4`
/// (or legacy `video/webm` in compatibility test doubles).
pub trait NativeRecorderBackend: Send + Sync {
    /// Starts a bounded silent screen recording into `request.staging_path`.
    fn start(
        &self,
        request: NativeRecordingRequest,
    ) -> Result<Box<dyn NativeRecordingHandle>, String>;

    /// Non-destructive probe reporting whether a native encoder is available.
    fn is_encoder_available(&self) -> bool {
        true
    }
}

/// Minimal valid ISO-BMFF `ftyp` MP4 byte sequence for deterministic tests.
pub fn sample_valid_mp4_bytes() -> Vec<u8> {
    vec![
        0x00, 0x00, 0x00, 0x18, b'f', b't', b'y', b'p', b'i', b's', b'o', b'm', 0x00, 0x00, 0x02,
        0x00, b'i', b's', b'o', b'm', b'm', b'p', b'4', b'1',
    ]
}

/// Minimal valid EBML legacy WebM byte sequence for deterministic tests.
pub fn sample_valid_webm_bytes() -> Vec<u8> {
    vec![0x1a, 0x45, 0xdf, 0xa3, 0x9f, 0x42, 0x86, 0x81, 0x01]
}

/// Reads at most `max_bytes` from `path` without allocating unbounded memory if
/// a runaway encoder exceeded the 32 MiB cap.
pub(crate) fn read_bounded_recording_file(
    path: &Path,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let file =
        File::open(path).map_err(|e| format!("failed to read staged recording artifact: {e}"))?;
    let mut buf = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed reading staged recording bytes: {e}"))?;
    if buf.is_empty() {
        return Err("empty_recording_payload: native encoder produced 0 bytes".into());
    }
    if buf.len() > max_bytes {
        return Err(
            "recording_size_exceeded: staged recording artifact exceeds 32 MiB limit".into(),
        );
    }
    Ok(buf)
}

#[cfg(unix)]
pub(crate) fn create_private_staging_file(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt as _;

    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map(|_| ())
        .map_err(|e| format!("failed to create private recording staging file: {e}"))
}

#[cfg(not(unix))]
pub(crate) fn create_private_staging_file(path: &Path) -> Result<(), String> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map(|_| ())
        .map_err(|e| format!("failed to create recording staging file: {e}"))
}

/// Default OS-native screen recording backend.
#[derive(Debug)]
pub struct DefaultNativeRecorderBackend {
    #[cfg(target_os = "linux")]
    ffmpeg_candidates: Vec<PathBuf>,
}

impl Default for DefaultNativeRecorderBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl DefaultNativeRecorderBackend {
    pub fn new() -> Self {
        Self {
            #[cfg(target_os = "linux")]
            ffmpeg_candidates: vec![
                PathBuf::from("/usr/bin/ffmpeg"),
                PathBuf::from("/bin/ffmpeg"),
            ],
        }
    }

    /// Overrides the fixed Linux `ffmpeg` candidate paths (for deterministic
    /// fail-closed encoder availability tests).
    #[cfg(target_os = "linux")]
    pub fn with_linux_ffmpeg_candidates(candidates: Vec<PathBuf>) -> Self {
        Self {
            ffmpeg_candidates: candidates,
        }
    }
}

impl NativeRecorderBackend for DefaultNativeRecorderBackend {
    fn start(
        &self,
        request: NativeRecordingRequest,
    ) -> Result<Box<dyn NativeRecordingHandle>, String> {
        #[cfg(target_os = "linux")]
        {
            linux_rec::start_linux_recording(&self.ffmpeg_candidates, request)
        }
        #[cfg(target_os = "macos")]
        {
            macos_rec::start_macos_recording(request)
        }
        #[cfg(target_os = "windows")]
        {
            windows_rec::start_windows_recording(request)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            let _ = request;
            Err(format!(
                "{RECORDING_ENCODER_UNAVAILABLE}: unsupported platform '{}'",
                std::env::consts::OS
            ))
        }
    }

    fn is_encoder_available(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            linux_rec::probe_ffmpeg_libx264(&self.ffmpeg_candidates).is_ok()
        }
        #[cfg(target_os = "macos")]
        {
            macos_rec::is_macos_encoder_available()
        }
        #[cfg(target_os = "windows")]
        {
            windows_rec::is_windows_encoder_available()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            false
        }
    }
}

// ---------------------------------------------------------------------------
// Deterministic test double (`FakeNativeRecorderBackend`)
// ---------------------------------------------------------------------------

struct FakeRecorderState {
    next_mime: String,
    next_bytes: Vec<u8>,
    next_duration_ms: u64,
    fail_starts: VecDeque<String>,
    fail_stops: VecDeque<String>,
    recorded_starts: Vec<NativeRecordingRequest>,
    last_staging_path: Option<PathBuf>,
}

/// Deterministic in-memory [`NativeRecorderBackend`] for unit and integration
/// tests. Creates real private staging files on `start` so tests can verify
/// partial-file cleanup on epoch bumps, generation release, and revocation.
pub struct FakeNativeRecorderBackend {
    state: Arc<StdMutex<FakeRecorderState>>,
    starts: Arc<AtomicUsize>,
    stops: Arc<AtomicUsize>,
    aborts: Arc<AtomicUsize>,
    encoder_available: AtomicBool,
}

impl Default for FakeNativeRecorderBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeNativeRecorderBackend {
    pub fn new() -> Self {
        Self {
            state: Arc::new(StdMutex::new(FakeRecorderState {
                next_mime: "video/mp4".into(),
                next_bytes: sample_valid_mp4_bytes(),
                next_duration_ms: 3_000,
                fail_starts: VecDeque::new(),
                fail_stops: VecDeque::new(),
                recorded_starts: Vec::new(),
                last_staging_path: None,
            })),
            starts: Arc::new(AtomicUsize::new(0)),
            stops: Arc::new(AtomicUsize::new(0)),
            aborts: Arc::new(AtomicUsize::new(0)),
            encoder_available: AtomicBool::new(true),
        }
    }

    pub fn set_encoder_available(&self, available: bool) {
        self.encoder_available.store(available, Ordering::SeqCst);
    }

    pub fn set_next_output(&self, mime_type: impl Into<String>, bytes: Vec<u8>, duration_ms: u64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.next_mime = mime_type.into();
        st.next_bytes = bytes;
        st.next_duration_ms = duration_ms;
    }

    pub fn fail_next_start(&self, err: impl Into<String>) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fail_starts
            .push_back(err.into());
    }

    pub fn fail_next_stop(&self, err: impl Into<String>) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fail_stops
            .push_back(err.into());
    }

    pub fn start_count(&self) -> usize {
        self.starts.load(Ordering::SeqCst)
    }

    pub fn stop_count(&self) -> usize {
        self.stops.load(Ordering::SeqCst)
    }

    pub fn abort_count(&self) -> usize {
        self.aborts.load(Ordering::SeqCst)
    }

    pub fn recorded_starts(&self) -> Vec<NativeRecordingRequest> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .recorded_starts
            .clone()
    }

    pub fn last_staging_path(&self) -> Option<PathBuf> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_staging_path
            .clone()
    }
}

struct FakeRecordingHandle {
    staging_path: PathBuf,
    state: Arc<StdMutex<FakeRecorderState>>,
    stops: Arc<AtomicUsize>,
    aborts: Arc<AtomicUsize>,
    finished: AtomicBool,
}

impl Drop for FakeRecordingHandle {
    fn drop(&mut self) {
        if !self.finished.swap(true, Ordering::SeqCst) {
            let _ = fs::remove_file(&self.staging_path);
        }
    }
}

impl NativeRecordingHandle for FakeRecordingHandle {
    fn stop(&self) -> Result<NativeRecordingOutput, String> {
        self.finished.store(true, Ordering::SeqCst);
        self.stops.fetch_add(1, Ordering::SeqCst);
        let _ = fs::remove_file(&self.staging_path);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(err) = st.fail_stops.pop_front() {
            return Err(err);
        }
        Ok(NativeRecordingOutput {
            mime_type: st.next_mime.clone(),
            bytes: st.next_bytes.clone(),
            duration_ms: st.next_duration_ms,
        })
    }

    fn abort(&self) {
        if !self.finished.swap(true, Ordering::SeqCst) {
            self.aborts.fetch_add(1, Ordering::SeqCst);
        }
        let _ = fs::remove_file(&self.staging_path);
    }

    fn staging_path(&self) -> Option<&Path> {
        Some(&self.staging_path)
    }
}

impl NativeRecorderBackend for FakeNativeRecorderBackend {
    fn start(
        &self,
        request: NativeRecordingRequest,
    ) -> Result<Box<dyn NativeRecordingHandle>, String> {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(err) = st.fail_starts.pop_front() {
                return Err(err);
            }
            create_private_staging_file(&request.staging_path)?;
            let _ = fs::write(&request.staging_path, b"partial-frame-data");
            st.last_staging_path = Some(request.staging_path.clone());
            st.recorded_starts.push(request.clone());
        }
        self.starts.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(FakeRecordingHandle {
            staging_path: request.staging_path,
            state: Arc::clone(&self.state),
            stops: Arc::clone(&self.stops),
            aborts: Arc::clone(&self.aborts),
            finished: AtomicBool::new(false),
        }))
    }

    fn is_encoder_available(&self) -> bool {
        self.encoder_available.load(Ordering::SeqCst)
    }
}
