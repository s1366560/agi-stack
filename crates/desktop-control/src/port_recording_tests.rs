//! Unit tests for managed native `video/mp4` + legacy `video/webm` recording on
//! [`DesktopControlPort`]:
//! - Synchronous `HudClearForRecording` handshake before frame 0
//! - Dual ISO-BMFF `ftyp` (`video/mp4`) and legacy EBML (`video/webm`) validation
//! - Linux missing `ffmpeg` / `libx264` fail-closed (`recording_encoder_unavailable`)
//! - Strict `<data_dir>/plugins/<plugin_id>/recordings/<timestamp>-<id>.{mp4,webm}`
//!   containment, atomic `0o600` POSIX permissions, `1..=15 s` & `1..=30 fps` clamping,
//!   `<= 32 MiB` cap, path traversal & symlink-escape rejection, and partial-file
//!   cleanup on `DesktopEpoch` bump, generation release, and plugin revocation.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agistack_desktop_surface_protocol::{HostToUiMessage, UiToHostMessage};
use agistack_runtime::{
    DesktopInspectRequest, DesktopInspectResponse, DesktopLeaseScope, PrincipalContext,
    ScopedDesktopPort,
};
use serde_json::json;

use super::recording::{
    persist_managed_recording, resolve_managed_recordings_dir, validate_recording_bytes,
    RecordingFormat, MAX_RECORDING_BYTES,
};
use super::DesktopControlPort;
use crate::arbiter::DesktopHardwareArbiter;
use crate::bridge_client::{FakeSurfaceBridge, SurfaceBridgeTransport};
use crate::companion_supervisor_tests::support::{build_harness, fast_test_config};
use crate::consent::ConsentTokenRegistry;
use crate::driver::DesktopNativeDriver;
use crate::driver_fake::FakeDesktopDriver;
use crate::native_recording::{
    sample_valid_mp4_bytes, sample_valid_webm_bytes, FakeNativeRecorderBackend,
    NativeRecorderBackend,
};
#[cfg(target_os = "linux")]
use crate::native_recording::{DefaultNativeRecorderBackend, RECORDING_ENCODER_UNAVAILABLE};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp test dir");
        Self(dir)
    }

    fn path(&self) -> &PathBuf {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn scope_for(plugin_id: &str) -> DesktopLeaseScope {
    DesktopLeaseScope {
        plugin_id: plugin_id.into(),
        generation: 1,
        lease_id: format!("{plugin_id}:1:0"),
    }
}

async fn call_start(
    port: &DesktopControlPort,
    scope: DesktopLeaseScope,
    recording_id: &str,
    display_id: Option<&str>,
    window_id: Option<&str>,
    fps: Option<u16>,
    max_duration_ms: Option<u64>,
) -> DesktopInspectResponse {
    port.inspect_call(
        &PrincipalContext::local_desktop(),
        scope,
        DesktopInspectRequest::RecordStart {
            recording_id: Some(recording_id.into()),
            display_id: display_id.map(str::to_owned),
            window_id: window_id.map(str::to_owned),
            fps,
            max_duration_ms,
        },
    )
    .await
    .expect("RecordStart inspect_call")
}

async fn call_stop(
    port: &DesktopControlPort,
    scope: DesktopLeaseScope,
    recording_id: &str,
) -> DesktopInspectResponse {
    port.inspect_call(
        &PrincipalContext::local_desktop(),
        scope,
        DesktopInspectRequest::RecordStop {
            recording_id: recording_id.into(),
        },
    )
    .await
    .expect("RecordStop inspect_call")
}

fn assert_no_electron_record_rpcs(bridge: &FakeSurfaceBridge) {
    assert!(
        !bridge
            .recorded_calls()
            .iter()
            .any(|c| c.method == "capture.record_start" || c.method == "capture.record_stop"),
        "native screen recording must never invoke Electron capture.record_* RPCs"
    );
}

#[tokio::test]
async fn record_start_awaits_hud_clear_ack_before_encoding_frame_zero() {
    let h = build_harness(fast_test_config());
    h.supervisor
        .on_plugin_activated(
            "agistack.opensky",
            1,
            PathBuf::from("/fake/bin/opensky-ui"),
            "sha256-rec-hud-clear".into(),
            "en".into(),
        )
        .await
        .expect("activate companion");
    let client = h.spawner.next_client(Duration::from_secs(2)).await;
    let _welcome = client.recv(Duration::from_secs(2)).await;

    let port = Arc::clone(&h.port);
    let recorder = Arc::clone(&h.recorder);
    let start_task = tokio::spawn(async move {
        call_start(
            &port,
            scope_for("agistack.opensky"),
            "rec-hud-barrier",
            Some("display-1"),
            None,
            Some(15),
            Some(3_000),
        )
        .await
    });

    let seq = match client
        .recv_until(Duration::from_secs(2), |m| {
            matches!(m, HostToUiMessage::HudClearForRecordingRequest { .. })
        })
        .await
    {
        HostToUiMessage::HudClearForRecordingRequest { seq } => seq,
        _ => unreachable!(),
    };

    // Before the companion acknowledges HUD clear, frame 0 MUST NOT have started!
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(
        recorder.start_count(),
        0,
        "native recorder must not start encoding frame 0 before HudClearForRecordingAck"
    );

    client.send(UiToHostMessage::HudClearForRecordingAck { seq });
    let start_resp = tokio::time::timeout(Duration::from_secs(2), start_task)
        .await
        .expect("RecordStart must finish once HUD clear ack arrives")
        .expect("task join");
    assert!(start_resp.ok, "RecordStart failed: {:?}", start_resp.error);
    assert_eq!(recorder.start_count(), 1);
    assert_no_electron_record_rpcs(&h.aux_bridge);

    // If companion never acks within the 500ms barrier, RecordStart fails closed without starting capture.
    let timeout_resp = call_start(
        &h.port,
        scope_for("agistack.opensky"),
        "rec-hud-timeout",
        Some("display-1"),
        None,
        Some(15),
        Some(2_000),
    )
    .await;
    assert!(
        !timeout_resp.ok,
        "RecordStart must fail closed when HudClearForRecordingAck times out"
    );
    assert!(
        timeout_resp
            .error
            .as_deref()
            .unwrap_or("")
            .contains("hud_clear_timeout"),
        "expected hud_clear_timeout error, got: {:?}",
        timeout_resp.error
    );
    assert_eq!(
        recorder.start_count(),
        1,
        "timed-out HUD clear barrier must prevent recorder.start()"
    );

    h.supervisor.shutdown().await;
}

#[test]
fn recording_validator_accepts_mp4_and_legacy_webm_and_rejects_corrupt_magic() {
    let mp4 = sample_valid_mp4_bytes();
    let webm = sample_valid_webm_bytes();

    // Accepts ISO-BMFF ftyp video/mp4 (explicit MIME, parameterized MIME, and auto-detect).
    assert_eq!(
        validate_recording_bytes(Some("video/mp4"), &mp4).unwrap(),
        RecordingFormat::Mp4
    );
    assert_eq!(
        validate_recording_bytes(Some("video/mp4; codecs=avc1.42E01E"), &mp4).unwrap(),
        RecordingFormat::Mp4
    );
    assert_eq!(
        validate_recording_bytes(None, &mp4).unwrap(),
        RecordingFormat::Mp4
    );

    // Accepts legacy EBML video/webm (explicit MIME, parameterized MIME, and auto-detect).
    assert_eq!(
        validate_recording_bytes(Some("video/webm"), &webm).unwrap(),
        RecordingFormat::Webm
    );
    assert_eq!(
        validate_recording_bytes(Some("video/webm; codecs=vp8"), &webm).unwrap(),
        RecordingFormat::Webm
    );
    assert_eq!(
        validate_recording_bytes(None, &webm).unwrap(),
        RecordingFormat::Webm
    );

    // Rejects corrupt magic, truncated/oversized ftyp box, MIME mismatch, empty, >32 MiB.
    assert!(validate_recording_bytes(Some("video/mp4"), b"not-an-mp4-header").is_err());
    assert!(validate_recording_bytes(Some("video/webm"), b"not-an-ebml-header").is_err());
    assert!(validate_recording_bytes(None, b"garbage-bytes-123456").is_err());
    assert!(validate_recording_bytes(Some("video/mp4"), &webm).is_err());
    assert!(validate_recording_bytes(Some("video/webm"), &mp4).is_err());
    assert!(validate_recording_bytes(Some("audio/wav"), &mp4).is_err());
    assert!(validate_recording_bytes(Some("video/mp4"), &[]).is_err());
    assert!(validate_recording_bytes(
        Some("video/mp4"),
        &[0x00, 0x00, 0x00, 0x08, b'f', b't', b'y', b'p', b'i', b's', b'o', b'm'],
    )
    .is_err());
    assert!(validate_recording_bytes(
        Some("video/mp4"),
        &[0x00, 0x00, 0x00, 0xff, b'f', b't', b'y', b'p', b'i', b's', b'o', b'm'],
    )
    .is_err());
    let mut oversize = sample_valid_mp4_bytes();
    oversize.resize(MAX_RECORDING_BYTES + 1, 0);
    assert!(validate_recording_bytes(Some("video/mp4"), &oversize).is_err());

    // Persist both formats atomically at 0o600 with matching extensions.
    let temp = TempDirGuard::new("agistack-rec-dual-fmt");
    let (mp4_path, mp4_name, _) = persist_managed_recording(
        temp.path(),
        "agistack.opensky",
        "rec-mp4",
        RecordingFormat::Mp4,
        &mp4,
    )
    .expect("persist mp4");
    assert!(mp4_name.ends_with("-rec-mp4.mp4"));
    assert_eq!(fs::read(&mp4_path).unwrap(), mp4);

    let (webm_path, webm_name, _) = persist_managed_recording(
        temp.path(),
        "agistack.opensky",
        "rec-webm",
        RecordingFormat::Webm,
        &webm,
    )
    .expect("persist legacy webm");
    assert!(webm_name.ends_with("-rec-webm.webm"));
    assert_eq!(fs::read(&webm_path).unwrap(), webm);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_missing_ffmpeg_fails_closed_with_recording_encoder_unavailable() {
    let temp = TempDirGuard::new("agistack-rec-no-ffmpeg");
    let data_dir = temp.path().join("data");
    fs::create_dir_all(&data_dir).unwrap();

    let missing_backend = Arc::new(DefaultNativeRecorderBackend::with_linux_ffmpeg_candidates(
        vec![PathBuf::from("/nonexistent/agistack/ffmpeg")],
    ));
    assert!(!missing_backend.is_encoder_available());

    let bridge = Arc::new(FakeSurfaceBridge::new());
    let port = DesktopControlPort::new(
        Arc::new(DesktopHardwareArbiter::new()),
        Arc::new(ConsentTokenRegistry::new()),
        Arc::new(FakeDesktopDriver::new()) as Arc<dyn DesktopNativeDriver>,
        Arc::clone(&bridge) as Arc<dyn SurfaceBridgeTransport>,
    )
    .with_data_dir(data_dir.clone())
    .with_recorder_backend(missing_backend as Arc<dyn NativeRecorderBackend>);

    let resp = call_start(
        &port,
        scope_for("agistack.opensky"),
        "rec-no-ffmpeg",
        Some("display-1"),
        None,
        Some(15),
        Some(2_000),
    )
    .await;
    assert!(!resp.ok, "missing ffmpeg must fail closed");
    assert!(
        resp.error
            .as_deref()
            .unwrap_or("")
            .contains(RECORDING_ENCODER_UNAVAILABLE),
        "expected '{RECORDING_ENCODER_UNAVAILABLE}', got: {:?}",
        resp.error
    );
    assert_no_electron_record_rpcs(&bridge);

    // Executable binary lacking libx264 in `-encoders` output also fails closed.
    use std::os::unix::fs::PermissionsExt;
    let fake_ffmpeg = temp.path().join("fake-ffmpeg-no-x264");
    fs::write(&fake_ffmpeg, "#!/bin/sh\necho ' V..... mpeg4'\nexit 0\n").unwrap();
    fs::set_permissions(&fake_ffmpeg, fs::Permissions::from_mode(0o700)).unwrap();

    let no_x264_backend = Arc::new(DefaultNativeRecorderBackend::with_linux_ffmpeg_candidates(
        vec![fake_ffmpeg],
    ));
    assert!(!no_x264_backend.is_encoder_available());
    let port_no_x264 = DesktopControlPort::new(
        Arc::new(DesktopHardwareArbiter::new()),
        Arc::new(ConsentTokenRegistry::new()),
        Arc::new(FakeDesktopDriver::new()) as Arc<dyn DesktopNativeDriver>,
        Arc::clone(&bridge) as Arc<dyn SurfaceBridgeTransport>,
    )
    .with_data_dir(data_dir)
    .with_recorder_backend(no_x264_backend as Arc<dyn NativeRecorderBackend>);

    let no_x264_resp = call_start(
        &port_no_x264,
        scope_for("agistack.opensky"),
        "rec-no-x264",
        Some("display-1"),
        None,
        Some(15),
        Some(2_000),
    )
    .await;
    assert!(!no_x264_resp.ok);
    assert!(
        no_x264_resp
            .error
            .as_deref()
            .unwrap_or("")
            .contains(RECORDING_ENCODER_UNAVAILABLE),
        "missing libx264 must fail with {RECORDING_ENCODER_UNAVAILABLE}: {:?}",
        no_x264_resp.error
    );
}

#[tokio::test]
async fn desktop_control_recording_writes_strictly_inside_plugin_recordings_dir_and_rejects_traversal(
) {
    let temp = TempDirGuard::new("agistack-rec-test");
    let data_dir = temp.path().join("data");
    let outside_dir = temp.path().join("outside");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&outside_dir).unwrap();

    let mp4_bytes = sample_valid_mp4_bytes();
    let arbiter = Arc::new(DesktopHardwareArbiter::new());
    let consent = Arc::new(ConsentTokenRegistry::new());
    let driver = Arc::new(FakeDesktopDriver::new());
    let bridge = Arc::new(FakeSurfaceBridge::new());
    let recorder = Arc::new(FakeNativeRecorderBackend::new());
    recorder.set_next_output("video/mp4", mp4_bytes.clone(), 5_000);

    let port = DesktopControlPort::new(
        Arc::clone(&arbiter),
        Arc::clone(&consent),
        Arc::clone(&driver) as Arc<dyn DesktopNativeDriver>,
        Arc::clone(&bridge) as Arc<dyn SurfaceBridgeTransport>,
    )
    .with_data_dir(data_dir.clone())
    .with_recorder_backend(Arc::clone(&recorder) as Arc<dyn NativeRecorderBackend>);

    let scope = scope_for("agistack.opensky");

    // 1. Duration clamped 1..=15s, fps clamped 1..=30; saves .mp4 at 0o600.
    let start_resp = call_start(
        &port,
        scope.clone(),
        "rec-safe-1",
        Some("display-1"),
        None,
        Some(60),
        Some(90_000),
    )
    .await;
    assert!(start_resp.ok, "record_start failed: {:?}", start_resp.error);
    assert_eq!(start_resp.data["mime_type"], json!("video/mp4"));
    assert_eq!(start_resp.data["max_duration_ms"], json!(15_000));
    assert_eq!(start_resp.data["fps"], json!(30));
    let recorded_starts = recorder.recorded_starts();
    assert_eq!(recorded_starts.len(), 1);
    assert_eq!(recorded_starts[0].max_duration_ms, 15_000);
    assert_eq!(recorded_starts[0].fps, 30);

    let stop_resp = call_stop(&port, scope.clone(), "rec-safe-1").await;
    assert!(stop_resp.ok, "record_stop failed: {:?}", stop_resp.error);
    assert_eq!(stop_resp.data["mime_type"], json!("video/mp4"));
    let output_path = PathBuf::from(stop_resp.data["output_path"].as_str().unwrap());
    let expected_dir = fs::canonicalize(&data_dir)
        .unwrap()
        .join("plugins")
        .join("agistack.opensky")
        .join("recordings");
    assert_eq!(output_path.parent(), Some(expected_dir.as_path()));
    let file_name = output_path.file_name().unwrap().to_str().unwrap();
    assert!(file_name.ends_with("-rec-safe-1.mp4"));
    assert_eq!(fs::read(&output_path).unwrap(), mp4_bytes);
    assert_no_electron_record_rpcs(&bridge);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&output_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "recording artifact must have mode 0o600");
    }

    // 2. Reject path traversal plugin_ids before invoking recorder or touching filesystem.
    let starts_before_bad = recorder.start_count();
    for bad_plugin in [
        "../escape",
        "agistack/opensky",
        "agistack\\opensky",
        "..",
        ".",
        "bad..id",
        "bad\0id",
    ] {
        let bad_resp = call_start(
            &port,
            scope_for(bad_plugin),
            "rec-bad",
            None,
            None,
            Some(15),
            Some(5000),
        )
        .await;
        assert!(!bad_resp.ok, "malicious plugin_id '{bad_plugin}' must fail");
    }
    assert_eq!(recorder.start_count(), starts_before_bad);

    // 3. Reject path traversal recording_id.
    let bad_rec = call_start(
        &port,
        scope.clone(),
        "../pwn",
        None,
        None,
        Some(15),
        Some(5000),
    )
    .await;
    assert!(!bad_rec.ok, "traversal recording_id must be rejected");

    // 4. Reject symlink escape inside <data_dir>/plugins/<plugin_id>/recordings.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let sym_plugin_dir = data_dir.join("plugins").join("ext.symlink");
        fs::create_dir_all(&sym_plugin_dir).unwrap();
        symlink(&outside_dir, sym_plugin_dir.join("recordings")).unwrap();

        let sym_start = call_start(
            &port,
            scope_for("ext.symlink"),
            "rec-sym",
            None,
            None,
            Some(15),
            Some(2000),
        )
        .await;
        assert!(!sym_start.ok, "symlink escape must be rejected on start");
        assert_eq!(fs::read_dir(&outside_dir).unwrap().count(), 0);
    }

    // 5. Reject payload exceeding 32 MiB byte cap.
    let mut oversize = sample_valid_mp4_bytes();
    oversize.resize(MAX_RECORDING_BYTES + 1, 0);
    recorder.set_next_output("video/mp4", oversize, 5_000);
    assert!(
        call_start(
            &port,
            scope.clone(),
            "rec-big",
            None,
            None,
            Some(15),
            Some(5000),
        )
        .await
        .ok
    );
    assert!(!call_stop(&port, scope.clone(), "rec-big").await.ok);

    // 6. Unconfigured data_dir fails closed.
    let no_dir_port = DesktopControlPort::new(
        Arc::clone(&arbiter),
        Arc::clone(&consent),
        Arc::clone(&driver) as Arc<dyn DesktopNativeDriver>,
        Arc::clone(&bridge) as Arc<dyn SurfaceBridgeTransport>,
    )
    .with_recorder_backend(Arc::clone(&recorder) as Arc<dyn NativeRecorderBackend>);
    assert!(
        !call_start(
            &no_dir_port,
            scope,
            "rec-nodir",
            None,
            None,
            Some(15),
            Some(3000),
        )
        .await
        .ok
    );
    assert_no_electron_record_rpcs(&bridge);
}

#[tokio::test]
async fn desktop_control_recording_enforces_mime_magic_ownership_window_lock_and_partial_cleanup() {
    let temp = TempDirGuard::new("agistack-rec-hardening");
    let data_dir = temp.path().join("data");
    fs::create_dir_all(&data_dir).unwrap();

    let arbiter = Arc::new(DesktopHardwareArbiter::new());
    let consent = Arc::new(ConsentTokenRegistry::new());
    let driver = Arc::new(FakeDesktopDriver::new());
    let bridge = Arc::new(FakeSurfaceBridge::new());
    let recorder = Arc::new(FakeNativeRecorderBackend::new());

    let port = DesktopControlPort::new(
        Arc::clone(&arbiter),
        Arc::clone(&consent),
        Arc::clone(&driver) as Arc<dyn DesktopNativeDriver>,
        Arc::clone(&bridge) as Arc<dyn SurfaceBridgeTransport>,
    )
    .with_data_dir(data_dir)
    .with_recorder_backend(Arc::clone(&recorder) as Arc<dyn NativeRecorderBackend>);

    let scope_a = scope_for("agistack.opensky");
    let scope_b = scope_for("ext.other");

    // 1. Cross-plugin stop is rejected without removing recording; clamps fps >= 1 & ms >= 1000.
    let started = call_start(
        &port,
        scope_a.clone(),
        "rec-own",
        None,
        None,
        Some(0),
        Some(100),
    )
    .await;
    assert!(started.ok);
    assert_eq!(started.data["max_duration_ms"], json!(1_000));
    assert_eq!(started.data["fps"], json!(1));
    assert!(!call_stop(&port, scope_b, "rec-own").await.ok);

    // 2. Non-video MIME type is rejected.
    recorder.set_next_output("audio/wav", sample_valid_mp4_bytes(), 2_000);
    assert!(!call_stop(&port, scope_a.clone(), "rec-own").await.ok);

    // 3. Corrupt magic bytes are rejected.
    recorder.set_next_output("video/mp4", b"not-an-mp4-header".to_vec(), 2_000);
    assert!(
        call_start(
            &port,
            scope_a.clone(),
            "rec-magic",
            None,
            None,
            Some(15),
            Some(2000),
        )
        .await
        .ok
    );
    assert!(!call_stop(&port, scope_a.clone(), "rec-magic").await.ok);

    // 4. DesktopEpoch bump aborts active recording and unlinks its partial staging file.
    recorder.set_next_output("video/mp4", sample_valid_mp4_bytes(), 2_000);
    assert!(
        call_start(
            &port,
            scope_a.clone(),
            "rec-epoch-abort",
            None,
            None,
            Some(15),
            Some(5000),
        )
        .await
        .ok
    );
    let epoch_staging = recorder.last_staging_path().expect("staging file path");
    assert!(epoch_staging.exists());
    arbiter.bump_epoch();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while epoch_staging.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !epoch_staging.exists(),
        "DesktopEpoch bump must abort recording and unlink partial staging file"
    );
    assert!(recorder.abort_count() >= 1);

    // 5. release_plugin_generation and revoke_plugin abort recordings & unlink staging files.
    assert!(
        call_start(
            &port,
            scope_a.clone(),
            "rec-gen-abort",
            None,
            None,
            Some(15),
            Some(5000),
        )
        .await
        .ok
    );
    let gen_staging = recorder.last_staging_path().unwrap();
    assert!(gen_staging.exists());
    port.release_plugin_generation("agistack.opensky", 1)
        .await
        .unwrap();
    assert!(!gen_staging.exists());

    assert!(
        call_start(
            &port,
            scope_a.clone(),
            "rec-rev-abort",
            None,
            None,
            Some(15),
            Some(5000),
        )
        .await
        .ok
    );
    let rev_staging = recorder.last_staging_path().unwrap();
    assert!(rev_staging.exists());
    port.revoke_plugin("agistack.opensky").await.unwrap();
    assert!(!rev_staging.exists());

    // 6. WindowLock rejects recording a different window_id.
    driver.set_window_lock(Some("win-locked")).await.unwrap();
    assert!(
        !call_start(
            &port,
            scope_a,
            "rec-lock",
            None,
            Some("win-other"),
            Some(15),
            Some(2000),
        )
        .await
        .ok
    );
    assert_no_electron_record_rpcs(&bridge);
}

#[test]
fn managed_recording_dir_and_file_creation_are_atomic_and_concurrent_safe() {
    let temp = TempDirGuard::new("agistack-rec-concurrent");
    let data_dir = temp.path().join("fresh-data");

    let mut handles = Vec::new();
    for idx in 0..8 {
        let dir = data_dir.clone();
        handles.push(std::thread::spawn(move || {
            let bytes = sample_valid_mp4_bytes();
            let rec_id = format!("rec-conc-{idx}");
            persist_managed_recording(
                &dir,
                "agistack.opensky",
                &rec_id,
                RecordingFormat::Mp4,
                &bytes,
            )
        }));
    }

    let mut saved_paths = Vec::new();
    for handle in handles {
        let (path, filename, _saved_at) = handle.join().unwrap().unwrap();
        assert!(filename.ends_with(".mp4"));
        saved_paths.push(path);
    }
    assert_eq!(saved_paths.len(), 8);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let plugins_dir = data_dir.join("plugins");
        let plugin_dir = plugins_dir.join("agistack.opensky");
        let recordings_dir = plugin_dir.join("recordings");
        for dir in [&plugins_dir, &plugin_dir, &recordings_dir] {
            let mode = fs::metadata(dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
        for path in &saved_paths {
            let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    // Existing regular file at segment path is rejected even after AlreadyExists.
    let blocked_plugin_dir = data_dir.join("plugins").join("ext.blocked");
    fs::create_dir_all(&blocked_plugin_dir).unwrap();
    fs::write(blocked_plugin_dir.join("recordings"), b"not-a-dir").unwrap();
    let err = resolve_managed_recordings_dir(&data_dir, "ext.blocked")
        .expect_err("file at recordings segment must be rejected");
    assert!(err.contains("not a directory"));
}

#[path = "port_recording_isolation_tests.rs"]
mod isolation_tests;
