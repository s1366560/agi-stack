use super::*;
use crate::provider_registry::MockCuaProvider;
use agistack_automation_control::AutomationStatus;

fn press() -> DshCuaRequest {
    DshCuaRequest {
        method: "toggleMouse".into(),
        params: json!({"appHandle":"h","windowId":"1","mouseButton":"left","direction":"down"}),
    }
}

async fn hold(engine: &DshCuaEngine, sid: &str) {
    engine
        .sessions
        .register_handle(sid, "h".into(), "com.demo.Notes".into(), "Notes".into());
    engine.execute(sid, &press()).await.unwrap();
    assert_eq!(engine.sessions.held_inputs(sid).len(), 1);
}
#[tokio::test]
async fn takeover_covers_every_session_and_retires_old_scripts() {
    let reg = Arc::new(CuaProviderRegistry::new());
    let mock = Arc::new(MockCuaProvider::default());
    reg.register("cua-mock", mock.clone()).unwrap();
    let engine = DshCuaEngine::new(reg, Arc::new(CuaPermissionStore::in_memory()), "")
        .with_unattended_consent(true);
    let actor = ("default".into(), "owner".into());
    let request = |pause, revision, id: &str| AutomationRequest {
        target_id: engine.control_status(&actor).target_id,
        expected_revision: revision,
        operation_id: id.to_string(),
        pause,
    };
    let call = DshCuaRequest {
        method: "listApps".into(),
        params: json!({}),
    };
    let old = engine.effects();
    for sid in ["a", "b"] {
        hold(&engine, sid).await;
    }
    let result = engine
        .change_control(
            actor.clone(),
            request(true, 1, "020e4954-71eb-4f55-bd71-9c17efc27cff"),
        )
        .await
        .unwrap();
    assert_eq!(
        result.status,
        agistack_automation_control::AutomationStatus::Paused
    );
    assert_eq!(
        mock.dispatched_methods()
            .iter()
            .filter(|s| s.as_str() == "releaseHeldInputs")
            .count(),
        2
    );
    for sid in ["a", "b", "new"] {
        assert!(engine.sessions.held_inputs(sid).is_empty());
        assert_eq!(
            engine.execute(sid, &call).await.unwrap_err().code,
            "AUTOMATION_PAUSED"
        );
    }
    engine
        .change_control(
            actor.clone(),
            request(false, 2, "6e306364-816b-48dc-b295-d3030ec1973a"),
        )
        .await
        .unwrap();
    assert_eq!(
        engine
            .execute_tracked("a", &call, &old)
            .await
            .unwrap_err()
            .code,
        "AUTOMATION_PAUSED"
    );
    engine.execute("a", &call).await.unwrap();
}

#[tokio::test]
async fn interactive_browser_pause_releases_native_inputs_and_rejects_late_scripts() {
    let registry = Arc::new(CuaProviderRegistry::new());
    let mock = Arc::new(MockCuaProvider::default());
    registry.register("test", mock.clone()).unwrap();
    let engine = Arc::new(
        DshCuaEngine::new(registry, Arc::new(CuaPermissionStore::in_memory()), "")
            .with_unattended_consent(true),
    );
    let device = &engine.device;
    device.register_native(engine.clone());
    let browser = device.browser("interactive", true);
    let actor = ("default".into(), "owner".into());
    let command = |pause, expected_revision, operation_id: &str| AutomationRequest {
        target_id: browser.status(&actor, true).target_id,
        pause,
        expected_revision,
        operation_id: operation_id.into(),
    };
    let before = engine.effects();
    hold(&engine, "a").await;
    hold(&engine, "b").await;
    let paused = browser
        .apply(
            actor.clone(),
            command(true, 1, "020e4954-71eb-4f55-bd71-9c17efc27cff"),
            || device.drain_native(),
        )
        .await
        .unwrap();
    assert_eq!(paused.status, AutomationStatus::Paused);
    assert!(engine.control_status(&actor).blocked_by_other);
    for sid in ["a", "b", "new"] {
        assert!(engine.sessions.held_inputs(sid).is_empty());
        assert_eq!(
            engine.execute(sid, &press()).await.unwrap_err().code,
            "AUTOMATION_PAUSED"
        );
    }
    let during = engine.effects();
    browser
        .apply(
            actor.clone(),
            command(false, 2, "6e306364-816b-48dc-b295-d3030ec1973a"),
            || async { true },
        )
        .await
        .unwrap();
    for old in [before, during] {
        assert_eq!(
            engine
                .execute_tracked("a", &press(), &old)
                .await
                .unwrap_err()
                .code,
            "AUTOMATION_PAUSED"
        );
    }
    hold(&engine, "a").await;
    assert_eq!(
        mock.dispatched_methods()
            .iter()
            .filter(|m| m.as_str() == "toggleMouse")
            .count(),
        3
    );
}

struct Disconnected;
impl Drain for Disconnected {
    fn drain(&self) -> agistack_automation_control::Confirmation<'_> {
        Box::pin(async { false })
    }
}

#[tokio::test]
async fn unconfirmed_browser_prevents_whole_computer_success() {
    let engine = DshCuaEngine::new(
        Arc::new(CuaProviderRegistry::new()),
        Arc::new(CuaPermissionStore::in_memory()),
        "",
    );
    let peer = Arc::new(Disconnected);
    engine.device.register_browser(peer.clone());
    let actor = ("tenant".into(), "user".into());
    let request = AutomationRequest {
        target_id: engine.control_status(&actor).target_id,
        pause: true,
        expected_revision: 1,
        operation_id: "020e4954-71eb-4f55-bd71-9c17efc27cff".into(),
    };
    let receipt = engine.change_control(actor, request).await.unwrap();
    assert_eq!(receipt.status, AutomationStatus::Unconfirmed);
    assert!(engine.device.native_ticket().is_none());
}

#[tokio::test]
async fn takeover_waits_for_every_native_provider_on_the_device() {
    let engine = DshCuaEngine::new(
        Arc::new(CuaProviderRegistry::new()),
        Arc::new(CuaPermissionStore::in_memory()),
        "",
    );
    let peer = Arc::new(Disconnected);
    engine.device.register_native(peer.clone());
    let actor = ("tenant".into(), "user".into());
    let request = AutomationRequest {
        target_id: engine.control_status(&actor).target_id,
        pause: true,
        expected_revision: 1,
        operation_id: "020e4954-71eb-4f55-bd71-9c17efc27cff".into(),
    };
    let receipt = engine.change_control(actor, request).await.unwrap();
    assert_eq!(receipt.status, AutomationStatus::Unconfirmed);
    assert!(engine.device.native_ticket().is_none());
}
