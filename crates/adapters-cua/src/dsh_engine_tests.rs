use super::*;
use crate::provider_registry::MockCuaProvider;
use crate::{CuaAppDescriptor, CuaConsentChoice};

#[tokio::test]
async fn engine_enforces_consent_tracks_handles_and_releases_held_inputs_on_reset() {
    let reg = Arc::new(CuaProviderRegistry::new());
    let mock = Arc::new(MockCuaProvider::default());
    reg.register("cua-mock", mock.clone()).unwrap();
    let perms = Arc::new(CuaPermissionStore::in_memory());
    let engine = DshCuaEngine::new(reg, perms.clone(), "");

    // Unapproved app fails with APP_CONSENT_REQUIRED.
    let err = engine
        .execute(
            "sess-1",
            &DshCuaRequest {
                method: "getApp".into(),
                params: json!({ "selector": "com.demo.Notes" }),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, "APP_CONSENT_REQUIRED");

    // Grant session access and run full observe -> hold -> reset flow.
    perms
        .record_decision(
            "sess-1",
            &CuaAppDescriptor {
                id: "com.demo.Notes".into(),
                app_name: "Notes".into(),
                executable_path: None,
                icon_target: None,
                attributes: BTreeMap::new(),
            },
            CuaConsentChoice::SessionOnly,
        )
        .unwrap();

    let app = engine
        .execute(
            "sess-1",
            &DshCuaRequest {
                method: "getApp".into(),
                params: json!({ "selector": "com.demo.Notes" }),
            },
        )
        .await
        .unwrap();
    let handle = app["appHandle"].as_str().unwrap().to_string();

    engine
        .execute(
            "sess-1",
            &DshCuaRequest {
                method: "toggleMouse".into(),
                params: json!({
                    "appHandle": handle,
                    "windowId": "win-1",
                    "mouseButton": "left",
                    "direction": "down"
                }),
            },
        )
        .await
        .unwrap();
    assert_eq!(engine.sessions.held_inputs("sess-1").len(), 1);

    let reset = engine.reset_session("sess-1").await.unwrap();
    assert_eq!(reset["reset"], json!(true));
    assert_eq!(reset["released_held_inputs"], json!(1));
    assert!(engine.sessions.held_inputs("sess-1").is_empty());
    assert!(mock
        .dispatched_methods()
        .contains(&"releaseHeldInputs".to_string()));
}

#[tokio::test]
async fn background_window_controls_have_scoped_capabilities_and_release_across_programs() {
    let reg = Arc::new(CuaProviderRegistry::new());
    let mock = Arc::new(MockCuaProvider::default());
    reg.register("mock", mock.clone()).unwrap();
    let engine = DshCuaEngine::new(reg, Arc::new(CuaPermissionStore::in_memory()), "")
        .with_unattended_consent(true);
    let req = |method: &str, params| DshCuaRequest {
        method: method.into(),
        params,
    };
    let select = req("getApp", json!({"selector":"com.demo.Notes"}));
    let caps = engine
        .execute("s", &req("getCapabilities", json!({})))
        .await
        .unwrap();
    assert_eq!(caps["systemInput"], false);
    let handle = engine.execute("s", &select).await.unwrap()["appHandle"].clone();
    let read = req(
        "getInputCapabilities",
        json!({"windowId":"win-1","appHandle":handle}),
    );
    let effects = engine.effects();
    let window = engine.execute_tracked("s", &read, &effects).await.unwrap();
    assert!(!effects.may_have_written());
    assert_eq!(window["pointer"]["move"], true);
    assert_eq!(window["keyboard"]["press"], true);
    assert_eq!(
        engine.execute("other", &read).await.unwrap_err().code,
        "INVALID_APP_HANDLE"
    );
    let key = |h: &Value, d| {
        req(
            "sendKeyEvent",
            json!({"windowId":"win-1","appHandle":h,"key":"ctrl","direction":d}),
        )
    };
    engine.execute("s", &key(&handle, "down")).await.unwrap();
    assert_eq!(engine.sessions.held_inputs("s")[0].code, "Control");
    let other = engine.execute("other", &select).await.unwrap()["appHandle"].clone();
    assert_eq!(
        engine
            .execute("other", &key(&other, "down"))
            .await
            .unwrap_err()
            .code,
        "INPUT_BUSY"
    );
    let app_write = req("pressKey", json!({"appHandle":other,"key":"a"}));
    assert_eq!(
        engine.execute("other", &app_write).await.unwrap_err().code,
        "INPUT_BUSY"
    );
    let refreshed = engine.execute("s", &select).await.unwrap()["appHandle"].clone();
    engine.execute("s", &key(&refreshed, "up")).await.unwrap();
    assert!(engine.sessions.held_inputs("s").is_empty());
    engine.execute("other", &key(&other, "down")).await.unwrap();
}

#[test]
fn window_input_does_not_accept_malformed_options() {
    for (name, params) in [
        ("getInputCapabilities", json!({"appHandle":"app"})),
        (
            "getInputCapabilities",
            json!({"appHandle":"app","windowId":"w","key":"x"}),
        ),
        ("pressKey", json!({"key":"NotAKey"})),
        (
            "pressKey",
            json!({"key":"x","modifiers":["control","ctrl"]}),
        ),
        ("pressKey", json!({"key":"x","modifiers":["hyper"]})),
        (
            "sendKeyEvent",
            json!({"key":"x","direction":"down","modifiers":["shift"]}),
        ),
        (
            "drag",
            json!({"fromX":0,"fromY":1,"toX":2,"toY":3,"elementId":"e"}),
        ),
    ] {
        let err = validate_dsh_request(
            &DshCuaRequest {
                method: name.into(),
                params,
            },
            DshValidationPolicy::default(),
        )
        .unwrap_err();
        assert_eq!(err.code, "INVALID_PARAMS", "{name}");
    }
}

#[tokio::test]
async fn signed_helper_handoff_waits_for_the_entire_script_and_fences_uncertain_input() {
    let registry = Arc::new(CuaProviderRegistry::new());
    let old = Arc::new(MockCuaProvider::default());
    registry.register("old", old.clone()).unwrap();
    let engine = DshCuaEngine::new(
        registry.clone(),
        Arc::new(CuaPermissionStore::in_memory()),
        "",
    );
    let request = DshCuaRequest {
        method: "listApps".into(),
        params: json!({}),
    };
    let script = engine.effects();
    engine
        .execute_tracked("s", &request, &script)
        .await
        .unwrap();
    let next = Arc::new(MockCuaProvider::default());
    let change = engine.replace_helper(next.clone(), "new".into());
    tokio::pin!(change);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), &mut change)
            .await
            .is_err()
    );
    engine
        .execute_tracked("s", &request, &script)
        .await
        .unwrap();
    drop(script);
    change.await.unwrap();
    engine.execute("s", &request).await.unwrap();
    assert_eq!(
        old.dispatched_methods()
            .iter()
            .filter(|m| *m == "listApps")
            .count(),
        2
    );
    assert_eq!(next.dispatched_methods(), ["listApps"]);
    assert_eq!(engine.status().await.helper_bin, "new");
}

#[test]
fn macos_missing_access_is_not_an_unsupported_method() {
    let blocked = crate::capabilities::Capabilities::from_response(&json!({
        "platform":"darwin", "methods":["getApp"], "accessibility":false,"screenRecording":false
    }))
    .unwrap();
    let req = DshCuaRequest {
        method: "screenshot".into(),
        params: json!({}),
    };
    assert_eq!(
        blocked.check(&req).unwrap_err().code,
        "CUA_ACCESSIBILITY_REQUIRED"
    );
    let ax = crate::capabilities::Capabilities::from_response(&json!({
        "platform":"darwin", "methods":["getState"], "accessibility":true, "screenRecording":false
    }))
    .unwrap();
    assert_eq!(
        ax.check(&req).unwrap_err().code,
        "CUA_SCREEN_RECORDING_REQUIRED"
    );
    let linux = crate::capabilities::Capabilities::from_response(&json!({
        "platform":"linux", "methods":["getState"], "accessibility":true, "screenRecording":false
    }))
    .unwrap();
    assert_eq!(linux.check(&req).unwrap_err().code, "UNSUPPORTED_OPERATION");
}

#[tokio::test]
async fn failed_candidate_keeps_the_previous_provider_and_reports_failure() {
    let registry = Arc::new(CuaProviderRegistry::new());
    let old = Arc::new(MockCuaProvider::default());
    registry.register("old", old.clone()).unwrap();
    let engine = DshCuaEngine::new(
        registry.clone(),
        Arc::new(CuaPermissionStore::in_memory()),
        "original",
    );
    let unconfigured = Arc::new(crate::HelperCuaProvider::new(
        Arc::new(crate::CuaClient::builder().build()),
        None,
    ));
    let err = engine
        .replace_helper(unconfigured, "invalid".into())
        .await
        .unwrap_err();
    assert_eq!(err.code, "HELPER_START_FAILED");
    assert_eq!(engine.status().await.helper_bin, "original");
    assert!(engine
        .system_status()
        .await
        .unwrap()
        .recovery_guidance
        .unwrap()
        .contains("previous version"));
    engine
        .execute(
            "s",
            &DshCuaRequest {
                method: "listApps".into(),
                params: json!({}),
            },
        )
        .await
        .unwrap();
    assert!(old.dispatched_methods().contains(&"listApps".to_string()));
}

#[test]
fn blocked_read_can_reach_the_permission_check_without_advertising_writes() {
    let caps = crate::capabilities::Capabilities::from_response(&json!({
        "platform":"darwin", "methods":["getApp"], "accessibility":false,"screenRecording":false
    }))
    .unwrap();
    let mut tools = [json!({"name":"cua","input_schema":{"properties":{"method":{},"params":{}}}})];
    caps.project(&mut tools);
    let methods = tools[0]["input_schema"]["properties"]["method"]["enum"]
        .as_array()
        .unwrap();
    assert!(methods.contains(&json!("listWindows")));
    assert!(!methods.contains(&json!("click")));
    assert!(!caps.methods.unwrap().contains(&"listWindows"));
}
