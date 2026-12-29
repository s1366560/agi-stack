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
    let grants: Vec<String> = agistack_opensky_plugin::manifest()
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
