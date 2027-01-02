use crate::support::{call_route, parse_json, setup_opensky};
use serde_json::json;

#[tokio::test]
async fn opensky_record_command_lists_saved_recording_via_recordings_route() {
    let h = setup_opensky(None, &[]).await;
    let mp4 = crate::recording_mock::configure_mock_native_recorder(&h.recorder, 5000);
    let rec = call_route(
        &h.kernel,
        "POST",
        "/command",
        Some(json!({ "text": "/record 5", "locale": "en" })),
    )
    .await;
    assert_eq!(rec.status, 200);
    let stop = call_route(
        &h.kernel,
        "POST",
        "/recordings",
        Some(json!({ "action": "stop" })),
    )
    .await;
    assert_eq!(stop.status, 200);
    assert!(
        !h.bridge
            .recorded_calls()
            .iter()
            .any(|c| c.method == "capture.record_start" || c.method == "capture.record_stop"),
        "native recording must never invoke Electron capture.record_* RPCs"
    );
    let list: Vec<agistack_opensky_contracts::OpenskyRecordingDto> =
        parse_json(&call_route(&h.kernel, "GET", "/recordings", None).await);
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].status, "completed");
    assert_eq!(list[0].duration_seconds, 5);
    let saved = list[0].output_path.as_deref().expect("saved output_path");
    assert!(saved.ends_with(".mp4") && saved.contains("agistack.opensky"));
    assert_eq!(std::fs::read(saved).expect("read saved mp4"), mp4);
}
