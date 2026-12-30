//! Managed native `video/mp4` + legacy `video/webm` screen recording lifecycle,
//! synchronous `HudClearForRecording` handshake, window-scope resolution, and
//! non-blocking teardown for [`DesktopControlPort`].
//!
//! Security invariants:
//! - Duration is strictly clamped to `1..=15` seconds (`1_000..=15_000` ms) and
//!   frame rate to `1..=30` fps.
//! - Active recordings are namespaced by `(plugin_id, recording_id)` so one
//!   plugin can never abort or overwrite another plugin's active recording.
//! - `WindowLock` and explicit `window_id` recordings resolve exact visible
//!   window bounds or fail closed (`recording_window_capture_unavailable`);
//!   they never silently widen to full screen.
//! - When a live native UI companion is attached, `execute_record_start` awaits
//!   `NativeSurfaceSupervisor::request_hud_clear_for_recording(500 ms)` strictly
//!   BEFORE frame 0 so private voice transcripts never enter recordings.
//! - Any `DesktopEpoch` bump, `release_plugin_generation`, or `revoke_plugin`
//!   aborts active native encoders and unlinks partial staging files on
//!   blocking worker threads (never blocking Tokio async workers).

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use agistack_runtime::DesktopLeaseScope;
use serde_json::{json, Value};
use tokio::task::JoinHandle;

use crate::arbiter::DesktopHardwareArbiter;
use crate::driver::DisplayInfo;
use crate::native_recording::{
    DefaultNativeRecorderBackend, NativeRecorderBackend, NativeRecordingHandle,
    NativeRecordingRequest, RecordingRegion, RECORDING_WINDOW_CAPTURE_UNAVAILABLE,
};
use crate::port::DesktopControlPort;

#[path = "port_recording_storage.rs"]
mod storage;

#[cfg(test)]
pub(crate) use storage::resolve_managed_recordings_dir;
pub use storage::{
    persist_managed_recording, validate_recording_bytes, RecordingFormat, MAX_RECORDING_BYTES,
};

pub const MIN_RECORDING_DURATION_MS: u64 = 1_000;
pub const MAX_RECORDING_DURATION_MS: u64 = 15_000;
pub const DEFAULT_RECORDING_DURATION_MS: u64 = 5_000;
pub const MIN_RECORDING_FPS: u16 = 1;
pub const MAX_RECORDING_FPS: u16 = 30;
pub const DEFAULT_RECORDING_FPS: u16 = 15;
pub const HUD_CLEAR_FOR_RECORDING_TIMEOUT: Duration = Duration::from_millis(500);

pub(crate) struct ActiveRecordingEntry {
    pub(crate) generation: u64,
    pub(crate) display_id: Option<String>,
    pub(crate) window_id: Option<String>,
    pub(crate) max_duration_ms: u64,
    pub(crate) start_epoch: u64,
    pub(crate) staging_path: PathBuf,
    pub(crate) handle: Arc<dyn NativeRecordingHandle>,
}

enum RecordingSlot {
    Starting { generation: u64, start_epoch: u64 },
    Active(ActiveRecordingEntry),
}

struct RecordingRegistryState {
    active: HashMap<(String, String), RecordingSlot>,
    last_cleared_epoch: u64,
}

pub(crate) struct RecordingRegistry {
    arbiter: Arc<DesktopHardwareArbiter>,
    backend: StdMutex<Arc<dyn NativeRecorderBackend>>,
    state: StdMutex<RecordingRegistryState>,
    epoch_watcher: StdMutex<Option<JoinHandle<()>>>,
}

impl Drop for RecordingRegistry {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct RecordingReservationGuard {
    registry: Arc<RecordingRegistry>,
    plugin_id: String,
    recording_id: String,
    generation: u64,
    start_epoch: u64,
    armed: bool,
}

impl RecordingReservationGuard {
    fn new(
        registry: Arc<RecordingRegistry>,
        plugin_id: String,
        recording_id: String,
        generation: u64,
        start_epoch: u64,
    ) -> Self {
        Self {
            registry,
            plugin_id,
            recording_id,
            generation,
            start_epoch,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for RecordingReservationGuard {
    fn drop(&mut self) {
        if self.armed {
            self.registry.cancel_starting(
                &self.plugin_id,
                &self.recording_id,
                self.generation,
                self.start_epoch,
            );
        }
    }
}

impl RecordingRegistry {
    pub(crate) fn with_default_backend(arbiter: Arc<DesktopHardwareArbiter>) -> Self {
        Self {
            arbiter,
            backend: StdMutex::new(Arc::new(DefaultNativeRecorderBackend::new())),
            state: StdMutex::new(RecordingRegistryState {
                active: HashMap::new(),
                last_cleared_epoch: 0,
            }),
            epoch_watcher: StdMutex::new(None),
        }
    }

    pub(crate) fn set_backend(&self, backend: Arc<dyn NativeRecorderBackend>) {
        *self.backend.lock().unwrap_or_else(|e| e.into_inner()) = backend;
    }

    pub(crate) fn backend(&self) -> Arc<dyn NativeRecorderBackend> {
        Arc::clone(&self.backend.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Probes encoder availability off the Tokio async worker pool so subprocess
    /// probes (Linux) and DLL loads (Windows) never stall async tasks.
    pub(crate) async fn is_encoder_available_async(&self) -> bool {
        let backend = self.backend();
        tokio::task::spawn_blocking(move || backend.is_encoder_available())
            .await
            .unwrap_or(false)
    }

    pub(crate) fn ensure_epoch_watcher(self: &Arc<Self>) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let mut guard = self.epoch_watcher.lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_some_and(|h| !h.is_finished()) {
            return;
        }
        let mut epoch_rx = self.arbiter.subscribe_epoch();
        let _ = *epoch_rx.borrow_and_update();
        let weak_self = Arc::downgrade(self);
        let task = rt.spawn(async move {
            while epoch_rx.changed().await.is_ok() {
                let new_epoch = *epoch_rx.borrow_and_update();
                let Some(reg) = weak_self.upgrade() else {
                    break;
                };
                let removed = reg.take_entries_for_epoch_bump(new_epoch);
                if !removed.is_empty() {
                    let _ = tokio::task::spawn_blocking(move || {
                        removed.iter().for_each(abort_and_cleanup_entry);
                    })
                    .await;
                }
            }
        });
        *guard = Some(task);
    }

    /// Reserves `(plugin_id, recording_id)` before invoking `backend.start()`.
    /// Rejects duplicate active IDs for the same plugin without affecting any
    /// other plugin's namespace.
    pub(crate) fn reserve_slot(
        &self,
        plugin_id: &str,
        recording_id: &str,
        generation: u64,
        start_epoch: u64,
    ) -> Result<(), String> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if start_epoch < st.last_cleared_epoch || self.arbiter.current_epoch() != start_epoch {
            return Err(
                "aborted_by_epoch_bump: desktop epoch changed while starting recording".into(),
            );
        }
        let key = (plugin_id.to_string(), recording_id.to_string());
        if st.active.contains_key(&key) {
            return Err(
                "recording_already_active: recording_id is already active for this plugin".into(),
            );
        }
        st.active.insert(
            key,
            RecordingSlot::Starting {
                generation,
                start_epoch,
            },
        );
        Ok(())
    }

    pub(crate) fn cancel_starting(
        &self,
        plugin_id: &str,
        recording_id: &str,
        generation: u64,
        start_epoch: u64,
    ) {
        let key = (plugin_id.to_string(), recording_id.to_string());
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(
            st.active.get(&key),
            Some(RecordingSlot::Starting {
                generation: g,
                start_epoch: e,
            }) if *g == generation && *e == start_epoch
        ) {
            st.active.remove(&key);
        }
    }

    /// Commits a started recording handle on the blocking thread that spawned
    /// the encoder. If `DesktopEpoch` bumped, the plugin generation/grant was
    /// revoked, or the caller future was cancelled mid-start, aborts the handle
    /// and unlinks its staging file directly on this blocking thread.
    pub(crate) fn commit_active_blocking(
        &self,
        plugin_id: &str,
        recording_id: &str,
        entry: ActiveRecordingEntry,
    ) -> Result<(), String> {
        let key = (plugin_id.to_string(), recording_id.to_string());
        let rejected = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let slot_valid = matches!(
                st.active.get(&key),
                Some(RecordingSlot::Starting {
                    generation,
                    start_epoch,
                }) if *generation == entry.generation && *start_epoch == entry.start_epoch
            );
            let epoch_valid = entry.start_epoch >= st.last_cleared_epoch
                && self.arbiter.current_epoch() == entry.start_epoch;
            if slot_valid && epoch_valid {
                st.active.insert(key, RecordingSlot::Active(entry));
                None
            } else {
                if slot_valid {
                    st.active.remove(&key);
                }
                Some(entry)
            }
        };
        if let Some(entry_to_abort) = rejected {
            abort_and_cleanup_entry(&entry_to_abort);
            return Err(
                "aborted_by_epoch_bump: recording cancelled before registration completed".into(),
            );
        }
        Ok(())
    }

    pub(crate) fn take_owned(
        &self,
        recording_id: &str,
        plugin_id: &str,
        generation: u64,
    ) -> Result<ActiveRecordingEntry, String> {
        let key = (plugin_id.to_string(), recording_id.to_string());
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match st.active.get(&key) {
            Some(RecordingSlot::Active(existing)) => {
                if existing.generation != generation {
                    return Err(
                        "desktop recording is owned by a different plugin generation".into(),
                    );
                }
                match st.active.remove(&key) {
                    Some(RecordingSlot::Active(entry)) => Ok(entry),
                    _ => unreachable!("verified active recording slot must exist"),
                }
            }
            Some(RecordingSlot::Starting { .. }) => {
                Err("recording_starting: recording is still initializing".into())
            }
            None => {
                let owned_by_other = st
                    .active
                    .keys()
                    .any(|(pid, rid)| rid == recording_id && pid != plugin_id);
                if owned_by_other {
                    Err("desktop recording is owned by a different plugin".into())
                } else {
                    Err("recording_not_found: no active native recording with that id".into())
                }
            }
        }
    }

    pub(crate) async fn clear_generation_async(&self, plugin_id: &str, generation: u64) {
        let mut removed = Vec::new();
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<(String, String)> = st
                .active
                .iter()
                .filter(|((pid, _), slot)| {
                    pid == plugin_id
                        && match slot {
                            RecordingSlot::Starting { generation: g, .. } => *g == generation,
                            RecordingSlot::Active(e) => e.generation == generation,
                        }
                })
                .map(|(k, _)| k.clone())
                .collect();
            for key in keys {
                if let Some(RecordingSlot::Active(entry)) = st.active.remove(&key) {
                    removed.push(entry);
                }
            }
        }
        if !removed.is_empty() {
            let _ = tokio::task::spawn_blocking(move || {
                removed.iter().for_each(abort_and_cleanup_entry);
            })
            .await;
        }
    }

    pub(crate) async fn clear_plugin_async(&self, plugin_id: &str) {
        let mut removed = Vec::new();
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<(String, String)> = st
                .active
                .keys()
                .filter(|(pid, _)| pid == plugin_id)
                .cloned()
                .collect();
            for key in keys {
                if let Some(RecordingSlot::Active(entry)) = st.active.remove(&key) {
                    removed.push(entry);
                }
            }
        }
        if !removed.is_empty() {
            let _ = tokio::task::spawn_blocking(move || {
                removed.iter().for_each(abort_and_cleanup_entry);
            })
            .await;
        }
    }

    pub(crate) fn take_entries_for_epoch_bump(&self, new_epoch: u64) -> Vec<ActiveRecordingEntry> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if new_epoch > st.last_cleared_epoch {
            st.last_cleared_epoch = new_epoch;
        }
        let keys: Vec<(String, String)> = st
            .active
            .iter()
            .filter(|(_, slot)| match slot {
                RecordingSlot::Starting { start_epoch, .. } => *start_epoch < new_epoch,
                RecordingSlot::Active(e) => e.start_epoch < new_epoch,
            })
            .map(|(k, _)| k.clone())
            .collect();
        let mut removed = Vec::new();
        for key in keys {
            if let Some(RecordingSlot::Active(entry)) = st.active.remove(&key) {
                removed.push(entry);
            }
        }
        removed
    }

    pub(crate) fn shutdown(&self) {
        if let Some(handle) = self
            .epoch_watcher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.abort();
        }
        let removed: Vec<ActiveRecordingEntry> = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.active
                .drain()
                .filter_map(|(_, slot)| match slot {
                    RecordingSlot::Active(entry) => Some(entry),
                    RecordingSlot::Starting { .. } => None,
                })
                .collect()
        };
        for entry in removed {
            abort_and_cleanup_entry(&entry);
        }
    }
}

fn abort_and_cleanup_entry(entry: &ActiveRecordingEntry) {
    entry.handle.abort();
    let _ = fs::remove_file(&entry.staging_path);
}

impl DesktopControlPort {
    /// Replaces the native screen recording backend (for deterministic test
    /// doubles or custom host wiring).
    #[must_use]
    pub fn with_recorder_backend(self, backend: Arc<dyn NativeRecorderBackend>) -> Self {
        self.recordings.set_backend(backend);
        self
    }

    async fn resolve_native_display_geometry(
        &self,
        display_id: Option<&str>,
    ) -> Option<DisplayInfo> {
        let displays = self.driver.list_displays().await.ok()?;
        if displays.is_empty() {
            return None;
        }
        if let Some(req_id) = display_id.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(found) = displays.iter().find(|d| d.id == req_id) {
                return Some(found.clone());
            }
        }
        displays
            .iter()
            .find(|d| d.primary)
            .or_else(|| displays.first())
            .cloned()
    }

    async fn resolve_native_window_bounds(
        &self,
        window_id: &str,
    ) -> Result<Option<RecordingRegion>, String> {
        let Ok(windows) = self.driver.list_windows(true).await else {
            return Ok(None);
        };
        if windows.is_empty() {
            // Drivers that do not enumerate windows (e.g. macOS CGWindowID /
            // Windows HWND native resolution) defer strict fail-closed window
            // enforcement to the OS recording encoder.
            return Ok(None);
        }
        let Some(win) = windows.into_iter().find(|w| w.id == window_id) else {
            return Err(format!(
                "{RECORDING_WINDOW_CAPTURE_UNAVAILABLE}: target window '{window_id}' is not present"
            ));
        };
        if win.minimized {
            return Err(format!(
                "{RECORDING_WINDOW_CAPTURE_UNAVAILABLE}: target window '{window_id}' is minimized"
            ));
        }
        let b = win.bounds;
        if !b.x.is_finite()
            || !b.y.is_finite()
            || !b.width.is_finite()
            || !b.height.is_finite()
            || b.width < 2.0
            || b.height < 2.0
        {
            return Err(format!(
                "{RECORDING_WINDOW_CAPTURE_UNAVAILABLE}: target window '{window_id}' has invalid bounds"
            ));
        }
        let width = (b.width.floor() as u32) & !1;
        let height = (b.height.floor() as u32) & !1;
        if width < 2 || height < 2 {
            return Err(format!(
                "{RECORDING_WINDOW_CAPTURE_UNAVAILABLE}: target window '{window_id}' bounds are smaller than 2x2"
            ));
        }
        Ok(Some(RecordingRegion {
            x: b.x.round() as i32,
            y: b.y.round() as i32,
            width,
            height,
        }))
    }

    pub(crate) async fn execute_record_start(
        &self,
        scope: &DesktopLeaseScope,
        recording_id: Option<String>,
        display_id: Option<String>,
        window_id: Option<String>,
        fps: Option<u16>,
        max_duration_ms: Option<u64>,
    ) -> Result<Value, String> {
        storage::validate_recording_plugin_id(&scope.plugin_id)?;
        let data_dir = self
            .data_dir
            .as_ref()
            .ok_or_else(|| "desktop recording storage data_dir is not configured".to_string())?
            .clone();
        let rec_id = storage::validate_or_generate_recording_id(recording_id.as_deref())?;
        let effective_window = self
            .resolve_effective_capture_window(window_id.as_deref())
            .await?;

        // Resolve strict window bounds or display geometry BEFORE touching disk
        // or starting the encoder so WindowLock/window_id never widens to full screen.
        let (window_bounds, display_geometry) = if let Some(wid) = effective_window.as_deref() {
            (self.resolve_native_window_bounds(wid).await?, None)
        } else {
            (
                None,
                self.resolve_native_display_geometry(display_id.as_deref())
                    .await,
            )
        };

        // Validate and prepare the symlink-free recordings directory BEFORE encoding.
        let plugin_id_for_dir = scope.plugin_id.clone();
        let data_dir_for_check = data_dir.clone();
        let recordings_dir = tokio::task::spawn_blocking(move || {
            storage::resolve_managed_recordings_dir(&data_dir_for_check, &plugin_id_for_dir)
        })
        .await
        .map_err(|e| format!("recording directory task failed: {e}"))??;

        let clamped_ms = max_duration_ms
            .unwrap_or(DEFAULT_RECORDING_DURATION_MS)
            .clamp(MIN_RECORDING_DURATION_MS, MAX_RECORDING_DURATION_MS);
        let clamped_fps = fps
            .unwrap_or(DEFAULT_RECORDING_FPS)
            .clamp(MIN_RECORDING_FPS, MAX_RECORDING_FPS);

        // Synchronous HUD transcript-clear barrier strictly BEFORE frame 0 so
        // private voice subtitles never leak into screen recordings.
        if let Some(supervisor) = self.companion_supervisor() {
            supervisor
                .request_hud_clear_for_recording(HUD_CLEAR_FOR_RECORDING_TIMEOUT)
                .await?;
        }

        self.recordings.ensure_epoch_watcher();
        let start_epoch = self.arbiter.current_epoch();
        self.recordings
            .reserve_slot(&scope.plugin_id, &rec_id, scope.generation, start_epoch)?;
        let mut reservation = RecordingReservationGuard::new(
            Arc::clone(&self.recordings),
            scope.plugin_id.clone(),
            rec_id.clone(),
            scope.generation,
            start_epoch,
        );

        let staging_path = recordings_dir.join(format!(
            ".partial-{rec_id}-{}.mp4",
            uuid::Uuid::new_v4().simple()
        ));
        let request = NativeRecordingRequest {
            recording_id: rec_id.clone(),
            display_id: display_id.clone(),
            window_id: effective_window.clone(),
            window_bounds,
            display_geometry,
            fps: clamped_fps,
            max_duration_ms: clamped_ms,
            staging_path: staging_path.clone(),
        };

        let backend = self.recordings.backend();
        let registry = Arc::clone(&self.recordings);
        let plugin_for_spawn = scope.plugin_id.clone();
        let rec_id_for_spawn = rec_id.clone();
        let display_for_spawn = display_id.clone();
        let window_for_spawn = effective_window.clone();
        let generation = scope.generation;
        let staging_for_spawn = staging_path.clone();

        tokio::task::spawn_blocking(move || match backend.start(request) {
            Ok(started_handle) => {
                let entry = ActiveRecordingEntry {
                    generation,
                    display_id: display_for_spawn,
                    window_id: window_for_spawn,
                    max_duration_ms: clamped_ms,
                    start_epoch,
                    staging_path: staging_for_spawn,
                    handle: Arc::from(started_handle),
                };
                registry.commit_active_blocking(&plugin_for_spawn, &rec_id_for_spawn, entry)
            }
            Err(err) => {
                let _ = fs::remove_file(&staging_for_spawn);
                registry.cancel_starting(
                    &plugin_for_spawn,
                    &rec_id_for_spawn,
                    generation,
                    start_epoch,
                );
                Err(err)
            }
        })
        .await
        .map_err(|e| {
            let _ = fs::remove_file(&staging_path);
            format!("native recording start task failed: {e}")
        })??;

        reservation.disarm();
        let started_at_ms = storage::now_ms();
        let duration_seconds = clamped_ms.div_ceil(1_000).clamp(1, 15) as u8;
        Ok(json!({
            "recording_id": rec_id,
            "status": "recording",
            "mime_type": RecordingFormat::Mp4.mime_type(),
            "max_duration_ms": clamped_ms,
            "duration_seconds": duration_seconds,
            "fps": clamped_fps,
            "display_id": display_id,
            "window_id": effective_window,
            "started_at_ms": started_at_ms,
        }))
    }

    pub(crate) async fn execute_record_stop(
        &self,
        scope: &DesktopLeaseScope,
        recording_id: String,
    ) -> Result<Value, String> {
        storage::validate_recording_plugin_id(&scope.plugin_id)?;
        let safe_rec_id = storage::validate_recording_id(&recording_id)?;
        let data_dir = self
            .data_dir
            .as_ref()
            .ok_or_else(|| "desktop recording storage data_dir is not configured".to_string())?
            .clone();

        let entry = self
            .recordings
            .take_owned(&safe_rec_id, &scope.plugin_id, scope.generation)?;

        if self.arbiter.current_epoch() != entry.start_epoch {
            let entry_to_abort = entry;
            let _ = tokio::task::spawn_blocking(move || {
                abort_and_cleanup_entry(&entry_to_abort);
            })
            .await;
            return Err("aborted_by_epoch_bump: recording cancelled by desktop epoch bump".into());
        }

        let handle = Arc::clone(&entry.handle);
        let staging_path = entry.staging_path.clone();
        let output = tokio::task::spawn_blocking(move || {
            let res = handle.stop();
            let _ = fs::remove_file(&staging_path);
            res
        })
        .await
        .map_err(|e| format!("native recording stop task failed: {e}"))??;

        let format = validate_recording_bytes(Some(&output.mime_type), &output.bytes)?;
        let byte_length = output.bytes.len();
        let bytes_owned = output.bytes;
        let plugin_id_owned = scope.plugin_id.clone();
        let rec_id_owned = safe_rec_id.clone();

        let (saved_path, filename, saved_at_ms) = tokio::task::spawn_blocking(move || {
            persist_managed_recording(
                &data_dir,
                &plugin_id_owned,
                &rec_id_owned,
                format,
                &bytes_owned,
            )
        })
        .await
        .map_err(|e| format!("recording persistence task failed: {e}"))??;

        let effective_duration_ms = if output.duration_ms > 0 {
            output.duration_ms
        } else {
            entry.max_duration_ms
        }
        .clamp(MIN_RECORDING_DURATION_MS, MAX_RECORDING_DURATION_MS);
        let duration_seconds = effective_duration_ms.div_ceil(1_000).clamp(1, 15) as u8;

        Ok(json!({
            "recording_id": safe_rec_id,
            "status": "completed",
            "mime_type": format.mime_type(),
            "duration_ms": effective_duration_ms,
            "duration_seconds": duration_seconds,
            "byte_length": byte_length,
            "output_path": saved_path.to_string_lossy(),
            "filename": filename,
            "saved_at_ms": saved_at_ms,
            "display_id": entry.display_id,
            "window_id": entry.window_id,
            "reveal_allowed": true,
        }))
    }
}
