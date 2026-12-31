use crate::*;
use agistack_cua_contracts::CuaSystemPermissionStateDto;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Instant;

const ID: &str = "com.demo.Notes";
const SIGNED: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
fn app(id: &str) -> CuaAppDescriptor {
    CuaAppDescriptor {
        id: id.into(),
        app_name: id.into(),
        executable_path: None,
        icon_target: None,
        attributes: Default::default(),
    }
}
fn req(method: &str, params: Value) -> DshCuaRequest {
    DshCuaRequest {
        method: method.into(),
        params,
    }
}
fn engine(provider: Arc<dyn CuaProvider>) -> DshCuaEngine {
    let registry = Arc::new(CuaProviderRegistry::new());
    registry
        .register(provider.provider_name(), provider.clone())
        .unwrap();
    DshCuaEngine::new(registry, Arc::new(CuaPermissionStore::in_memory()), "")
}

#[tokio::test]
async fn capability_only_probe_does_not_select_an_app_or_request_access() {
    let provider = Arc::new(MockCuaProvider::default());
    let engine = engine(provider.clone());
    let effects = engine.effects().with_app_checkpoint(true);
    let caps = engine
        .execute_tracked("smoke", &req("getCapabilities", json!({})), &effects)
        .await
        .unwrap();
    assert!(caps["methods"].is_array());
    assert_eq!(provider.dispatched_methods(), ["getCapabilities"]);
    assert!(effects.permission_required().is_none());
    assert!(!effects.may_have_written());
    assert!(engine.applications().grants.is_empty());
}

#[test]
fn compiled_saved_view_permission_benchmark() {
    let store = CuaPermissionStore::in_memory();
    for index in 0..128 {
        store
            .record_decision(
                "one",
                &app(&format!("com.app.App{index}")),
                CuaConsentChoice::AlwaysView,
            )
            .unwrap();
    }
    let revision = store.revision();
    let start = Instant::now();
    for _ in 0..50_000 {
        let actual = store.check_access_for(
            "two",
            std::hint::black_box("com.app.App97"),
            &Default::default(),
            CuaAccess::View,
        );
        assert_eq!(actual, CuaAccessOutcome::Allowed);
    }
    eprintln!(
        "50,000 saved read checks against 128 apps, mean {:?}",
        start.elapsed() / 50_000
    );
    assert_eq!(revision, store.revision());
}

#[test]
fn downgrade_is_atomic_and_safe_even_after_an_older_host_rewrites_the_file() {
    use std::fs;
    let dir = std::env::temp_dir().join(format!("cua-levels-{}", std::process::id()));
    let path = dir.join("permissions.json");
    fs::create_dir_all(&dir).unwrap();
    let legacy = |id: &str, decision: &str| {
        json!({"id":id,"app_name":id,"decision":decision,
        "icon_target":null,"executable_path":null,"updated_at_ms":1})
    };
    let denied = "com.demo.Mail";
    let legacy_file = json!({"system_input_blocked":false,"records":{
        (ID): legacy(ID,"always_allow"), (denied):legacy(denied,"always_deny")
    }});
    fs::write(&path, legacy_file.to_string()).unwrap();
    let store = CuaPermissionStore::open(&path);
    let before = store.revision();
    assert_eq!(
        store.check_access("s", ID, &Default::default()),
        CuaAccessOutcome::Allowed
    );
    store
        .record_if_current("s", &app(ID), CuaConsentChoice::AlwaysView, Some(&before))
        .unwrap();
    assert!(store
        .record_if_current("s", &app(ID), CuaConsentChoice::AlwaysAllow, Some(&before))
        .is_err());
    let fresh = CuaPermissionStore::open(&path);
    assert_eq!(fresh.revision(), store.revision());
    assert_ne!(fresh.revision(), before);
    assert_eq!(
        fresh.check_access_for("s2", ID, &Default::default(), CuaAccess::View),
        CuaAccessOutcome::Allowed
    );
    assert_eq!(
        fresh.check_access("s2", ID, &Default::default()),
        CuaAccessOutcome::NeedsConsent
    );
    let current: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert!(current["records"].get(ID).is_none());
    assert_eq!(current["scoped_records"][ID]["decision"], "always_view");
    let mut rollback = json!({"system_input_blocked":current["system_input_blocked"],"records":current["records"]});
    rollback["records"]["com.demo.New"] = legacy("com.demo.New", "always_allow");
    fs::write(&path, rollback.to_string()).unwrap();
    let restored = CuaPermissionStore::open(&path);
    assert!(!restored.system_input_blocked());
    assert_eq!(
        restored.check_access("s3", denied, &Default::default()),
        CuaAccessOutcome::Denied
    );
    assert_eq!(
        restored.check_access("s3", ID, &Default::default()),
        CuaAccessOutcome::NeedsConsent
    );
    assert_eq!(
        restored.check_access("s3", "com.demo.New", &Default::default()),
        CuaAccessOutcome::Allowed
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn only_read_operations_use_the_lower_scope_and_private_parameters_are_rejected() {
    for &method in DSH_CUA_METHODS {
        if !dsh_protocol::method_requires_app_consent(method) {
            continue;
        }
        let view = matches!(
            method,
            "getApp"
                | "listWindows"
                | "getState"
                | "screenshot"
                | "getInputCapabilities"
                | "waitForElement"
                | "getText"
                | "listActions"
        );
        assert_eq!(
            req(method, json!({})).access() == CuaAccess::View,
            view,
            "{method}"
        );
    }
    for invalid in [
        req("getApp", json!({"selector":ID, "access":"admin"})),
        req("getApp", json!({"selector":ID, "launchIfNeeded":true})),
        req(
            "getApp",
            json!({"selector":ID,"access":"control","identity":"other"}),
        ),
        req(
            "getApp",
            json!({"selector":ID,"access":"control","path":"/tmp/app"}),
        ),
        req("findApps", json!({"query":ID, "installed":true})),
        req("getOrLaunchApp", json!({"selector":ID})),
        req("show", json!({"appHandle":"h","access":"view"})),
    ] {
        assert!(
            validate_dsh_request(&invalid, Default::default()).is_err(),
            "{invalid:?}"
        );
    }
}

#[tokio::test]
async fn control_upgrade_carries_original_process_and_window_then_downgrade_retires_handles() {
    let mock = Arc::new(MockCuaProvider::default());
    let engine = engine(mock.clone());
    let initial = engine.effects().with_app_checkpoint(true);
    let select = req("getApp", json!({"selector":ID,"access":"control"}));
    engine
        .execute_tracked("s", &select, &initial)
        .await
        .unwrap_err();
    assert_eq!(initial.permission_target().unwrap()["access"], "control");
    assert!(mock.dispatched_methods().is_empty());
    engine
        .save_app_decision("s", &app(ID), CuaConsentChoice::AlwaysView, None)
        .await
        .unwrap();
    let handle = engine
        .execute("s", &req("getApp", json!({"selector":ID})))
        .await
        .unwrap()["appHandle"]
        .clone();
    let params = json!({"appHandle":handle,"windowId":"win-1"});
    engine.sessions.observe_target(
        "s",
        &req("getApp", json!({})),
        &json!({
            "appHandle":handle, "pid":1234,"processStart":"first"
        }),
    );
    engine.sessions.observe_target(
        "s",
        &req("listWindows", params.clone()),
        &json!([{
            "windowId":"win-1","observedNumber":101,"title":"Private Title","bounds":{"x":0}
        }]),
    );
    engine
        .execute("s", &req("getState", params.clone()))
        .await
        .unwrap();
    let effect = engine.effects().with_app_checkpoint(true);
    let show = req("show", params.clone());
    assert_eq!(
        engine
            .execute_tracked("s", &show, &effect)
            .await
            .unwrap_err()
            .code,
        "APP_CONSENT_REQUIRED"
    );
    let target = effect.permission_target().unwrap();
    assert_eq!(target["access"], "control");
    assert_eq!(target["consent_app"], ID);
    assert!(DshCuaEngine::has_permission_target(target));
    assert!(!target.to_string().contains("Private Title"));
    assert!(!mock.dispatched_methods().contains(&"show".to_string()));
    let old = target["revision"].as_str();
    engine
        .save_app_decision("s", &app(ID), CuaConsentChoice::AlwaysAllow, old)
        .await
        .unwrap();
    assert!(engine.revoke_app_decision(ID, old).await.is_err());
    engine.execute("s", &show).await.unwrap();
    engine
        .execute(
            "s",
            &req(
                "sendKeyEvent",
                json!({"appHandle":handle,"windowId":"win-1","key":"Shift","direction":"down"}),
            ),
        )
        .await
        .unwrap();
    engine
        .save_app_decision("other", &app(ID), CuaConsentChoice::AlwaysView, None)
        .await
        .unwrap();
    assert_eq!(
        mock.dispatched_methods().last().unwrap(),
        "releaseHeldInputs"
    );
    assert_eq!(
        engine.execute("s", &show).await.unwrap_err().code,
        "INVALID_APP_HANDLE"
    );
}

#[derive(Default)]
struct LaunchProvider {
    calls: Mutex<Vec<String>>,
    running: std::sync::atomic::AtomicBool,
    changed: std::sync::atomic::AtomicBool,
}
#[async_trait]
impl CuaProvider for LaunchProvider {
    fn provider_name(&self) -> &str {
        "launch"
    }
    fn platform(&self) -> &str {
        "darwin"
    }
    async fn system_status(&self) -> CuaSystemPermissionStateDto {
        unreachable!()
    }
    async fn initial_capabilities(&self) -> Result<Option<Value>, DshCuaError> {
        Ok(Some(
            json!({"platform":"darwin","methods":["getApp","findApps","listApps"],"launchIfNeeded":true,"rendererAccessibility":true}),
        ))
    }
    async fn dispatch(&self, _: &str, request: &DshCuaRequest) -> Result<Value, DshCuaError> {
        self.calls.lock().unwrap().push(request.method.clone());
        let signature = if self.changed.load(std::sync::atomic::Ordering::Relaxed) {
            "b".repeat(64)
        } else {
            SIGNED.to_owned()
        };
        match request.method.as_str() {
            "listApps" => {
                Ok(json!([{"id":ID, "isRunning":true, "name":"Notes", "identity":signature}]))
            }
            "findApps" => {
                assert_eq!(request.params, json!({"query":ID,"installed":true}));
                Ok(json!([{"id":ID,"name":"Notes","identity":signature,"isRunning":false}]))
            }
            "getApp" => {
                let control = request.params["access"] == "control";
                if control {
                    assert_eq!(request.params["identity"], SIGNED);
                } else {
                    assert_eq!(request.params, json!({"selector":ID}));
                }
                Ok(
                    json!({"appHandle":"b","appId":ID,"identity":signature,"rendererAccessibilityRequested":control}),
                )
            }
            "getOrLaunchApp" => {
                assert_eq!(request.params["identity"], SIGNED);
                let running = self
                    .running
                    .swap(true, std::sync::atomic::Ordering::Relaxed);
                Ok(
                    json!({"appHandle":"a","appId":ID,"identity":SIGNED,"launched": !running,"rendererAccessibilityRequested":false}),
                )
            }
            _ => unreachable!(),
        }
    }
}

#[tokio::test]
async fn cold_launch_revalidates_signature_and_is_never_inferred_from_a_legacy_control_grant() {
    let native = Arc::new(LaunchProvider::default());
    let engine = engine(native.clone());
    let launch = req(
        "getApp",
        json!({"selector":ID,"access":"control","launchIfNeeded":true}),
    );
    engine
        .save_app_decision("s", &app(ID), CuaConsentChoice::AlwaysAllow, None)
        .await
        .unwrap();
    let effects = engine.effects().with_app_checkpoint(true);
    engine
        .execute_tracked("s", &launch, &effects)
        .await
        .unwrap_err();
    let target = effects.permission_target().unwrap();
    assert_eq!(target["launch_if_needed"], true);
    let mut changed = target.clone();
    changed["identity"] = json!("other");
    assert!(engine.recheck_consent_app("s", &changed).await.is_err());
    let descriptor = engine.recheck_consent_app("s", target).await.unwrap();
    assert!(!effects.may_have_written());
    assert!(native.calls.lock().unwrap().iter().all(|s| s == "findApps"));
    engine
        .save_app_decision(
            "s",
            &descriptor,
            CuaConsentChoice::AlwaysAllow,
            target["revision"].as_str(),
        )
        .await
        .unwrap();
    for launched in [true, false] {
        let effects = engine.effects();
        let out = engine
            .execute_tracked("s", &launch, &effects)
            .await
            .unwrap();
        assert_eq!(out["launched"], launched);
        assert_eq!(effects.may_have_written(), launched);
    }
    for access in ["view", "control"] {
        let effects = engine.effects();
        let select = req("getApp", json!({"selector":ID,"access":access}));
        engine
            .execute_tracked("s", &select, &effects)
            .await
            .unwrap();
        assert_eq!(effects.may_have_written(), access == "control");
    }
}

#[tokio::test]
async fn changed_signer_cannot_borrow_old_control_or_upgrade_a_view_grant() {
    let native = Arc::new(LaunchProvider::default());
    let engine = engine(native.clone());
    let target = json!({"consent_app":ID, "access":"view"});
    let descriptor = engine.recheck_consent_app("s", &target).await.unwrap();
    engine
        .save_app_decision("s", &descriptor, CuaConsentChoice::AlwaysAllow, None)
        .await
        .unwrap();
    native
        .changed
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(engine.recheck_consent_app("s", &target).await.is_err());
    let read = req("getApp", json!({"selector":ID}));
    assert_eq!(
        engine.execute("s", &read).await.unwrap_err().code,
        "APP_TARGET_MISMATCH"
    );
    engine
        .save_app_decision("s", &app(ID), CuaConsentChoice::AlwaysView, None)
        .await
        .unwrap();
    let mut other = descriptor;
    other
        .attributes
        .insert("cua.identity".into(), vec!["b".repeat(64)]);
    assert!(engine
        .save_app_decision("s", &other, CuaConsentChoice::AlwaysAllow, None)
        .await
        .is_err());
    assert_eq!(
        engine.permissions.check_access("s", ID, &other.attributes),
        CuaAccessOutcome::NeedsConsent
    );
    assert!(engine.execute("s", &read).await.is_err());
    engine.revoke_app_decision(ID, None).await.unwrap();
    let refreshed = engine.recheck_consent_app("s", &target).await.unwrap();
    assert_eq!(
        refreshed.attributes["cua.identity"],
        other.attributes["cua.identity"]
    );
    engine
        .save_app_decision("s", &refreshed, CuaConsentChoice::AlwaysView, None)
        .await
        .unwrap();
    assert!(engine.execute("s", &read).await.is_ok());
    assert_eq!(
        engine
            .permissions
            .check_access("s", ID, &refreshed.attributes),
        CuaAccessOutcome::NeedsConsent
    );
}
