#![cfg(feature = "in-host")]

//! Cross-tenant recording isolation, RBAC (`agistack.opensky:use`), timed
//! auto-completion persistence, dual `.mp4`/`.webm` read compatibility,
//! `recording_encoder_unavailable` error propagation, and failed-stop
//! non-wedging recovery tests for `agistack.opensky`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agistack_desktop_control::{
    sample_valid_mp4_bytes, sample_valid_webm_bytes, ConsentTokenRegistry, DesktopControlPort,
    DesktopHardwareArbiter, DesktopNativeDriver, FakeDesktopDriver, FakeNativeRecorderBackend,
    FakeSurfaceBridge, NativeRecorderBackend, SurfaceBridgeTransport,
    RECORDING_ENCODER_UNAVAILABLE,
};
use agistack_opensky_contracts::{OpenskyRecordingDto, OpenskyStatusDto, OPENSKY_PLUGIN_ID};
use agistack_opensky_plugin::OpenskyFactory;
use agistack_runtime::{
    HostKernel, InMemoryScopedStorage, PluginFactory, PluginHttpRequest, PluginHttpResponse,
    PrincipalContext, ScopedDesktopPort, ScopedStoragePort,
};
use serde_json::{json, Value};

struct TempDataDir(PathBuf);

impl TempDataDir {
    fn new() -> Self {
        let dir =
            std::env::temp_dir().join(format!("agistack-opensky-rec-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp data_dir");
        Self(dir)
    }
}

impl Drop for TempDataDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct RecordingHarness {
    kernel: HostKernel,
    storage: Arc<InMemoryScopedStorage>,
    bridge: Arc<FakeSurfaceBridge>,
    recorder: Arc<FakeNativeRecorderBackend>,
    data_dir: TempDataDir,
}

async fn setup_recording_harness() -> RecordingHarness {
    let data_dir = TempDataDir::new();
    let kernel = HostKernel::new("desktop");
    let storage = Arc::new(InMemoryScopedStorage::new());
    kernel.attach_storage_port(Arc::clone(&storage) as Arc<dyn ScopedStoragePort>);
    let arbiter = Arc::new(DesktopHardwareArbiter::new());
    let consent = Arc::new(ConsentTokenRegistry::new());
    let driver = Arc::new(FakeDesktopDriver::new());
    let bridge = Arc::new(FakeSurfaceBridge::new());
    let recorder = Arc::new(FakeNativeRecorderBackend::new());
    let port = Arc::new(
        DesktopControlPort::new(
            arbiter,
            consent,
            driver as Arc<dyn DesktopNativeDriver>,
            Arc::clone(&bridge) as Arc<dyn SurfaceBridgeTransport>,
        )
        .with_data_dir(data_dir.0.clone())
        .with_recorder_backend(Arc::clone(&recorder) as Arc<dyn NativeRecorderBackend>),
    );
    kernel.attach_desktop_port(port as Arc<dyn ScopedDesktopPort>);

    let plugin = OpenskyFactory::new().build();
    let grants = plugin.manifest().permissions.required.clone();
    kernel
        .mount_plugin(plugin, None, Some(grants))
        .await
        .expect("mount agistack.opensky");

    RecordingHarness {
        kernel,
        storage,
        bridge,
        recorder,
        data_dir,
    }
}

async fn call_route_as(
    kernel: &HostKernel,
    principal: &PrincipalContext,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> PluginHttpResponse {
    let matched = kernel
        .routes()
        .match_route(OPENSKY_PLUGIN_ID, method, path)
        .unwrap_or_else(|| panic!("route '{method} {path}' not registered"));
    let req = PluginHttpRequest {
        method: method.to_string(),
        plugin_id: OPENSKY_PLUGIN_ID.to_string(),
        relative_path: path.to_string(),
        full_path: format!("/api/v1/p/{OPENSKY_PLUGIN_ID}{path}"),
        path_params: matched.path_params,
        query: BTreeMap::new(),
        headers: BTreeMap::new(),
        body: body
            .map(|v| serde_json::to_vec(&v).unwrap())
            .unwrap_or_default(),
        principal: principal.clone(),
        trace_id: "test-trace".into(),
    };
    (matched.handler)(req).await
}

fn parse_json<T: serde::de::DeserializeOwned>(resp: &PluginHttpResponse) -> T {
    let bytes = resp.body_bytes();
    serde_json::from_slice(bytes).unwrap_or_else(|e| {
        panic!(
            "failed to decode JSON (status {}): {e}; body={}",
            resp.status,
            String::from_utf8_lossy(bytes)
        )
    })
}

fn principal_for(tenant_id: &str, user_id: &str, role: &str, perms: &[&str]) -> PrincipalContext {
    PrincipalContext {
        tenant_id: tenant_id.into(),
        user_id: user_id.into(),
        email: format!("{user_id}@{tenant_id}.local"),
        role: role.into(),
        permissions: perms.iter().map(|p| (*p).to_string()).collect(),
        auth_method: "session".into(),
    }
}

fn assert_no_electron_record_rpcs(bridge: &FakeSurfaceBridge) {
    assert!(
        !bridge
            .recorded_calls()
            .iter()
            .any(|c| c.method == "capture.record_start" || c.method == "capture.record_stop"),
        "opensky recordings must never invoke Electron capture.record_* RPCs"
    );
}

#[tokio::test]
async fn opensky_recordings_route_lists_both_mp4_and_legacy_webm_entries() {
    let h = setup_recording_harness().await;
    let mp4 = sample_valid_mp4_bytes();
    let webm = sample_valid_webm_bytes();
    h.recorder.set_next_output("video/mp4", mp4.clone(), 4_000);

    let tenant_a = principal_for("tenant-dual", "alice", "member", &["agistack.opensky:use"]);
    let tenant_b = principal_for("tenant-other", "bob", "member", &["agistack.opensky:use"]);

    // 1. Seed a legacy `.webm` recording on disk + in Tenant A's scoped KV history
    //    plus an unsupported `.txt` entry that must be filtered out.
    let rec_dir = h
        .data_dir
        .0
        .join("plugins")
        .join(OPENSKY_PLUGIN_ID)
        .join("recordings");
    std::fs::create_dir_all(&rec_dir).unwrap();
    let legacy_webm_path = rec_dir.join("1700000000000-rec-legacy.webm");
    std::fs::write(&legacy_webm_path, &webm).unwrap();

    let legacy_dto = OpenskyRecordingDto {
        id: "rec-legacy".into(),
        status: "completed".into(),
        duration_seconds: 5,
        display_id: Some("display-1".into()),
        window_id: None,
        output_path: Some(legacy_webm_path.to_string_lossy().into_owned()),
        started_at_ms: 1_700_000_000_000,
        completed_at_ms: Some(1_700_000_005_000),
    };
    h.storage
        .set_value(
            &tenant_a.tenant_id,
            OPENSKY_PLUGIN_ID,
            "opensky:recording:rec-legacy",
            serde_json::to_value(&legacy_dto).unwrap(),
        )
        .await
        .unwrap();

    let bogus_dto = OpenskyRecordingDto {
        id: "rec-unsupported".into(),
        status: "completed".into(),
        duration_seconds: 2,
        display_id: None,
        window_id: None,
        output_path: Some(rec_dir.join("bad.txt").to_string_lossy().into_owned()),
        started_at_ms: 1_700_000_001_000,
        completed_at_ms: Some(1_700_000_003_000),
    };
    h.storage
        .set_value(
            &tenant_a.tenant_id,
            OPENSKY_PLUGIN_ID,
            "opensky:recording:rec-unsupported",
            serde_json::to_value(&bogus_dto).unwrap(),
        )
        .await
        .unwrap();

    // 2. Capture a new native `.mp4` recording via POST /recordings start -> stop.
    let started: OpenskyRecordingDto = parse_json(
        &call_route_as(
            &h.kernel,
            &tenant_a,
            "POST",
            "/recordings",
            Some(json!({ "action": "start", "duration_seconds": 4 })),
        )
        .await,
    );
    let stop_resp = call_route_as(
        &h.kernel,
        &tenant_a,
        "POST",
        "/recordings",
        Some(json!({ "action": "stop", "recording_id": started.id })),
    )
    .await;
    assert_eq!(stop_resp.status, 200);
    let stop_json: Value = parse_json(&stop_resp);
    assert_eq!(stop_json["mime_type"], json!("video/mp4"));

    // 3. GET /recordings lists BOTH the new `.mp4` entry and the legacy `.webm` entry,
    //    excludes unsupported `.txt` entries, and stays strictly isolated per tenant.
    let list_a: Vec<OpenskyRecordingDto> =
        parse_json(&call_route_as(&h.kernel, &tenant_a, "GET", "/recordings", None).await);
    assert_eq!(
        list_a.len(),
        2,
        "expected .mp4 and legacy .webm entries: {list_a:?}"
    );
    let mp4_entry = list_a
        .iter()
        .find(|r| {
            r.output_path
                .as_deref()
                .is_some_and(|p| p.ends_with(".mp4"))
        })
        .expect("new .mp4 recording must be listed");
    let webm_entry = list_a
        .iter()
        .find(|r| {
            r.output_path
                .as_deref()
                .is_some_and(|p| p.ends_with(".webm"))
        })
        .expect("legacy .webm recording must remain listed");
    assert_eq!(
        std::fs::read(mp4_entry.output_path.as_deref().unwrap()).unwrap(),
        mp4
    );
    assert_eq!(
        std::fs::read(webm_entry.output_path.as_deref().unwrap()).unwrap(),
        webm
    );

    let list_b: Vec<OpenskyRecordingDto> =
        parse_json(&call_route_as(&h.kernel, &tenant_b, "GET", "/recordings", None).await);
    assert!(
        list_b.is_empty(),
        "Tenant B must not see Tenant A's .mp4 or .webm recordings"
    );

    // 4. Encoder unavailable failure propagates canonical `recording_encoder_unavailable` code.
    h.recorder.fail_next_start(format!(
        "{RECORDING_ENCODER_UNAVAILABLE}: /usr/bin/ffmpeg not installed"
    ));
    let unavail_resp = call_route_as(
        &h.kernel,
        &tenant_a,
        "POST",
        "/recordings",
        Some(json!({ "action": "start", "duration_seconds": 3 })),
    )
    .await;
    assert_eq!(unavail_resp.status, 503);
    let unavail_body: Value = parse_json(&unavail_resp);
    assert_eq!(unavail_body["error"], json!(RECORDING_ENCODER_UNAVAILABLE));

    assert_no_electron_record_rpcs(&h.bridge);
}

#[tokio::test]
async fn recordings_enforce_tenant_isolation_and_use_permission() {
    let h = setup_recording_harness().await;
    let mp4 = sample_valid_mp4_bytes();
    h.recorder.set_next_output("video/mp4", mp4.clone(), 4_000);

    let tenant_a = principal_for("tenant-a", "alice", "member", &["agistack.opensky:use"]);
    let tenant_b = principal_for("tenant-b", "bob", "member", &["agistack.opensky:use"]);
    let unprivileged = principal_for("tenant-a", "guest", "viewer", &[]);

    // 1. Missing `agistack.opensky:use` gets 403 on GET /recordings, POST /recordings, and `record 2s`.
    let starts_before_denied = h.recorder.start_count();
    for (method, path, body) in [
        ("POST", "/stop", None),
        ("GET", "/status", None),
        ("POST", "/command", Some(json!({"text": "/stop"}))),
    ] {
        let denied = call_route_as(&h.kernel, &unprivileged, method, path, body).await;
        assert_eq!(denied.status, 403);
    }
    let denied_get = call_route_as(&h.kernel, &unprivileged, "GET", "/recordings", None).await;
    assert_eq!(denied_get.status, 403);
    let denied_post = call_route_as(
        &h.kernel,
        &unprivileged,
        "POST",
        "/recordings",
        Some(json!({ "action": "start", "duration_seconds": 2 })),
    )
    .await;
    assert_eq!(denied_post.status, 403);
    let denied_cmd = call_route_as(
        &h.kernel,
        &unprivileged,
        "POST",
        "/command",
        Some(json!({ "text": "/record 2", "locale": "en" })),
    )
    .await;
    assert_eq!(denied_cmd.status, 403);
    assert_eq!(
        h.recorder.start_count(),
        starts_before_denied,
        "denied callers must never reach the native desktop recorder"
    );

    // 2. Tenant A starts a 5s recording.
    let started_resp = call_route_as(
        &h.kernel,
        &tenant_a,
        "POST",
        "/recordings",
        Some(json!({ "action": "start", "duration_seconds": 5 })),
    )
    .await;
    assert_eq!(started_resp.status, 200);
    let started: OpenskyRecordingDto = parse_json(&started_resp);
    assert_eq!(started.status, "recording");

    let status_a: OpenskyStatusDto =
        parse_json(&call_route_as(&h.kernel, &tenant_a, "GET", "/status", None).await);
    let status_b: OpenskyStatusDto =
        parse_json(&call_route_as(&h.kernel, &tenant_b, "GET", "/status", None).await);
    assert!(status_a.recording_active);
    assert!(
        !status_b.recording_active,
        "Tenant B status must not expose Tenant A's active recording"
    );

    // 3. Tenant B cannot list Tenant A's recordings or stop Tenant A's recording by ID or via /stop.
    let list_b: Vec<OpenskyRecordingDto> =
        parse_json(&call_route_as(&h.kernel, &tenant_b, "GET", "/recordings", None).await);
    assert!(
        list_b.is_empty(),
        "Tenant B must not see Tenant A's recordings"
    );

    let stops_before_b = h.recorder.stop_count();
    let hijack_stop = call_route_as(
        &h.kernel,
        &tenant_b,
        "POST",
        "/recordings",
        Some(json!({ "action": "stop", "recording_id": started.id })),
    )
    .await;
    assert_eq!(
        hijack_stop.status, 404,
        "Tenant B must get 404 trying to stop Tenant A's recording_id"
    );
    assert_eq!(
        h.recorder.stop_count(),
        stops_before_b,
        "cross-tenant recording stop must fail before stopping native recorder"
    );

    // Tenant B emergency stop must not stop Tenant A's recording.
    let b_estop = call_route_as(&h.kernel, &tenant_b, "POST", "/stop", None).await;
    assert_eq!(b_estop.status, 200);
    assert_eq!(
        h.recorder.stop_count(),
        stops_before_b,
        "Tenant B emergency stop must never stop Tenant A's active recording"
    );
    let status_a_still: OpenskyStatusDto =
        parse_json(&call_route_as(&h.kernel, &tenant_a, "GET", "/status", None).await);
    assert!(status_a_still.recording_active);

    // 4. Tenant A stops its own recording and persists the `.mp4` artifact strictly in its own list.
    let stop_a = call_route_as(
        &h.kernel,
        &tenant_a,
        "POST",
        "/recordings",
        Some(json!({ "action": "stop", "recording_id": started.id })),
    )
    .await;
    assert_eq!(stop_a.status, 200);
    let list_a: Vec<OpenskyRecordingDto> =
        parse_json(&call_route_as(&h.kernel, &tenant_a, "GET", "/recordings", None).await);
    assert_eq!(list_a.len(), 1);
    assert_eq!(list_a[0].status, "completed");
    let saved = list_a[0].output_path.as_deref().expect("saved output_path");
    assert!(saved.ends_with(".mp4"), "expected .mp4 path, got {saved}");
    assert_eq!(std::fs::read(saved).expect("read saved mp4"), mp4);

    let list_b_after: Vec<OpenskyRecordingDto> =
        parse_json(&call_route_as(&h.kernel, &tenant_b, "GET", "/recordings", None).await);
    assert!(list_b_after.is_empty());
    assert_no_electron_record_rpcs(&h.bridge);
}

#[tokio::test]
async fn timed_record_1s_auto_completes_and_persists_mp4_without_manual_stop() {
    let h = setup_recording_harness().await;
    let mp4 = sample_valid_mp4_bytes();
    h.recorder.set_next_output("video/mp4", mp4.clone(), 1_000);
    let tenant_a = principal_for("tenant-auto", "alice", "member", &["agistack.opensky:use"]);

    let cmd = call_route_as(
        &h.kernel,
        &tenant_a,
        "POST",
        "/command",
        Some(json!({ "text": "/record 1", "locale": "en" })),
    )
    .await;
    assert_eq!(cmd.status, 200);

    let status_during: OpenskyStatusDto =
        parse_json(&call_route_as(&h.kernel, &tenant_a, "GET", "/status", None).await);
    assert!(status_during.recording_active);

    // Wait up to 2.5s for the bounded auto-finalize timer (1s + 250ms margin) to persist MP4.
    let deadline = tokio::time::Instant::now() + Duration::from_millis(2500);
    let mut completed_dto: Option<OpenskyRecordingDto> = None;
    while tokio::time::Instant::now() < deadline {
        let status: OpenskyStatusDto =
            parse_json(&call_route_as(&h.kernel, &tenant_a, "GET", "/status", None).await);
        let list: Vec<OpenskyRecordingDto> =
            parse_json(&call_route_as(&h.kernel, &tenant_a, "GET", "/recordings", None).await);
        if !status.recording_active
            && list
                .first()
                .is_some_and(|r| r.status == "completed" && r.output_path.is_some())
        {
            completed_dto = list.into_iter().next();
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let dto = completed_dto.expect("timed 1s recording must auto-finalize and persist .mp4");
    let saved = dto.output_path.as_deref().expect("persisted path");
    assert!(saved.ends_with(".mp4"));
    assert_eq!(std::fs::read(saved).expect("read auto-saved mp4"), mp4);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(saved).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Late explicit stop with the already-completed recording_id must stay idempotent and not clobber status.
    let late_stop = call_route_as(
        &h.kernel,
        &tenant_a,
        "POST",
        "/recordings",
        Some(json!({ "action": "stop", "recording_id": dto.id })),
    )
    .await;
    assert_eq!(late_stop.status, 200);
    let list_after: Vec<OpenskyRecordingDto> =
        parse_json(&call_route_as(&h.kernel, &tenant_a, "GET", "/recordings", None).await);
    assert_eq!(list_after[0].status, "completed");
    assert_no_electron_record_rpcs(&h.bridge);
}

#[tokio::test]
async fn failed_record_stop_clears_recording_active_so_state_never_wedges() {
    let h = setup_recording_harness().await;
    let mp4 = sample_valid_mp4_bytes();
    h.recorder.set_next_output("video/mp4", mp4.clone(), 2_000);
    h.recorder
        .fail_next_stop("native encoder exited unexpectedly");

    let tenant = principal_for(
        "tenant-recover",
        "alice",
        "member",
        &["agistack.opensky:use"],
    );

    // 1. Start a 5s recording, then stop when native recorder returns an error.
    let started = call_route_as(
        &h.kernel,
        &tenant,
        "POST",
        "/command",
        Some(json!({ "text": "/record 5", "locale": "en" })),
    )
    .await;
    assert_eq!(started.status, 200);

    let failed_stop = call_route_as(
        &h.kernel,
        &tenant,
        "POST",
        "/recordings",
        Some(json!({ "action": "stop" })),
    )
    .await;
    assert_eq!(failed_stop.status, 503);

    // 2. recording_active MUST be cleared and entry marked failed (no permanent wedge!).
    let status_after_fail: OpenskyStatusDto =
        parse_json(&call_route_as(&h.kernel, &tenant, "GET", "/status", None).await);
    assert!(
        !status_after_fail.recording_active,
        "failed stop must clear recording_active"
    );
    let list_after_fail: Vec<OpenskyRecordingDto> =
        parse_json(&call_route_as(&h.kernel, &tenant, "GET", "/recordings", None).await);
    assert_eq!(list_after_fail.len(), 1);
    assert_eq!(list_after_fail[0].status, "failed");

    // 3. Subsequent recording starts and completes cleanly.
    let second = call_route_as(
        &h.kernel,
        &tenant,
        "POST",
        "/recordings",
        Some(json!({ "action": "start", "duration_seconds": 3 })),
    )
    .await;
    assert_eq!(second.status, 200);
    let ok_stop = call_route_as(
        &h.kernel,
        &tenant,
        "POST",
        "/recordings",
        Some(json!({ "action": "stop" })),
    )
    .await;
    assert_eq!(ok_stop.status, 200);
    let list_final: Vec<OpenskyRecordingDto> =
        parse_json(&call_route_as(&h.kernel, &tenant, "GET", "/recordings", None).await);
    assert_eq!(list_final.len(), 2);
    assert_eq!(list_final[0].status, "completed");
    let saved = list_final[0].output_path.as_deref().expect("saved path");
    assert!(saved.ends_with(".mp4"));
    assert_eq!(std::fs::read(saved).expect("read second mp4"), mp4);
    assert_no_electron_record_rpcs(&h.bridge);
}

#[tokio::test]
async fn emergency_stop_reports_partial_failure_and_scopes_receipts_to_the_tenant() {
    let h = setup_recording_harness().await;
    let tenant = principal_for("tenant-a", "alice", "member", &["agistack.opensky:use"]);
    let other = principal_for("tenant-b", "bob", "member", &["agistack.opensky:use"]);
    for (path, body) in [
        (
            "/stop",
            json!({"request_id": "965ad6bc-009d-4515-bfd5-0bd34e4d149a"}),
        ),
        ("/command", json!({"text": "/stop"})),
    ] {
        h.recorder
            .set_next_output("video/mp4", sample_valid_mp4_bytes(), 2000);
        h.recorder
            .fail_next_stop("native encoder exited unexpectedly");
        let start = call_route_as(
            &h.kernel,
            &tenant,
            "POST",
            "/command",
            Some(json!({"text": "/record 5"})),
        )
        .await;
        assert_eq!(start.status, 200);
        let result = call_route_as(&h.kernel, &tenant, "POST", path, Some(body.clone())).await;
        assert_eq!(result.status, 503, "legacy clients must see a failed stop");
        let current: Value =
            parse_json(&call_route_as(&h.kernel, &tenant, "GET", "/status", None).await);
        let receipt = &current["last_stop"];
        assert_eq!(receipt["scope"], "tenant");
        assert_eq!(receipt["modifiers"], "confirmed");
        assert_eq!(receipt["recording"], "failed");
        assert_eq!(receipt["browser"], "not_active");
        assert_eq!(current["recording_active"], false);
        if path == "/stop" {
            let failure: Value = parse_json(&result);
            assert_eq!(failure["stopped"], false);
            assert_eq!(receipt["request_id"], body["request_id"]);
            assert_eq!(&failure["receipt"], receipt);
        }
        let list: Vec<OpenskyRecordingDto> =
            parse_json(&call_route_as(&h.kernel, &tenant, "GET", "/recordings", None).await);
        assert_eq!(list[0].status, "failed");
        let other_status: Value =
            parse_json(&call_route_as(&h.kernel, &other, "GET", "/status", None).await);
        assert!(other_status.get("last_stop").is_none());
    }
}
