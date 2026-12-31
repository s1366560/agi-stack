use agistack_plugin_tools::PluginToolsFactory;
use agistack_plugins::PluginManager;
use agistack_ptc_wasm::WasmtimePtcRuntime;
use agistack_runtime::{EventEnvelope, HostKernel, PrincipalContext};
use serde_json::{json, Value};
use std::sync::Arc;

#[tokio::test]
async fn management_catalog_and_preflight_follow_the_actual_session_authority() {
    for profile in ["desktop", "cloud"] {
        let dir = tempfile::tempdir().unwrap();
        let kernel = HostKernel::new(profile);
        let manager = PluginManager::new(
            profile,
            dir.path(),
            kernel.clone(),
            Arc::new(WasmtimePtcRuntime::new()),
        );
        manager.register_native_plugin(Arc::new(PluginToolsFactory::new()));
        manager
            .bootstrap_all(&["agistack.plugin-tools".into()])
            .await;
        let session = PrincipalContext {
            user_id: "session:s1".into(),
            role: "member".into(),
            auth_method: "session_tool".into(),
            permissions: Default::default(),
            ..PrincipalContext::local_desktop()
        };
        for caller in [&session, &PrincipalContext::local_desktop()] {
            let admin = caller.auth_method != "session_tool";
            let dispatch = async |topic: &str, payload: Value| {
                kernel
                    .events()
                    .run_intercept(
                        EventEnvelope::new(topic, "agistack.agent-runtime", caller, payload),
                        Arc::new(|env| Box::pin(async move { Ok(env.payload) })),
                    )
                    .await
                    .unwrap()
            };
            let catalog = dispatch("tools.catalog", json!({"session_id":"s1","tools":[]})).await;
            for (name, field, unavailable, allowed) in [
                ("runtime_inspect", "scope", "diagnostics", "tools"),
                ("plugin_manager", "action", "inspect", "list"),
                ("plugin_market", "action", "detail", "versions"),
            ] {
                let tool = catalog["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|t| t["name"] == name);
                if profile == "cloud" && !admin {
                    assert!(tool.is_none());
                    continue;
                }
                let tool = tool.unwrap();
                let values = tool["input_schema"]["properties"][field]["enum"]
                    .as_array()
                    .unwrap();
                assert!(values.contains(&json!(allowed)));
                assert_eq!(values.contains(&json!(unavailable)), admin, "{name}");
                if !admin {
                    assert!(!tool["description"].as_str().unwrap().contains(unavailable));
                }
                for option in [allowed, unavailable] {
                    let result = dispatch(
                        "tools.pipeline",
                        json!({"session_id":"s1","tool":name, "arguments":{(field):option}}),
                    )
                    .await;
                    if admin || option == allowed {
                        assert!(result["denied_code"].is_null());
                    } else {
                        assert_eq!(result["denied_code"], "SESSION_MANAGEMENT_DENIED");
                        assert_eq!(result["allowed_options"], json!(values));
                        assert!(result["denied_reason"].as_str().unwrap().contains(allowed));
                        assert!(kernel
                            .events()
                            .request(EventEnvelope::new(
                                format!("tools.invoke.{name}"),
                                "agistack.agent-runtime",
                                caller,
                                json!({"session_id":"s1","arguments":{(field):option}})
                            ))
                            .await
                            .is_err());
                    }
                }
            }
        }
        kernel.dispose().await;
    }
}

#[tokio::test]
async fn dropping_manager_only_removes_management_tools_from_a_live_kernel() {
    let dir = tempfile::tempdir().unwrap();
    let kernel = HostKernel::new("cloud");
    let manager = PluginManager::new(
        "cloud",
        dir.path(),
        kernel.clone(),
        Arc::new(WasmtimePtcRuntime::new()),
    );
    let weak = Arc::downgrade(&manager);
    drop(manager);
    assert!(weak.upgrade().is_none());
    let session = PrincipalContext {
        user_id: "session:s1".into(),
        role: "member".into(),
        auth_method: "session_tool".into(),
        ..PrincipalContext::anonymous("tenant-a")
    };
    let dispatch = async |topic: &str, payload: Value| {
        kernel
            .events()
            .run_intercept(
                EventEnvelope::new(topic, "agistack.agent-runtime", &session, payload),
                Arc::new(|env| Box::pin(async move { Ok(env.payload) })),
            )
            .await
    };
    let ordinary = json!({"name":"spawn_subagent","plugin_id":"agistack.subagent-team"});
    let catalog = dispatch(
        "tools.catalog",
        json!({"session_id":"s1","tools":[
            ordinary, {"name":"plugin_manager","plugin_id":"agistack.plugin-tools"}
        ]}),
    )
    .await
    .unwrap();
    assert_eq!(catalog["tools"], json!([ordinary]));
    let spawn = json!({"session_id":"s1","tool":"spawn_subagent","arguments":{}});
    assert_eq!(
        dispatch("tools.pipeline", spawn.clone()).await.unwrap(),
        spawn
    );
    for name in [
        "plugin_manager",
        "plugin_market",
        "runtime_inspect",
        "session_plugin",
        "plugin_recommend",
    ] {
        let payload = json!({"session_id":"s1","tool":name,"arguments":{}});
        assert!(dispatch("tools.pipeline", payload).await.is_err());
    }
    kernel.dispose().await;
}
