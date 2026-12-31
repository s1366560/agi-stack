//! The native adapter enforces grants and owns network credentials. Model
//! policy sees neither caller secrets nor a host transport handle.
use agistack_plugin_sdk::{
    agistack_plugin, async_trait, AgiStackPlugin, EventEnvelope, GuestHostApi, PluginError,
    PluginManifestV2,
};
use serde_json::Value;

#[agistack_plugin(LlmRouterGuestFactory)]
#[derive(Default)]
pub struct LlmRouterGuest;

use agistack_plugin_sdk::{PluginHttpRequest, PluginHttpResponse};
const PORT: &str = "host.model_provider";

#[async_trait(?Send)]
impl AgiStackPlugin for LlmRouterGuest {
    fn manifest() -> PluginManifestV2 {
        Self::build_manifest()
    }
    async fn activate(&mut self, _: &GuestHostApi) -> Result<(), PluginError> {
        Ok(())
    }

    async fn handle_route(
        &self,
        req: PluginHttpRequest,
        host: &GuestHostApi,
    ) -> Result<PluginHttpResponse, PluginError> {
        let parts = req
            .relative_path
            .trim_matches('/')
            .split('/')
            .collect::<Vec<_>>();
        let op = match (req.method.as_str(), parts.as_slice()) {
            ("GET", ["status"]) => "read_binding",
            ("POST", ["test"]) => "probe_endpoint",
            ("GET", ["catalog"]) => "providers",
            ("GET", ["catalog", "providers", _]) => "provider_metadata",
            ("GET", ["catalog", "models"]) => "models",
            ("POST", ["catalog", "refresh"]) => "sync_registry",
            ("POST", ["configure"]) => "bind_model",
            ("GET", ["realtime"]) => "read_realtime",
            ("POST", ["realtime"]) => "bind_realtime",
            ("DELETE", ["providers", _, "key"]) => "remove_key",
            _ => return Ok(PluginHttpResponse::not_found()),
        };

        let mut response = host.resource_route(PORT, op).await?;
        if op == "providers" && response.status == 200 {
            let mut data: Value = serde_json::from_slice(&response.body).map_err(|_| {
                PluginError::new("invalid_catalog", "provider metadata unavailable")
            })?;
            let filter = |k: &str| req.query.get(k).is_some_and(|s| s == "true");
            super::protocol::order_providers(
                &mut data,
                filter("configured_only"),
                filter("supported_only"),
            );
            response.body = data.to_string().into_bytes();
        }
        Ok(response)
    }
    async fn handle_event(
        &self,
        envelope: EventEnvelope,
        host: &GuestHostApi,
    ) -> Result<Value, PluginError> {
        match envelope.topic.as_str() {
            "llm.bot.generate" => host.resource_event(PORT, "generate").await,
            "llm.bot.models" => host.resource_event(PORT, "model_options").await,
            _ => super::protocol::process(&envelope.topic, envelope.payload)
                .map_err(|reason| PluginError::new("invalid_protocol", reason)),
        }
    }
}
