#![cfg(feature = "in-host")]

use std::sync::Arc;

use agistack_adapters_cua::MockCuaProvider;
use agistack_cua_plugin::{CuaPlugin, PLUGIN_ID};
use agistack_ptc_wasm::WasmtimePtcRuntime;
use agistack_runtime::{
    EventEnvelope, HostKernel, PluginHttpRequest, PrincipalContext, RouteAuthMode, RuntimeResult,
};
use serde_json::{json, Value};

const DECISION: &str = "/access/decision";
const NOTES: &str = "com.demo.Notes";

async fn request(
    kernel: &HostKernel,
    principal: PrincipalContext,
    path: &str,
    body: Value,
) -> (u16, Value) {
    let method = if body.is_null() { "GET" } else { "POST" };
    let (path, query) =
        path.split_once("?session_id=")
            .map_or((path, Default::default()), |(path, id)| {
                (
                    path,
                    std::collections::BTreeMap::from([("session_id".into(), id.into())]),
                )
            });
    let route = kernel
        .routes()
        .match_route(PLUGIN_ID, method, path)
        .unwrap();
    assert_eq!(route.info.auth, RouteAuthMode::Required);
    if method == "POST" {
        assert_eq!(
            route.info.permission.as_deref(),
            Some("agistack.cua:manage")
        );
    }
    let res = (route.handler)(PluginHttpRequest {
        method: method.into(),
        plugin_id: PLUGIN_ID.into(),
        relative_path: path.into(),
        full_path: format!("/api/v1/p/{PLUGIN_ID}{path}"),
        path_params: Default::default(),
        query,
        headers: Default::default(),
        body: serde_json::to_vec(&body).unwrap(),
        principal,
        trace_id: "cua-test".into(),
    })
    .await;
    (
        res.status,
        serde_json::from_slice(res.body.as_bytes().unwrap()).unwrap(),
    )
}

async fn owner(kernel: &HostKernel, path: &str, body: Value) -> Value {
    let (status, response) = request(kernel, PrincipalContext::local_desktop(), path, body).await;
    assert_eq!(status, 200, "{response}");
    response
}

async fn invoke(kernel: &HostKernel, method: &str, params: Value) -> RuntimeResult<Value> {
    kernel
        .events()
        .request(EventEnvelope::new(
            "tools.invoke.cua",
            "test",
            &PrincipalContext::local_desktop(),
            json!({"session_id":"permissions", "arguments":{"method": method, "params":params}}),
        ))
        .await
}

async fn with_mock(profile: &str) -> (HostKernel, Arc<MockCuaProvider>) {
    let kernel = HostKernel::new(profile);
    let provider = Arc::new(MockCuaProvider::default());
    let plugin =
        CuaPlugin::with_provider_for_tests(Arc::new(WasmtimePtcRuntime::new()), provider.clone());
    kernel
        .mount_plugin(Arc::new(plugin), None, None)
        .await
        .unwrap();
    (kernel, provider)
}

#[path = "permissions/levels.rs"]
mod levels;

#[tokio::test]
async fn explicit_managed_consent_permits_exact_id_then_denies_and_invalidates_handles() {
    let (kernel, provider) = with_mock("desktop").await;
    let select = |id: &str| invoke(&kernel, "getApp", json!({"selector":id}));
    let allow = json!({"id":NOTES,"decision":"always_allow"});
    assert!(select(NOTES)
        .await
        .unwrap_err()
        .to_string()
        .contains("APP_CONSENT_REQUIRED"));
    assert_eq!(
        request(
            &kernel,
            PrincipalContext::anonymous("default"),
            DECISION,
            allow.clone()
        )
        .await
        .0,
        403
    );
    assert_eq!(
        owner(&kernel, DECISION, allow).await["grants"][0]["id"],
        NOTES
    );
    assert!(select("Notes").await.is_err());
    assert!(select("com.demo.Notes2").await.is_err());
    assert!(provider.dispatched_methods().is_empty());

    let handle = select(NOTES).await.unwrap()["output"]["appHandle"].clone();
    let windows = || invoke(&kernel, "listWindows", json!({"appHandle":handle}));
    assert!(windows().await.is_ok());
    let denied = owner(
        &kernel,
        DECISION,
        json!({"id":NOTES,"decision":"always_deny"}),
    )
    .await;
    assert_eq!(denied["grants"], json!([]));
    assert_eq!(denied["refusals"][0]["id"], NOTES);
    assert!(select(NOTES)
        .await
        .unwrap_err()
        .to_string()
        .contains("APP_ACCESS_DENIED"));
    assert!(windows().await.is_err());
    owner(&kernel, "/access/retry-approval", json!({"id":NOTES})).await;
    assert!(select(NOTES)
        .await
        .unwrap_err()
        .to_string()
        .contains("APP_CONSENT_REQUIRED"));
    owner(
        &kernel,
        DECISION,
        json!({"id":NOTES,"decision":"always_allow"}),
    )
    .await;
    assert!(
        windows().await.is_err(),
        "a newly granted app must still need a fresh handle"
    );
    assert!(select(NOTES).await.is_ok());
    owner(&kernel, "/access/revoke", json!({"id":NOTES})).await;
    assert!(select(NOTES).await.is_err());
    kernel.dispose().await;
}

#[tokio::test]
async fn malformed_or_forbidden_selectors_cannot_create_a_grant() {
    let (kernel, _) = with_mock("desktop").await;
    for (id, expected) in [
        ("", 400),
        ("Notes", 400),
        ("com..Notes", 400),
        ("com.demo.*", 400),
        ("/tmp/Notes.app", 400),
        (" com.demo.Notes", 400),
        ("com.apple.KeychainAccess", 403),
        ("COM.APPLE.PASSWORDS", 403),
        ("com.apple.systempreferences", 403),
    ] {
        let body = json!({"id":id,"decision":"always_allow"});
        let (status, response) =
            request(&kernel, PrincipalContext::local_desktop(), DECISION, body).await;
        assert_eq!(status, expected, "{id}");
        assert_eq!(response["failure"]["effect"], "none");
        assert_eq!(
            response["failure"]["code"],
            if expected == 400 {
                "INVALID_APP_ID"
            } else {
                "APP_TARGET_FORBIDDEN"
            }
        );
    }
    for body in [
        json!({"id":NOTES}),
        json!({"id":NOTES, "decision":"allow"}),
        json!({"id":NOTES,"decision":"always_allow","attributes":{"name":"Notes"}}),
    ] {
        assert_eq!(
            request(&kernel, PrincipalContext::local_desktop(), DECISION, body)
                .await
                .0,
            400
        );
    }
    assert_eq!(
        owner(&kernel, "/access/applications", Value::Null).await["grants"],
        json!([])
    );
    kernel.dispose().await;
}

#[tokio::test]
async fn desktop_policy_and_grant_survive_remount_but_are_never_loaded_in_cloud() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("permissions.json");
    let run = async |profile: &str| {
        let kernel = HostKernel::new(profile);
        let plugin = CuaPlugin::new(path.clone(), Arc::new(WasmtimePtcRuntime::new()));
        kernel
            .mount_plugin(Arc::new(plugin), None, None)
            .await
            .unwrap();
        kernel
    };
    let input = "/access/system-input";
    let apps = "/access/applications";
    let allow = json!({"id":NOTES,"decision":"always_allow"});
    let first = run("desktop").await;
    assert_eq!(owner(&first, input, Value::Null).await["blocked"], true);
    owner(&first, input, json!({"blocked":false})).await;
    owner(&first, DECISION, allow.clone()).await;
    first.dispose().await;
    let cloud = run("cloud").await;
    assert_eq!(owner(&cloud, apps, Value::Null).await["grants"], json!([]));
    assert_eq!(owner(&cloud, input, Value::Null).await["writable"], false);
    let sys = owner(&cloud, "/access/system", Value::Null).await;
    assert_eq!(sys["helper_available"], false);
    assert_eq!(sys["supports_system_input"], false);
    assert_eq!(sys["platform"], "unsupported");
    assert_eq!(
        request(&cloud, PrincipalContext::local_desktop(), DECISION, allow)
            .await
            .0,
        403
    );
    cloud.dispose().await;
    let second = run("desktop").await;
    assert_eq!(owner(&second, input, Value::Null).await["blocked"], false);
    assert_eq!(
        owner(&second, apps, Value::Null).await["grants"][0]["id"],
        NOTES
    );
    second.dispose().await;
}

#[tokio::test]
async fn cloud_cannot_dispatch_to_a_local_provider() {
    let (kernel, provider) = with_mock("cloud").await;
    assert!(invoke(&kernel, "listApps", json!({})).await.is_err());
    assert!(provider.dispatched_methods().is_empty());
    kernel.dispose().await;
}

#[tokio::test]
async fn plugin_quickjs_checks_consent_redacts_unselected_values_and_releases_on_failure() {
    let (kernel, provider) = with_mock("desktop").await;
    let run = |args: Value| {
        kernel.events().request(EventEnvelope::new(
            "tools.invoke.cua_run_code",
            "test",
            &PrincipalContext::local_desktop(),
            json!({"session_id":"permissions", "arguments":args}),
        ))
    };
    let code = r#"
        const app = await cua.getApp("com.demo.Notes");
        await app.typeText("for-the-editor-only");
        return (await app.getWindows()).length;
    "#;
    let err = run(json!({"code":code,"timeout_ms":"100"}))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("INVALID_PARAMS"));
    assert!(provider.dispatched_methods().is_empty());
    let denied = run(json!({"code":code})).await.unwrap_err();
    assert!(
        denied.to_string().contains("APP_CONSENT_REQUIRED"),
        "{denied}"
    );
    assert!(provider.dispatched_methods().is_empty());
    owner(
        &kernel,
        DECISION,
        json!({"id":NOTES,"decision":"always_allow"}),
    )
    .await;
    let success = run(json!({"code":code})).await.unwrap();
    assert_eq!(success["output"]["result"], 1);
    assert_eq!(success["output_truncated"], false);
    let summary = success.to_string();
    assert!(summary.contains("typeText"));
    assert!(!summary.contains("for-the-editor-only"));
    assert!(!summary.contains("Main Window"));
    let err = run(json!({"code":r#"
        const app = await cua.getApp("com.demo.Notes");
        await app.sendKeyEvent("Shift", "down");
        throw new Error("test interruption");
    "#}))
    .await
    .unwrap_err();
    assert!(err.to_string().contains("test interruption"), "{err}");
    assert_eq!(
        provider.dispatched_methods().last().unwrap(),
        "releaseHeldInputs"
    );
    assert_eq!(
        invoke(&kernel, "getHeldInputs", json!({})).await.unwrap()["output"]["held"],
        json!([])
    );
    kernel.dispose().await;
}

#[tokio::test]
async fn caller_cannot_borrow_another_sessions_app_handles_or_reset_it() {
    let (kernel, _) = with_mock("desktop").await;
    owner(
        &kernel,
        DECISION,
        json!({"id":NOTES,"decision":"always_allow"}),
    )
    .await;
    let handle = invoke(&kernel, "getApp", json!({"selector":NOTES}))
        .await
        .unwrap()["output"]["appHandle"]
        .clone();
    let mut principal = PrincipalContext::anonymous("default");
    principal.user_id = "session:other".into();
    principal.auth_method = "session_tool".into();
    principal.role = "member".into();
    let call = |tool: &str, args: Value| {
        kernel.events().request(EventEnvelope::new(
            format!("tools.invoke.{tool}"),
            "agistack.agent-runtime",
            &principal,
            json!({"session_id":"permissions","tool":tool,"arguments":args}),
        ))
    };
    let read = json!({"method":"listWindows","params":{"appHandle":handle}});
    assert!(call("cua", read.clone()).await.is_err());
    assert!(call("cua_run_code", json!({"code":"return 1;"}))
        .await
        .is_err());
    assert!(call("cua_reset", json!({})).await.is_err());
    assert!(invoke(&kernel, "listWindows", read["params"].clone())
        .await
        .is_ok());
    kernel.dispose().await;
}

#[tokio::test]
async fn malformed_reset_never_falls_back_to_the_default_session() {
    let (kernel, provider) = with_mock("desktop").await;
    for body in [
        json!({"session_id": 42}),
        json!({"session_id": ""}),
        json!({"session_id":"bad/name"}),
        json!({"sessionId":"mistyped"}),
        json!([]),
    ] {
        let (status, _) = request(&kernel, PrincipalContext::local_desktop(), "/reset", body).await;
        assert_eq!(status, 400);
    }
    assert!(provider.dispatched_methods().is_empty());
    assert_eq!(
        owner(&kernel, "/reset", json!({})).await["session_id"],
        "default"
    );
    kernel.dispose().await;
}

fn deletion(session: &str) -> EventEnvelope {
    use agistack_agent_runtime_contracts::{AGENT_RUNTIME_PLUGIN_ID, TOPIC_AGENT_SESSION_DELETED};
    let mut principal = PrincipalContext::anonymous("default");
    principal.user_id = format!("session:{session}");
    principal.auth_method = "session_tool".into();
    principal.role = "member".into();
    EventEnvelope::new(
        TOPIC_AGENT_SESSION_DELETED,
        AGENT_RUNTIME_PLUGIN_ID,
        &principal,
        json!({"session_id":session,"tenant_id":"default"}),
    )
}

#[tokio::test]
async fn authenticated_deletion_cleans_only_the_deleted_session() {
    let (kernel, provider) = with_mock("desktop").await;
    owner(
        &kernel,
        DECISION,
        json!({"id":NOTES,"decision":"always_allow"}),
    )
    .await;
    let run = |sid: &str, method: &str, params: Value| {
        kernel.events().request(EventEnvelope::new(
            "tools.invoke.cua",
            "test",
            &PrincipalContext::local_desktop(),
            json!({"session_id":sid,"arguments":{"method":method,"params":params}}),
        ))
    };
    let mut handles = vec![];
    for id in ["first", "second"] {
        let selected = run(id, "getApp", json!({"selector":NOTES})).await.unwrap();
        let handle = selected["output"]["appHandle"].clone();
        run(
            id,
            "sendKeyEvent",
            json!({"appHandle":handle,"key":"Shift","direction":"down"}),
        )
        .await
        .unwrap();
        handles.push(handle);
    }
    let good = deletion("first");
    let mut wrong_source = good.clone();
    wrong_source.source_plugin = "unrelated".into();
    let mut wrong_caller = good.clone();
    wrong_caller.user_id = "session:second".into();
    let mut wrong_tenant = good.clone();
    wrong_tenant.payload["tenant_id"] = json!("other");
    let mut cross_tenant = wrong_tenant.clone();
    cross_tenant.tenant_id = "other".into();
    let mut wrong_auth = good.clone();
    wrong_auth.caller_auth_method = "none".into();
    let mut privileged = good.clone();
    privileged.caller_superadmin = true;
    for fake in [
        wrong_source,
        wrong_caller,
        wrong_tenant,
        cross_tenant,
        wrong_auth,
        privileged,
        deletion("bad/id"),
    ] {
        kernel.events().publish(fake).await;
    }
    assert!(!provider
        .dispatched_methods()
        .iter()
        .any(|name| name == "releaseHeldInputs"));
    kernel.events().publish(good).await;
    assert_eq!(
        provider.dispatched_methods().last().unwrap(),
        "releaseHeldInputs"
    );
    assert!(run("first", "listWindows", json!({"appHandle":handles[0]}))
        .await
        .is_err());
    assert!(
        run("second", "listWindows", json!({"appHandle":handles[1]}))
            .await
            .is_ok()
    );
    assert_eq!(
        run("first", "getHeldInputs", json!({})).await.unwrap()["output"]["held"],
        json!([])
    );
    assert_eq!(
        run("second", "getHeldInputs", json!({})).await.unwrap()["output"]["held"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        owner(&kernel, "/access/applications", Value::Null).await["grants"][0]["id"],
        NOTES
    );
    kernel.dispose().await;
}

#[cfg(unix)]
#[tokio::test]
async fn preflight_probes_the_helper_once_and_unused_session_deletion_never_restarts_it() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let helper = dir.path().join("helper");
    std::fs::write(&helper, "#!/bin/sh\necho probe >> \"$0.started\"\n").unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let kernel = HostKernel::new("desktop");
    let plugin = CuaPlugin::new(
        dir.path().join("permissions.json"),
        Arc::new(WasmtimePtcRuntime::new()),
    );
    kernel
        .mount_plugin(Arc::new(plugin), Some(json!({"helper_bin":helper})), None)
        .await
        .unwrap();
    assert_eq!(kernel.events().publish(deletion("unused")).await, 1);
    for _ in 0..2 {
        let err = invoke(&kernel, "listApps", json!({})).await.unwrap_err();
        assert!(err.to_string().contains("CUA_HELPER_UNAVAILABLE"));
    }
    assert_eq!(
        std::fs::read_to_string(dir.path().join("helper.started")).unwrap(),
        "probe\n"
    );
    kernel.dispose().await;
}

#[tokio::test]
async fn catalog_is_local_read_only_and_rechecks_identity_before_consent() {
    let path = "/access/catalog";
    let (kernel, provider) = with_mock("desktop").await;
    let mut remote = PrincipalContext::local_desktop();
    remote.auth_method = "jwt".into();
    let grant = json!({"id":NOTES,"decision":"always_allow","from_catalog":true});
    for (path, body) in [(path, Value::Null), (DECISION, grant.clone())] {
        assert_eq!(request(&kernel, remote.clone(), path, body).await.0, 403);
    }
    assert!(provider.dispatched_methods().is_empty());
    let rows = owner(&kernel, path, Value::Null).await;
    assert_eq!(
        rows[0],
        json!({"id":NOTES,"app_name":"Notes","icon_data_url":null})
    );
    assert_eq!(
        owner(&kernel, "/access/applications", Value::Null).await["grants"],
        json!([])
    );
    let (status, refusal) = request(
        &kernel,
        PrincipalContext::local_desktop(),
        DECISION,
        json!({"id":"com.demo.Gone","decision":"always_allow","from_catalog":true}),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(refusal["failure"]["code"], "APP_NOT_AVAILABLE");
    let result = owner(&kernel, DECISION, grant).await;
    assert_eq!(result["grants"][0]["app_name"], "Notes");
    assert_eq!(result["grants"][0]["id"], NOTES);
    assert_eq!(
        provider.dispatched_methods(),
        ["listApps", "listApps", "listApps"]
    );
    kernel.dispose().await;
    let (kernel, provider) = with_mock("cloud").await;
    assert_eq!(
        request(
            &kernel,
            PrincipalContext::local_desktop(),
            path,
            Value::Null
        )
        .await
        .0,
        403
    );
    assert!(provider.dispatched_methods().is_empty());
    kernel.dispose().await;
}

#[tokio::test]
async fn desktop_owner_sees_only_the_selected_sessions_input_and_revoking_releases_it() {
    let (kernel, provider) = with_mock("desktop").await;
    owner(
        &kernel,
        DECISION,
        json!({"id":NOTES,"decision":"always_allow"}),
    )
    .await;
    let handle = invoke(&kernel, "getApp", json!({"selector":NOTES}))
        .await
        .unwrap()["output"]["appHandle"]
        .clone();
    invoke(&kernel, "getCapabilities", json!({})).await.unwrap();
    invoke(
        &kernel,
        "sendKeyEvent",
        json!({"appHandle":handle,"windowId":"win-1","key":"Shift","direction":"down"}),
    )
    .await
    .unwrap();
    let input =
        owner(&kernel, "/status?session_id=permissions", Value::Null).await["input"].clone();
    assert_eq!(input["held"], 1);
    assert_eq!(input["method"], "sendKeyEvent");
    assert!(!input.to_string().contains("Shift"));
    assert!(owner(&kernel, "/status?session_id=other", Value::Null)
        .await
        .get("input")
        .is_none());
    assert!(owner(&kernel, "/status", Value::Null)
        .await
        .get("input")
        .is_none());
    let (_, remote) = request(
        &kernel,
        PrincipalContext::anonymous("default"),
        "/status?session_id=permissions",
        Value::Null,
    )
    .await;
    assert!(remote.get("input").is_none());
    owner(&kernel, "/access/revoke", json!({"id":NOTES})).await;
    assert_eq!(
        provider.dispatched_methods().last().unwrap(),
        "releaseHeldInputs"
    );
    assert!(
        owner(&kernel, "/status?session_id=permissions", Value::Null)
            .await
            .get("input")
            .is_none()
    );
    kernel.dispose().await;
}

#[tokio::test]
async fn remote_management_cannot_request_system_dialogs_or_open_settings() {
    let (kernel, _) = with_mock("desktop").await;
    let mut remote = PrincipalContext::local_desktop();
    remote.auth_method = "jwt".into();
    for action in ["/access/open-settings", "/access/request-permission"] {
        let (status, result) = request(
            &kernel,
            remote.clone(),
            action,
            json!({"permission":"accessibility"}),
        )
        .await;
        assert_eq!(status, 403, "{action}: {result}");
        assert_eq!(result["error"], "DESKTOP_OWNER_REQUIRED");
    }
}

#[tokio::test]
async fn agent_consent_checkpoint_requires_the_original_app_and_explicit_confirmation() {
    let (kernel, provider) = with_mock("desktop").await;
    let mut principal = PrincipalContext::anonymous("default");
    principal.user_id = "session:permissions".into();
    principal.auth_method = "session_tool".into();
    principal.role = "member".into();
    let select = || {
        kernel.events().request(EventEnvelope::new(
            "tools.invoke.cua",
            "agistack.agent-runtime",
            &principal,
            json!({
                "session_id":"permissions",
                "arguments":{"method":"getApp","params":{"selector":NOTES}}
            }),
        ))
    };
    let pause = select().await.unwrap();
    assert_eq!(
        pause["desktop_permission"]["code"],
        "CUA_APP_CONSENT_REQUIRED"
    );
    let target = &pause["desktop_permission"]["target"];
    assert_eq!(target["consent_app"], NOTES);
    // A caught exception must not let another statement bypass the pause.
    let scripted = kernel
        .events()
        .request(EventEnvelope::new(
            "tools.invoke.cua_run_code",
            "agistack.agent-runtime",
            &principal,
            json!({"session_id":"permissions","arguments":{"code":r#"
                try { await cua.getApp('com.demo.Notes'); } catch {}
                try { await cua.getCapabilities(); } catch {}
                return true;
            "#}}),
        ))
        .await
        .unwrap();
    assert_eq!(scripted["desktop_permission"], pause["desktop_permission"]);
    assert!(provider.dispatched_methods().is_empty());
    let check = |target: Value, confirm: bool| {
        kernel.events().request(EventEnvelope::new(
            "cua.permission.check",
            "agistack.agent-runtime",
            &PrincipalContext::local_desktop(),
            json!({
                "session_id":"permissions","permission":"application",
                "target":target,"confirm":confirm
            }),
        ))
    };
    assert_eq!(check(target.clone(), false).await.unwrap()["ready"], false);
    owner(
        &kernel,
        DECISION,
        json!({"id":NOTES,"decision":"always_allow"}),
    )
    .await;
    assert_eq!(
        check(json!({"consent_app":"com.other.App"}), true)
            .await
            .unwrap()["ready"],
        false
    );
    assert_eq!(check(target.clone(), false).await.unwrap()["ready"], true);
    assert!(provider.dispatched_methods().is_empty());
    assert_eq!(check(target.clone(), true).await.unwrap()["ready"], true);
    assert_eq!(provider.dispatched_methods(), ["getApp"]);
    owner(
        &kernel,
        DECISION,
        json!({"id":NOTES,"decision":"always_deny"}),
    )
    .await;
    assert_eq!(check(target.clone(), true).await.unwrap()["ready"], false);
    assert!(select()
        .await
        .unwrap_err()
        .to_string()
        .contains("APP_ACCESS_DENIED"));
    kernel.dispose().await;
}

#[tokio::test]
async fn captured_errors_are_counted_even_if_the_script_returns_success() {
    let (kernel, _) = with_mock("desktop").await;
    let result = kernel
        .events()
        .request(EventEnvelope::new(
            "tools.invoke.cua_run_code",
            "test",
            &PrincipalContext::local_desktop(),
            json!({"session_id":"permissions","arguments":{"code":r#"
            await cua.getCapabilities();
            try { await cua.getApp('com.private.Target'); } catch {}
            return true;
        "#}}),
        ))
        .await
        .unwrap();
    assert_eq!(result["output"]["result"], true);
    assert_eq!(
        result["execution"],
        json!({"status":"partial_failure","total":2,"failed":1,"succeeded":1,"failure_codes":["APP_CONSENT_REQUIRED"]})
    );
    assert!(!result.to_string().contains("com.private.Target"));
    kernel.dispose().await;
}

#[tokio::test]
async fn permission_preview_requires_a_complete_checkpoint() {
    let (kernel, provider) = with_mock("desktop").await;
    let preview = |target: Value| {
        kernel.events().request(EventEnvelope::new(
            "cua.permission.check",
            "agistack.agent-runtime",
            &PrincipalContext::local_desktop(),
            json!({"session_id":"paused","permission":"accessibility","target":target,"confirm":false}),
        ))
    };
    let mut target = json!({"app":NOTES,"pid":64,"window":false});
    assert_eq!(preview(target.clone()).await.unwrap()["ready"], false);
    target["start"] = json!("100");
    assert_eq!(preview(target.clone()).await.unwrap()["ready"], true);
    target["window"] = json!(true);
    assert_eq!(preview(target).await.unwrap()["ready"], false);
    assert!(provider.dispatched_methods().is_empty());
    kernel.dispose().await;
}

#[path = "permissions/review.rs"]
mod review;
