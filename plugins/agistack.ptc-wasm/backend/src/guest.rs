//! The package owns discovery, validation, script inputs and result presentation.
//! An invocation runs in two pure steps around an asynchronous host sandbox.
use agistack_plugin_sdk::{
    agistack_plugin, async_trait, AgiStackPlugin, EventEnvelope, GuestHostApi, PluginError,
    PluginHttpRequest, PluginHttpResponse, PluginManifestV2,
};
use serde_json::Value;

#[agistack_plugin(PtcWasmGuestFactory)]
#[derive(Default)]
pub struct PtcWasmGuest;

agistack_plugin_sdk::export_script_tool!(crate::policy::prepare, crate::policy::finish);

#[async_trait(?Send)]
impl AgiStackPlugin for PtcWasmGuest {
    fn manifest() -> PluginManifestV2 {
        Self::build_manifest()
    }

    async fn activate(&mut self, _: &GuestHostApi) -> Result<(), PluginError> {
        Ok(())
    }

    async fn handle_route(
        &self,
        req: PluginHttpRequest,
        _: &GuestHostApi,
    ) -> Result<PluginHttpResponse, PluginError> {
        if req.method == "GET" && req.relative_path.trim_end_matches('/') == "/status" {
            return Ok(PluginHttpResponse {
                status: 200,
                headers: [("content-type".into(), "application/json".into())].into(),
                body: br#"{"ready":true,"engine":"wasmtime+quickjs-ng"}"#.to_vec(),
            });
        }
        Ok(PluginHttpResponse::not_found())
    }

    async fn handle_event(
        &self,
        env: EventEnvelope,
        _: &GuestHostApi,
    ) -> Result<Value, PluginError> {
        match env.topic.as_str() {
            "tools.catalog" => Ok(crate::policy::catalog(env.payload)),
            _ => Err(PluginError::not_implemented(&env.topic)),
        }
    }
}
