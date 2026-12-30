use super::{call_route, mount_spy_opensky, parse_json};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;

#[tokio::test]
async fn emergency_stop_requires_release_proof_and_keeps_the_newest_receipt() {
    let (kernel, spy) = mount_spy_opensky(None, &[]).await;
    for fault in [1, 2] {
        spy.release_mode.store(fault, Ordering::SeqCst);
        let failure = call_route(&kernel, "POST", "/stop", None).await;
        assert_eq!(failure.status, 503);
        let body: Value = parse_json(&failure);
        assert_eq!(body["stopped"], false);
        assert_ne!(body["receipt"]["modifiers"], "confirmed");
    }

    spy.release_mode.store(3, Ordering::SeqCst);
    let first_kernel = kernel.clone();
    let first = tokio::spawn(async move { call_route(&first_kernel, "POST", "/stop", None).await });
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        spy.release_started.notified(),
    )
    .await
    .expect("release must start");
    let pending: Value = parse_json(&call_route(&kernel, "GET", "/status", None).await);
    assert_eq!(pending["last_stop"]["modifiers"], "pending");
    spy.release_mode.store(0, Ordering::SeqCst);
    let second = call_route(&kernel, "POST", "/stop", None).await;
    assert_eq!(second.status, 200);
    let latest: Value = parse_json(&second);
    assert_eq!(latest["receipt"]["modifiers"], "confirmed");
    spy.release_continue.notify_one();
    let stale = first.await.unwrap();
    assert_eq!(stale.status, 503);
    let status: Value = parse_json(&call_route(&kernel, "GET", "/status", None).await);
    assert_eq!(status["last_stop"], latest["receipt"]);
    assert_ne!(pending["last_stop"]["epoch"], latest["receipt"]["epoch"]);
}

#[tokio::test]
async fn losing_the_http_client_does_not_drop_in_flight_stop_cleanup() {
    let (kernel, spy) = mount_spy_opensky(None, &[]).await;
    spy.release_mode.store(3, Ordering::SeqCst);
    let client = kernel.clone();
    let request = tokio::spawn(async move { call_route(&client, "POST", "/stop", None).await });
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        spy.release_started.notified(),
    )
    .await
    .expect("release must start");
    request.abort();
    let _ = request.await;
    let pending: Value = parse_json(&call_route(&kernel, "GET", "/status", None).await);
    assert_eq!(pending["last_stop"]["modifiers"], "pending");
    spy.release_continue.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            tokio::task::yield_now().await;
            let status: Value = parse_json(&call_route(&kernel, "GET", "/status", None).await);
            assert_eq!(
                status["last_stop"]["request_id"],
                pending["last_stop"]["request_id"]
            );
            if status["last_stop"]["modifiers"] == "confirmed" {
                break;
            }
        }
    })
    .await
    .expect("detached cleanup must update the receipt");
}

#[tokio::test]
async fn emergency_stop_during_recording_start_never_acknowledges_idle_as_success() {
    let (kernel, spy) = mount_spy_opensky(None, &[]).await;
    let start_kernel = kernel.clone();
    let start = tokio::spawn(async move {
        call_route(
            &start_kernel,
            "POST",
            "/recordings",
            Some(json!({"action":"start"})),
        )
        .await
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        spy.recording_started.notified(),
    )
    .await
    .unwrap();
    for _ in 0..3 {
        let stop = call_route(&kernel, "POST", "/stop", None).await;
        assert_eq!(stop.status, 503);
        let result: Value = parse_json(&stop);
        assert_eq!(result["receipt"]["recording"], "unconfirmed");
        assert_eq!(result["receipt"]["modifiers"], "confirmed");
    }
    spy.recording_continue.notify_one();
    assert_eq!(start.await.unwrap().status, 409);
    assert_eq!(spy.recording_stops.load(Ordering::SeqCst), 1);
    let status: Value = parse_json(&call_route(&kernel, "GET", "/status", None).await);
    assert_eq!(status["recording_active"], false);
}

#[tokio::test]
async fn stop_during_permission_preflight_cancels_the_original_batch() {
    let (kernel, spy) = mount_spy_opensky(None, &[]).await;
    spy.pause_preflight.store(true, Ordering::SeqCst);
    let request =
        super::invoke_desktop_tool(&kernel, vec![super::make_action("screenshot", "none")]);
    let stop = async {
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            spy.preflight_started.notified(),
        )
        .await
        .unwrap();
        let response = call_route(&kernel, "POST", "/stop", None).await;
        spy.preflight_continue.notify_one();
        assert_eq!(response.status, 200);
    };
    let (result, _) = tokio::join!(request, stop);
    assert!(result.unwrap_err().to_string().contains("aborted_by_stop"));
    assert_eq!(spy.capture_calls.load(Ordering::SeqCst), 0);
}
