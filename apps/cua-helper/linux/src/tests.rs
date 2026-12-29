use super::*;
use serde_json::json;

#[tokio::test]
async fn incompatible_and_stale_sessions_do_not_dispatch() {
    let mut server = Server::default();
    let n = "a".repeat(64);
    let mut init = json!({"client_api_version":VERSION, "nonce":n, "secret":"short"});
    assert_eq!(
        server.dispatch("initialize", &init).await.unwrap_err().0,
        "incompatible_client_version"
    );
    init["secret"] = json!(n);
    let reply = server.dispatch("initialize", &init).await.unwrap();
    assert_eq!(reply["server_api_version"], VERSION);
    assert_eq!(reply["proof"].as_str().unwrap().len(), 64);
    let mut p = json!({"session_id":"a","input_mode":"background"});
    let started = server.dispatch("begin_session", &p).await.unwrap();
    assert_eq!(
        server.dispatch("getHeldInputs", &p).await.unwrap_err().0,
        "invalid_session"
    );
    p["input_generation"] = started["input_generation"].clone();
    assert_eq!(
        server.dispatch("getHeldInputs", &p).await.unwrap()["held"],
        json!([])
    );
    server.dispatch("end_session", &p).await.unwrap();
    assert_eq!(
        server.dispatch("getHeldInputs", &p).await.unwrap_err().0,
        "invalid_session"
    );
}

#[test]
fn no_window_methods_without_verified_transport() {
    for (atspi, x) in [(true, false), (false, true), (false, false)] {
        let caps = capabilities(atspi, x, "wayland");
        assert_eq!(caps["captureAvailable"], false);
        assert_eq!(caps["systemInput"], false);
        let methods = caps["methods"].as_array().unwrap();
        assert!(!methods.contains(&json!("screenshot")));
        assert!(!methods.contains(&json!("typeText")));
        assert_eq!(methods.contains(&json!("setValue")), atspi);
    }
}

#[test]
fn truncated_or_oversized_ipc_never_enters_dispatch() {
    let mut truncated = [6_u32.to_le_bytes().as_slice(), b"{}"].concat();
    assert!(read_request(&mut truncated.as_slice()).is_none());
    truncated.clear();
    truncated.extend(((FRAME_LIMIT + 1) as u32).to_le_bytes());
    assert!(read_request(&mut truncated.as_slice()).is_none());
}

#[tokio::test]
async fn permission_preflight_must_not_be_used_as_a_session() {
    let mut server = Server::default();
    server.ready = true;
    let p = json!({"permission":"screen_recording"});
    assert_eq!(
        server.dispatch("openSettings", &p).await.unwrap()["opened"],
        false
    );
    for method in ["getState", "pressKey", "screenshot", "releaseHeldInputs"] {
        assert_eq!(
            server.dispatch(method, &p).await.unwrap_err().0,
            "invalid_session"
        );
    }
    assert!(server.sessions.is_empty());
    assert!(server.api.is_none() && server.display.is_none());
}
