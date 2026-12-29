//! Window-scope fail-closed, cross-plugin duplicate `recording_id` isolation,
//! and non-blocking `Diagnostics` encoder availability tests for
//! [`crate::DesktopControlPort`].

use std::sync::Arc;

use agistack_runtime::{DesktopInspectRequest, PrincipalContext, ScopedDesktopPort};
use serde_json::json;

use super::{assert_no_electron_record_rpcs, call_start, call_stop, scope_for, TempDirGuard};
use crate::arbiter::DesktopHardwareArbiter;
use crate::bridge_client::{FakeSurfaceBridge, SurfaceBridgeTransport};
use crate::consent::ConsentTokenRegistry;
use crate::driver::{ControlBounds, DesktopNativeDriver, WindowInfo};
use crate::driver_fake::FakeDesktopDriver;
use crate::native_recording::{
    FakeNativeRecorderBackend, NativeRecorderBackend, RecordingRegion,
    RECORDING_WINDOW_CAPTURE_UNAVAILABLE,
};
use crate::port::DesktopControlPort;

fn build_isolated_port(
    temp: &TempDirGuard,
) -> (
    DesktopControlPort,
    Arc<FakeDesktopDriver>,
    Arc<FakeSurfaceBridge>,
    Arc<FakeNativeRecorderBackend>,
) {
    let arbiter = Arc::new(DesktopHardwareArbiter::new());
    let consent = Arc::new(ConsentTokenRegistry::new());
    let driver = Arc::new(FakeDesktopDriver::new());
    let bridge = Arc::new(FakeSurfaceBridge::new());
    let recorder = Arc::new(FakeNativeRecorderBackend::new());
    let port = DesktopControlPort::new(
        arbiter,
        consent,
        Arc::clone(&driver) as Arc<dyn DesktopNativeDriver>,
        Arc::clone(&bridge) as Arc<dyn SurfaceBridgeTransport>,
    )
    .with_recorder_backend(Arc::clone(&recorder) as Arc<dyn NativeRecorderBackend>)
    .with_data_dir(temp.path().to_path_buf());
    (port, driver, bridge, recorder)
}

#[tokio::test]
async fn window_lock_and_window_id_never_widen_to_fullscreen_and_fail_closed_when_unresolvable() {
    let temp = TempDirGuard::new("agistack-rec-winscope");
    let (port, driver, bridge, recorder) = build_isolated_port(&temp);
    let scope = scope_for("agistack.opensky");

    // 1. Visible locked window resolves exact even-aligned window_bounds and
    //    NEVER passes display_geometry (no full-screen widening).
    driver.set_windows(vec![WindowInfo {
        id: "win-1".into(),
        title: "Editor".into(),
        app_id: "demo.editor".into(),
        pid: 101,
        bounds: ControlBounds {
            x: 40.0,
            y: 60.0,
            width: 801.0,
            height: 601.0,
        },
        minimized: false,
        display_id: Some("display-1".into()),
    }]);
    driver.set_window_lock(Some("win-1")).await.unwrap();

    let started = call_start(
        &port,
        scope.clone(),
        "rec-win-ok",
        None,
        None,
        Some(15),
        Some(3000),
    )
    .await;
    assert!(
        started.ok,
        "visible locked window should start: {started:?}"
    );
    let reqs = recorder.recorded_starts();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].window_id.as_deref(), Some("win-1"));
    assert_eq!(
        reqs[0].window_bounds,
        Some(RecordingRegion {
            x: 40,
            y: 60,
            width: 800,
            height: 600,
        })
    );
    assert!(
        reqs[0].display_geometry.is_none(),
        "window-scoped recording must never attach full-display geometry"
    );
    let stopped = call_stop(&port, scope.clone(), "rec-win-ok").await;
    assert!(stopped.ok, "stop visible window recording: {stopped:?}");

    // 2. Locked window missing from driver window list fails closed BEFORE
    //    invoking the native encoder (never widens to full screen).
    let starts_before = recorder.start_count();
    driver.set_window_lock(Some("win-missing")).await.unwrap();
    let missing_resp = call_start(
        &port,
        scope.clone(),
        "rec-win-missing",
        None,
        None,
        Some(15),
        Some(3000),
    )
    .await;
    assert!(!missing_resp.ok);
    assert!(
        missing_resp
            .error
            .as_deref()
            .unwrap_or_default()
            .contains(RECORDING_WINDOW_CAPTURE_UNAVAILABLE),
        "missing locked window must fail closed with {RECORDING_WINDOW_CAPTURE_UNAVAILABLE}: {missing_resp:?}"
    );
    assert_eq!(
        recorder.start_count(),
        starts_before,
        "missing locked window must never invoke native recorder"
    );

    // 3. Minimized explicit window_id fails closed with recording_window_capture_unavailable.
    driver.set_window_lock(None).await.unwrap();
    driver.set_windows(vec![WindowInfo {
        id: "win-min".into(),
        title: "Minimized".into(),
        app_id: "demo.editor".into(),
        pid: 102,
        bounds: ControlBounds {
            x: 0.0,
            y: 0.0,
            width: 640.0,
            height: 480.0,
        },
        minimized: true,
        display_id: Some("display-1".into()),
    }]);
    let min_resp = call_start(
        &port,
        scope,
        "rec-win-min",
        None,
        Some("win-min"),
        Some(15),
        Some(3000),
    )
    .await;
    assert!(!min_resp.ok);
    assert!(
        min_resp
            .error
            .as_deref()
            .unwrap_or_default()
            .contains(RECORDING_WINDOW_CAPTURE_UNAVAILABLE),
        "minimized window must fail closed with {RECORDING_WINDOW_CAPTURE_UNAVAILABLE}: {min_resp:?}"
    );
    assert_eq!(recorder.start_count(), starts_before);
    assert_no_electron_record_rpcs(&bridge);
}

#[tokio::test]
async fn duplicate_recording_id_isolates_plugins_and_rejects_same_plugin_collision() {
    let temp = TempDirGuard::new("agistack-rec-plugin-iso");
    let (port, _driver, bridge, recorder) = build_isolated_port(&temp);
    let scope_a = scope_for("plugin.alpha");
    let scope_b = scope_for("plugin.beta");

    // 1. Plugin A starts "rec-shared".
    let start_a = call_start(
        &port,
        scope_a.clone(),
        "rec-shared",
        None,
        None,
        Some(15),
        Some(3000),
    )
    .await;
    assert!(start_a.ok, "plugin A start failed: {start_a:?}");
    let staging_a = recorder.last_staging_path().expect("staging A");
    assert!(staging_a.exists());

    // 2. Plugin B starts the SAME recording_id "rec-shared": must succeed in
    //    its own namespace without aborting or deleting Plugin A's recording.
    let start_b = call_start(
        &port,
        scope_b.clone(),
        "rec-shared",
        None,
        None,
        Some(15),
        Some(3000),
    )
    .await;
    assert!(start_b.ok, "plugin B start failed: {start_b:?}");
    assert_eq!(recorder.start_count(), 2);
    assert_eq!(
        recorder.abort_count(),
        0,
        "plugin B must never abort plugin A's active recording"
    );
    assert!(
        staging_a.exists(),
        "plugin A's partial staging file must remain intact"
    );

    // 3. Same plugin reusing an already-active recording_id fails closed BEFORE
    //    invoking the native encoder, leaving its existing recording active.
    let dup_a = call_start(
        &port,
        scope_a.clone(),
        "rec-shared",
        None,
        None,
        Some(15),
        Some(3000),
    )
    .await;
    assert!(!dup_a.ok);
    assert!(
        dup_a
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("recording_already_active"),
        "duplicate active id for same plugin must fail closed: {dup_a:?}"
    );
    assert_eq!(
        recorder.start_count(),
        2,
        "duplicate active id must reject before invoking backend.start()"
    );
    assert_eq!(recorder.abort_count(), 0);

    // 4. Both plugins stop and persist cleanly under their own isolated directories.
    let stop_a = call_stop(&port, scope_a, "rec-shared").await;
    assert!(stop_a.ok, "plugin A stop failed: {stop_a:?}");
    let path_a = stop_a.data["output_path"].as_str().unwrap();
    assert!(path_a.contains("plugin.alpha"));

    let stop_b = call_stop(&port, scope_b, "rec-shared").await;
    assert!(stop_b.ok, "plugin B stop failed: {stop_b:?}");
    let path_b = stop_b.data["output_path"].as_str().unwrap();
    assert!(path_b.contains("plugin.beta"));
    assert_ne!(path_a, path_b);
    assert_no_electron_record_rpcs(&bridge);
}

#[tokio::test]
async fn diagnostics_offloads_recording_encoder_probe_cleanly() {
    let temp = TempDirGuard::new("agistack-rec-diag");
    let (port, _driver, _bridge, recorder) = build_isolated_port(&temp);
    let scope = scope_for("agistack.opensky");

    recorder.set_encoder_available(false);
    let resp_false = port
        .inspect_call(
            &PrincipalContext::local_desktop(),
            scope.clone(),
            DesktopInspectRequest::Diagnostics,
        )
        .await
        .expect("diagnostics false");
    assert!(resp_false.ok);
    assert_eq!(resp_false.data["recording_encoder_available"], json!(false));

    recorder.set_encoder_available(true);
    let resp_true = port
        .inspect_call(
            &PrincipalContext::local_desktop(),
            scope,
            DesktopInspectRequest::Diagnostics,
        )
        .await
        .expect("diagnostics true");
    assert!(resp_true.ok);
    assert_eq!(resp_true.data["recording_encoder_available"], json!(true));
}
