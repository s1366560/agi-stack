use super::*;

struct LegacyRouter037(LlmRouterPlugin);

#[async_trait]
impl ZeroPrivilegePlugin for LegacyRouter037 {
    fn manifest(&self) -> PluginManifestV2 {
        let mut m = self.0.manifest();
        m.version = "0.3.7".into();
        m.permissions.required.retain(|cap| {
            cap != "event:publish:llm.realtime.rebound" && cap != "route:register:/realtime"
        });
        m.events
            .publishes
            .retain(|ev| ev.topic != TOPIC_LLM_REALTIME_REBOUND);
        m.routes.retain(|r| r.path != "/realtime");
        m
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        self.0.activate(host).await
    }
}

#[tokio::test]
async fn legacy_037_activates_chat_without_realtime() {
    let h = TestHarness::new("desktop").await;
    // A rollback can leave a valid selection in storage from a newer package.
    h.secrets.seed(
        "default",
        LLM_PLUGIN_ID,
        "provider.google.api_key",
        "fixture",
    );
    let (status, _) = h
        .call(
            "POST",
            "/realtime",
            Some(json!({ "provider": "gemini", "model": "gemini-live-rollback" })),
        )
        .await;
    assert_eq!(status, 200);
    assert!(h.kernel.active_realtime_model_metadata().is_some());
    h.kernel.unload_plugin(LLM_PLUGIN_ID, false).await.unwrap();
    h.rebound_events.lock().unwrap().clear();

    let legacy = LegacyRouter037(LlmRouterPlugin::new(
        Arc::new(ModelsDevRegistry::builtin_only()),
        None,
        "local".into(),
        "echo".into(),
        String::new(),
    ));
    h.kernel
        .mount_plugin(
            Arc::new(legacy),
            Some(json!({ "auto_sync_catalog": false })),
            None,
        )
        .await
        .unwrap();
    let (status, body) = h.call("GET", "/status", None).await;
    assert_eq!(status, 200);
    assert_eq!(body["provider"], "local");
    assert_offline_chat(&h).await;
    assert!(h.kernel.active_realtime_model_metadata().is_none());
    assert!(h.rebound_events.lock().unwrap().is_empty());
    for method in ["GET", "POST"] {
        assert!(h
            .kernel
            .routes()
            .match_route(LLM_PLUGIN_ID, method, "/realtime")
            .is_none());
    }
    for cap in [
        "route:register:/realtime",
        "event:publish:llm.realtime.rebound",
    ] {
        assert!(h
            .kernel
            .permissions()
            .check_plugin_capability(LLM_PLUGIN_ID, "default", cap)
            .is_err());
    }

    // Reinstalling a compatible package should still recover the saved selection.
    h.kernel.unload_plugin(LLM_PLUGIN_ID, false).await.unwrap();
    h.mount_llm_router().await;
    assert_offline_chat(&h).await;
    assert_eq!(h.call("GET", "/realtime", None).await.0, 200);
    assert_eq!(
        h.kernel.active_realtime_model_metadata().unwrap().model,
        "gemini-live-rollback"
    );
}

async fn assert_offline_chat(h: &TestHarness) {
    use agistack_core::{ContentBlock, DerivedModelMessage, DerivedRole, EpochHeader};
    let (_, handle) = h.kernel.active_model_handle::<BoundModelHandle>().unwrap();
    let response = handle
        .0
        .generate_step(
            &EpochHeader {
                provider: "local".into(),
                model: "echo".into(),
                reasoning_effort: None,
                max_tokens: None,
                tool_names: vec![],
            },
            &[DerivedModelMessage {
                seq: 1,
                role: DerivedRole::User,
                content: vec![ContentBlock::Text {
                    text: "upgrade chat".into(),
                }],
                tool_calls: vec![],
                call_id: None,
                is_error: false,
            }],
        )
        .await
        .unwrap();
    assert!(
        matches!(response.content.as_slice(),[ContentBlock::Text{text}] if text.contains("upgrade chat"))
    );
}
