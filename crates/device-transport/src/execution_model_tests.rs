use super::*;
use agistack_runtime::{EventEnvelope, HostKernel, PluginHttpRequest, PrincipalContext};

#[tokio::test]
async fn model_probe_never_dispatches_or_falls_back_to_the_origin_when_unbound() {
    let kernel = HostKernel::new("desktop");
    kernel
        .mount_plugin(CloudEdgeFactory::new("desktop").build(), None, None)
        .await
        .unwrap();
    let actor = PrincipalContext::local_desktop();
    let probe = |sid: &str| {
        EventEnvelope::new(
            TOPIC_AGENT_EXECUTION_DISPATCH,
            "agistack.agent-runtime",
            &actor,
            json!({"session_id":sid,"tenant_id":actor.tenant_id,"query_only":true,"view":"model"}),
        )
    };
    assert!(kernel
        .events()
        .request_bail(probe("active"))
        .await
        .unwrap()
        .is_none());
    for (target, label) in [
        (json!({"mode":"cloud"}), "cloud"),
        (json!({"mode":"device","device_id":"dev-7"}), "device:dev-7"),
    ] {
        let path = "/sessions/active/target";
        let route = kernel
            .routes()
            .match_route(crate::CLOUD_EDGE_PLUGIN_ID, "PUT", path)
            .unwrap();
        let req = PluginHttpRequest {
            method: "PUT".into(),
            plugin_id: crate::CLOUD_EDGE_PLUGIN_ID.into(),
            relative_path: path.into(),
            full_path: path.into(),
            query: Default::default(),
            headers: Default::default(),
            body: serde_json::to_vec(&target).unwrap(),
            path_params: route.path_params,
            principal: actor.clone(),
            trace_id: String::new(),
        };
        assert_eq!((route.handler)(req).await.status, 200);
        assert_eq!(
            kernel.events().request_bail(probe("active")).await.unwrap(),
            Some(json!({"target":label,"binding":null}))
        );
        assert!(kernel
            .events()
            .request_bail(probe("other"))
            .await
            .unwrap()
            .is_none());
    }
}
