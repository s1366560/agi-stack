use super::*;

#[tokio::test]
async fn session_model_reads_the_route_without_a_turn_or_a_local_fallback() {
    use agistack_harness::event_contracts::TOPIC_AGENT_EXECUTION_DISPATCH;
    use agistack_runtime::{EffectStack, ScopePath};

    let kernel = HostKernel::new("test-model-probe");
    let model = Arc::new(CapturingModel::default());
    let harness = HarnessRuntime::new(
        HarnessConfig::default(),
        Arc::new(InMemorySessionPersistence::new()),
        model.clone(),
    )
    .with_event_bus(kernel.events().clone())
    .into_arc();
    let plugin = Arc::new(AgentRuntimePlugin::new(
        harness,
        "workspace_write".into(),
        Arc::new(NoopWorkspace),
    ));
    kernel.mount_plugin(plugin, None, None).await.unwrap();
    let effects = EffectStack::new();
    kernel.events().handle_bail_in(
        &ScopePath::Global, "remote", TOPIC_AGENT_EXECUTION_DISPATCH, 50,
        Arc::new(|env| Box::pin(async move {
            assert_eq!(env.payload["query_only"], true);
            assert_eq!(env.payload["view"], "model");
            assert!(env.payload.get("message").is_none());
            Ok(match env.payload["session_id"].as_str().unwrap() {
                "device" => Some(json!({"target":"device:mac","binding":{"model":"qwen","provider":"ollama","llm_intelligence":true,"context_limit":4096}})),
                "stale" => Some(json!({"target":"cloud","binding":null})),
                "invalid" => Some(json!({"accepted":true})),
                "draft" => None,
                _ => panic!("invalid session reached router"),
            })
        })), &effects,
    ).unwrap();
    let read = |sid: &str| {
        let path = "/presets";
        let route = kernel
            .routes()
            .match_route(crate::AGENT_RUNTIME_PLUGIN_ID, "GET", path)
            .unwrap();
        (route.handler)(PluginHttpRequest {
            method: "GET".into(),
            plugin_id: crate::AGENT_RUNTIME_PLUGIN_ID.into(),
            relative_path: path.into(),
            full_path: route.info.full_path.clone(),
            path_params: route.path_params,
            query: BTreeMap::from([
                ("view".into(), "model".into()),
                ("session_id".into(), sid.into()),
            ]),
            trace_id: String::new(),
            body: vec![],
            headers: Default::default(),
            principal: PrincipalContext::local_desktop(),
        })
    };
    for (sid, target) in [
        ("device", "device:mac"),
        ("draft", "local"),
        ("stale", "cloud"),
    ] {
        let response = read(sid).await;
        assert_eq!(response.status, 200);
        let body: serde_json::Value = serde_json::from_slice(response.body_bytes()).unwrap();
        assert_eq!(body["target"], target);
        if sid == "device" {
            assert_eq!(body["binding"]["model"], "qwen");
        }
        if sid == "stale" {
            assert_eq!(body["binding"], serde_json::Value::Null);
        }
    }
    assert_eq!(read("invalid").await.status, 503);
    assert_eq!(read("").await.status, 400);
    assert!(model.headers.lock().unwrap().is_empty());
}
