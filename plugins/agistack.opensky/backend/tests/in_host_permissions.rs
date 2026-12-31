#![cfg(feature = "in-host")]

mod support;

use std::sync::Arc;

use agistack_desktop_control::{
    ConsentTokenRegistry, DesktopControlPort, DesktopHardwareArbiter, DesktopNativeDriver,
    FakeDesktopAction, FakeDesktopDriver, FakeSurfaceBridge, SurfaceBridgeTransport,
};
use agistack_opensky_plugin::OpenskyPlugin;
use agistack_runtime::{HostKernel, InMemoryScopedStorage, ScopedDesktopPort};
use serde_json::{json, Value};

use support::{call_route, setup_opensky};

#[tokio::test]
async fn opensky_open_settings_route_delegates_to_driver_and_returns_opened_true_when_supported() {
    let h = setup_opensky(None, &[]).await;

    // 1. When the native driver supports opening OS settings, route delegates and returns opened=true.
    h.driver.set_open_permission_settings_result(Ok(true));
    let resp = call_route(
        &h.kernel,
        "POST",
        "/permissions/open-settings",
        Some(json!({ "permission": "screen" })),
    )
    .await;
    assert_eq!(resp.status, 200);
    let body: Value = serde_json::from_slice(resp.body.as_bytes().unwrap()).unwrap();
    assert_eq!(body["opened"], true);
    assert_eq!(body["permission"], "screen");
    assert!(
        body["guidance"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty()),
        "guidance must be non-empty"
    );
    assert!(
        h.driver.recorded_actions().iter().any(|action| matches!(
            action,
            FakeDesktopAction::OpenPermissionSettings { permission } if permission == "screen"
        )),
        "driver must receive OpenPermissionSettings('screen')"
    );

    // 2. When the native driver reports unsupported (Ok(false)), route returns opened=false with guidance.
    h.driver.clear_actions();
    h.driver.set_open_permission_settings_result(Ok(false));
    let resp_false = call_route(
        &h.kernel,
        "POST",
        "/permissions/open-settings",
        Some(json!({ "permission": "accessibility" })),
    )
    .await;
    assert_eq!(resp_false.status, 200);
    let body_false: Value = serde_json::from_slice(resp_false.body.as_bytes().unwrap()).unwrap();
    assert_eq!(body_false["opened"], false);
    assert_eq!(body_false["permission"], "accessibility");
    assert!(
        body_false["guidance"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty()),
        "guidance must remain non-empty when opened=false"
    );

    // 3. Arbitrary/invalid permission target fails closed with 400 and never touches the driver.
    h.driver.clear_actions();
    let bad = call_route(
        &h.kernel,
        "POST",
        "/permissions/open-settings",
        Some(json!({ "permission": "x-apple.systempreferences:evil" })),
    )
    .await;
    assert_eq!(bad.status, 400);
    assert!(
        h.driver.recorded_actions().is_empty(),
        "invalid permission must not reach native driver"
    );

    // 4. Missing desktop:inspect capability fails closed with 403 and never touches the driver.
    let kernel_no_inspect = HostKernel::new("desktop");
    kernel_no_inspect.attach_storage_port(Arc::new(InMemoryScopedStorage::new()));
    let driver_no_inspect = Arc::new(FakeDesktopDriver::new());
    driver_no_inspect.set_open_permission_settings_result(Ok(true));
    let port_no_inspect = Arc::new(DesktopControlPort::new(
        Arc::new(DesktopHardwareArbiter::new()),
        Arc::new(ConsentTokenRegistry::new()),
        Arc::clone(&driver_no_inspect) as Arc<dyn DesktopNativeDriver>,
        Arc::new(FakeSurfaceBridge::new()) as Arc<dyn SurfaceBridgeTransport>,
    ));
    kernel_no_inspect.attach_desktop_port(port_no_inspect as Arc<dyn ScopedDesktopPort>);
    let grants: Vec<String> = agistack_opensky_plugin::legacy_manifest()
        .permissions
        .required
        .into_iter()
        .filter(|cap| cap != "desktop:inspect")
        .collect();
    kernel_no_inspect
        .mount_plugin(Arc::new(OpenskyPlugin::new()), None, Some(grants))
        .await
        .expect("mount opensky without desktop:inspect");

    let denied = call_route(
        &kernel_no_inspect,
        "POST",
        "/permissions/open-settings",
        Some(json!({ "permission": "microphone" })),
    )
    .await;
    assert_eq!(denied.status, 403);
    assert!(
        driver_no_inspect.recorded_actions().is_empty(),
        "denied desktop:inspect must not invoke driver"
    );
}

#[tokio::test]
async fn stopping_sharing_survives_remount_without_stopping_voice_or_regranting_on_probe() {
    let h = setup_opensky(None, &[]).await;
    let status = || call_route(&h.kernel, "GET", "/status", None);
    let initial: Value = support::parse_json(&status().await);
    assert_eq!(initial["sharing"], "ready");
    let stop = call_route(
        &h.kernel,
        "POST",
        "/sharing",
        Some(json!({"enabled":false})),
    )
    .await;
    assert_eq!(stop.status, 200);
    let body: Value = support::parse_json(&stop);
    assert_eq!(body["sharing"], "stopped");
    h.kernel
        .unload_plugin("agistack.opensky", false)
        .await
        .unwrap();
    h.kernel
        .mount_plugin(Arc::new(OpenskyPlugin::new()), None, None)
        .await
        .unwrap();
    let _ = call_route(&h.kernel, "GET", "/permissions", None).await;
    let restored: Value = support::parse_json(&status().await);
    assert_eq!(restored["sharing"], "stopped");
    let restart = call_route(&h.kernel, "POST", "/sharing", Some(json!({"enabled":true}))).await;
    assert_eq!(restart.status, 200);
    let updated: Value = support::parse_json(&restart);
    assert_eq!(updated["sharing"], "ready");
}

#[tokio::test]
async fn permission_requests_require_an_explicit_allowlisted_target() {
    let h = setup_opensky(None, &[]).await;
    for path in ["/permissions", "/permissions/open-settings"] {
        for payload in [json!({}), json!({"permission":"unknown"})] {
            let response = call_route(&h.kernel, "POST", path, Some(payload)).await;
            assert_eq!(response.status, 400);
        }
    }
}

#[tokio::test]
async fn blocked_workflow_resumes_once_after_remount_and_only_on_the_same_target() {
    let h = setup_opensky(None, &[]).await;
    h.bridge
        .set_handler(Arc::new(|_, _, _| Ok(json!({ "approved": true }))));
    let created = call_route(
        &h.kernel,
        "POST",
        "/workflows",
        Some(json!({
            "name":"two-steps", "lines": ["type first", "type second"]
        })),
    )
    .await;
    let wf: Value = support::parse_json(&created);
    let path = format!("/workflows/{}/run", wf["id"].as_str().unwrap());
    h.driver.set_on_input_hook(Some(Arc::new(|action, driver| {
        if matches!(action, FakeDesktopAction::TypeText { text } if text == "first") {
            driver.set_permissions(json!({"accessibility":false,"screen":"granted"}));
        }
    })));
    let run = call_route(&h.kernel, "POST", &path, Some(json!({}))).await;
    let paused: Value = support::parse_json(&run);
    assert_eq!(paused["status"], "permission_required", "{paused}");
    assert_eq!(paused["steps_executed"], 1);
    h.kernel
        .unload_plugin("agistack.opensky", false)
        .await
        .unwrap();
    h.kernel
        .mount_plugin(Arc::new(OpenskyPlugin::new()), None, None)
        .await
        .unwrap();
    h.driver
        .set_permissions(json!({"accessibility":true,"screen":"granted"}));
    let resume = || {
        call_route(
            &h.kernel,
            "POST",
            &path,
            Some(json!({"resume_run_id":paused["run_id"]})),
        )
    };
    let status: Value = support::parse_json(&call_route(&h.kernel, "GET", "/status", None).await);
    assert_eq!(status["pending_workflow"]["run_id"], paused["run_id"]);
    h.driver
        .set_foreground_identity("win-2", "demo.app", "Demo Window", 4242);
    assert_eq!(resume().await.status, 409);
    h.driver
        .set_foreground_identity("win-1", "demo.app", "Demo Window", 4242);
    let (a, b) = tokio::join!(resume(), resume());
    assert!(matches!((a.status, b.status), (200, 409) | (409, 200)));
    let actions: Vec<_> = h
        .driver
        .recorded_actions()
        .into_iter()
        .filter_map(|a| match a {
            FakeDesktopAction::TypeText { text } => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(actions, ["first", "second"]);
}

#[tokio::test]
async fn agent_preflight_is_read_only_and_confirm_rejects_a_replaced_target() {
    let h = setup_opensky(None, &[]).await;
    h.driver
        .set_permissions(json!({"accessibility": true, "screen":"denied"}));
    let pause = |id: uuid::Uuid| {
        h.kernel
            .events()
            .request(agistack_runtime::EventEnvelope::new(
                "tools.invoke.desktop",
                "agistack.agent-runtime",
                &agistack_runtime::PrincipalContext::local_desktop(),
                json!({
                    "session_id":"opensky-test-session",
                    "permission_id":id.to_string(),
                    "arguments":{"actions":[support::make_action("screenshot","none")]}
                }),
            ))
    };
    let id = uuid::Uuid::new_v4();
    let other = uuid::Uuid::new_v4();
    let required = "DESKTOP_PERMISSION_REQUIRED:screen_recording";
    assert!(pause(id).await.unwrap_err().to_string().contains(required));
    let check = |confirm, id: uuid::Uuid| {
        let args = json!({
            "session_id":"opensky-test-session",
            "permission":"screen_recording",
            "target":{"permission_id":id.to_string()},
            "confirm":confirm
        });
        h.kernel
            .events()
            .request(agistack_runtime::EventEnvelope::new(
                "opensky.sharing.check",
                "agistack.agent-runtime",
                &agistack_runtime::PrincipalContext::local_desktop(),
                args,
            ))
    };
    assert_eq!(check(false, id).await.unwrap()["ready"], false);
    assert_eq!(check(true, id).await.unwrap()["ready"], false);
    h.driver
        .set_foreground_identity("win-1", "demo.app", "Demo Window", 9942);
    // Another paused operation in the same session must not overwrite this one.
    assert!(pause(other)
        .await
        .unwrap_err()
        .to_string()
        .contains(required));
    assert!(!pause(id).await.unwrap_err().to_string().contains(required));
    h.driver
        .set_permissions(json!({"accessibility":true,"screen":"granted"}));
    assert_eq!(check(false, id).await.unwrap()["ready"], true);
    assert_eq!(
        check(true, uuid::Uuid::new_v4()).await.unwrap()["ready"],
        false
    );
    assert_eq!(check(true, id).await.unwrap()["ready"], false);
    assert_eq!(check(true, other).await.unwrap()["ready"], true);
    // Lose the reply before the Agent has durably reserved a successor.
    // A retry must validate the target again without consuming the pause.
    assert_eq!(check(true, other).await.unwrap()["ready"], true);
    h.driver
        .set_foreground_identity("win-1", "demo.app", "Demo Window", 4242);
    assert_eq!(check(true, other).await.unwrap()["ready"], false);
    let (a, b) = tokio::join!(check(true, id), check(true, id));
    assert_eq!(a.unwrap()["ready"], true);
    assert_eq!(b.unwrap()["ready"], true);
    // Stopping sharing must prevent both kinds of retries, even if the OS
    // permission and the target still match.
    for enabled in [false, true] {
        let response = call_route(
            &h.kernel,
            "POST",
            "/sharing",
            Some(json!({"enabled":enabled})),
        )
        .await;
        assert_eq!(response.status, 200);
        for confirm in [false, true] {
            assert_eq!(check(confirm, id).await.unwrap()["ready"], enabled);
        }
    }
    h.driver
        .set_permissions(json!({"accessibility":true,"screen":"denied"}));
    assert_eq!(check(true, id).await.unwrap()["ready"], false);
    assert!(h.driver.recorded_actions().is_empty());
}

#[tokio::test]
async fn legacy_opensky_without_sharing_controls_stays_off_until_upgraded() {
    use agistack_opensky_plugin::OpenskyFactory;
    use agistack_runtime::{
        scoped_api::service::GuestServiceGate, PluginManifestV2, PrincipalContext, RuntimeResult,
        ScopedHostApi, ZeroPrivilegePlugin,
    };

    struct Legacy(PluginManifestV2);

    #[async_trait::async_trait]
    impl GuestServiceGate for Legacy {
        async fn select(&self, _: PrincipalContext, op: &str) -> RuntimeResult<String> {
            assert!(self.0.permissions.required.iter().any(|cap| cap == op));
            Ok("opensky".into())
        }
    }

    #[async_trait::async_trait]
    impl ZeroPrivilegePlugin for Legacy {
        fn manifest(&self) -> PluginManifestV2 {
            self.0.clone()
        }

        async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
            host.activate_guest_service(Arc::new(Self(self.manifest())))
                .await
        }
    }

    let h = setup_opensky(None, &[]).await;
    let kernel = &h.kernel;
    let status = || call_route(kernel, "GET", "/status", None);
    kernel
        .unload_plugin("agistack.opensky", false)
        .await
        .unwrap();
    let contracts = OpenskyFactory::service_contracts();
    let mut legacy = contracts
        .iter()
        .find(|s| s.contract_version == "0.1.0")
        .unwrap()
        .manifest
        .clone();
    kernel
        .register_guest_adapter_with_contracts(
            agistack_opensky_plugin::legacy_manifest(),
            contracts,
            || Arc::new(OpenskyFactory::new()),
        )
        .unwrap();
    kernel.preflight_guest_service(&legacy).unwrap();
    let mut unknown = legacy.clone();
    unknown.version = "0.1.1".into();
    assert!(kernel.preflight_guest_service(&unknown).is_err());
    let mut widened = legacy.clone();
    widened
        .permissions
        .required
        .push("route:register:/sharing".into());
    assert!(kernel.preflight_guest_service(&widened).is_err());
    kernel
        .mount_plugin(Arc::new(Legacy(legacy.clone())), None, None)
        .await
        .unwrap();
    legacy.permissions.required.sort_unstable();
    assert_eq!(
        kernel.permissions().plugin_grants(&legacy.id),
        legacy.permissions.required
    );
    let _ = call_route(kernel, "GET", "/permissions", None).await;
    assert_eq!(
        support::parse_json::<Value>(&status().await)["sharing"],
        "stopped"
    );
    kernel
        .unload_plugin("agistack.opensky", false)
        .await
        .unwrap();
    kernel
        .mount_plugin(Arc::new(OpenskyPlugin::new()), None, None)
        .await
        .unwrap();
    let _ = call_route(kernel, "GET", "/permissions", None).await;
    assert_eq!(
        support::parse_json::<Value>(&status().await)["sharing"],
        "ready"
    );
}
