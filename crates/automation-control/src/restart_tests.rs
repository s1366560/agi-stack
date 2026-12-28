use super::*;
use std::{fs, path::Path, process::Command};
use AutomationStatus::{Paused, Running, Unconfirmed};

fn user() -> Actor {
    ("tenant-name".into(), "device-owner".into())
}
fn request(control: &Control, pause: bool) -> AutomationRequest {
    let current = control.status(&user(), true);
    AutomationRequest {
        target_id: current.target_id,
        expected_revision: current.revision,
        operation_id: uuid::Uuid::new_v4().to_string(),
        pause,
    }
}

const BRIDGE: &str = "test-bridge-with-private-address";

#[tokio::test]
async fn new_execution_process_preserves_distinct_device_and_browser_latches() {
    let phase = "AGISTACK_TEST_AUTOMATION_CHILD";
    if let Some(dir) = std::env::var_os(phase) {
        let device = Device::persistent(Path::new(&dir));
        let browser = device.browser(BRIDGE, true);
        for gate in [&*browser, &device.control] {
            let paused = gate
                .apply(user(), request(gate, true), || async { true })
                .await
                .unwrap();
            assert_eq!(paused.status, Paused);
        }
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "restart_tests::new_execution_process_preserves_distinct_device_and_browser_latches",
        ])
        .env(phase, temp.path())
        .output()
        .unwrap();
    assert!(child.status.success());
    let device = Device::persistent(temp.path());
    assert!(device.control.ticket().is_none());
    assert!(device.interactive_paused()); // before Browser is remounted
    for file in fs::read_dir(temp.path().join("automation")).unwrap() {
        let file = file.unwrap();
        let bytes = fs::read_to_string(file.path()).unwrap();
        assert_eq!(bytes.len(), 65);
        assert!(!bytes.contains("tenant-name") && !bytes.contains("device-owner"));
        assert!(!file.file_name().to_string_lossy().contains(BRIDGE));
    }
    let other = ("another-tenant".into(), "device-owner".into());
    assert!(!device.control.status(&other, true).can_control);
    assert_eq!(
        device
            .control
            .apply(other, request(&device.control, false), || async { true })
            .await,
        Err(Refusal::Forbidden)
    );
    device
        .control
        .apply(user(), request(&device.control, false), || async { true })
        .await
        .unwrap();
    assert!(device
        .admit_native(&device.native_ticket().unwrap(), true)
        .is_none());
    let chrome = device.browser(BRIDGE, true);
    assert!(chrome.ticket().is_none());
    assert!(device.browser("other", true).ticket().is_some());
    chrome
        .apply(user(), request(&chrome, false), || async { true })
        .await
        .unwrap();
    drop(chrome);
    drop(device);
    let reopened = Device::persistent(temp.path());
    assert!(reopened.control.ticket().is_some());
    assert_eq!(
        reopened.browser(BRIDGE, true).status(&user(), true).status,
        Running
    );
    assert!(reopened
        .admit_native(&reopened.native_ticket().unwrap(), true)
        .is_some());
}

#[tokio::test]
async fn pending_release_is_fenced_on_disk_before_drain_and_cannot_resume_after_restart() {
    let temp = tempfile::tempdir().unwrap();
    let device = Device::persistent(temp.path());
    let old = request(&device.control, true);
    let status = device
        .control
        .apply(user(), old.clone(), || async {
            let midway = Device::persistent(temp.path());
            assert!(midway.control.ticket().is_none());
            assert_eq!(midway.control.status(&user(), true).status, Unconfirmed);
            false
        })
        .await
        .unwrap();
    assert_eq!(status.status, Unconfirmed);
    drop(device);
    let d = Device::persistent(temp.path());
    let control = &d.control;
    assert_eq!(
        control.apply(user(), old, || async { true }).await,
        Err(Refusal::Replaced)
    );
    assert_eq!(
        control
            .apply(user(), request(control, false), || async { true })
            .await,
        Err(Refusal::Conflict)
    );
    assert_eq!(
        control
            .apply(user(), request(control, true), || async { true })
            .await
            .unwrap()
            .status,
        Paused
    );
    assert_eq!(
        control
            .apply(user(), request(control, false), || async { true })
            .await
            .unwrap()
            .status,
        Running
    );
}

#[tokio::test]
async fn write_failure_or_corrupt_marker_never_confirms_release() {
    let temp = tempfile::tempdir().unwrap();
    let d = Device::persistent(temp.path());
    let path = temp.path().join("automation").join("computer");
    fs::write(path, b"x").unwrap();
    assert_eq!(
        d.control
            .apply(user(), request(&d.control, true), || async { true })
            .await
            .unwrap()
            .status,
        Unconfirmed
    );
    assert!(d.control.ticket().is_none());
    let next = Device::persistent(temp.path());
    assert!(next.control.ticket().is_none());
    assert!(!next.control.status(&user(), true).can_control);
}
