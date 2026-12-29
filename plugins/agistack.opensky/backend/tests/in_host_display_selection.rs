#![cfg(feature = "in-host")]
mod support;

use std::sync::Arc;

use agistack_desktop_control::{DisplayInfo, FakeDesktopAction};
use serde_json::{json, Value};
use support::{call_route, invoke_desktop_tool, make_action, parse_json, setup_opensky};

fn replacement() -> DisplayInfo {
    DisplayInfo {
        id: "different-primary".into(),
        name: "New primary".into(),
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
        scale_factor: 1.0,
        primary: true,
    }
}

#[tokio::test]
async fn disconnected_selection_never_falls_back_to_another_screen() {
    let h = setup_opensky(None, &[]).await;
    let selected = call_route(
        &h.kernel,
        "POST",
        "/displays",
        Some(json!({"display_id":"display-1"})),
    )
    .await;
    assert_eq!(selected.status, 200);
    h.driver.set_displays(vec![replacement()]);
    let mut action = make_action("move", "none");
    action.x = Some(500.0);
    action.y = Some(500.0);
    let result = invoke_desktop_tool(&h.kernel, vec![action]).await;
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("display_unavailable"));
    assert!(h.driver.recorded_actions().is_empty());
    let record = call_route(
        &h.kernel,
        "POST",
        "/recordings",
        Some(json!({"action":"start","duration_seconds":3})),
    )
    .await;
    assert_ne!(record.status, 200);
    assert_eq!(h.recorder.start_count(), 0);
    let status: Value = parse_json(&call_route(&h.kernel, "GET", "/status", None).await);
    assert_eq!(status["selected_display_id"], "display-1");
    let current: Value = parse_json(&call_route(&h.kernel, "GET", "/displays", None).await);
    assert_eq!(current[0]["is_selected"], false);
    h.driver.set_displays(Vec::new());
    let missing = call_route(
        &h.kernel,
        "POST",
        "/displays",
        Some(json!({"display_id":null})),
    )
    .await;
    assert_ne!(missing.status, 200);
    let stop = call_route(&h.kernel, "POST", "/stop", None).await;
    assert_eq!(stop.status, 200);
}

#[tokio::test]
async fn display_replaced_during_consent_aborts_dispatch() {
    let h = setup_opensky(Some(json!({"review_mode":"every"})), &[]).await;
    let driver = Arc::clone(&h.driver);
    h.bridge.set_handler(Arc::new(move |method, _, _| {
        if method == "consent.request" {
            driver.set_displays(vec![replacement()]);
            return Ok(json!({"approved":true}));
        }
        Ok(json!({"ok":true}))
    }));
    let result = invoke_desktop_tool(&h.kernel, vec![make_action("click", "none")]).await;
    assert!(result.is_err());
    assert!(!h
        .driver
        .recorded_actions()
        .iter()
        .any(|a| matches!(a, FakeDesktopAction::MouseClick { .. })));
}
