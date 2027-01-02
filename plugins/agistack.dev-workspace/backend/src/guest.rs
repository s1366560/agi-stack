use agistack_plugin_sdk::{
    agistack_plugin, AgiStackPlugin, EventEnvelope, GuestHostApi, PluginError, PluginHttpRequest,
    PluginHttpResponse, PluginManifestV2,
};
use serde_json::{json, Value};

#[agistack_plugin(DevWorkspaceGuestFactory)]
#[derive(Default)]
pub struct DevWorkspaceGuest;

fn response(status: u16, value: &Value) -> PluginHttpResponse {
    PluginHttpResponse {
        status,
        headers: [("content-type".into(), "application/json".into())].into(),
        body: value.to_string().into_bytes(),
    }
}

#[agistack_plugin_sdk::async_trait(?Send)]
impl AgiStackPlugin for DevWorkspaceGuest {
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
        let op = match crate::plan::route(&req, |op, input| {
            std::future::ready(crate::policy::dispatch(op, input))
        })
        .await
        {
            Ok(op) => op,
            Err((code, message)) => return Ok(response(code, &json!({"error":message}))),
        };
        let result = host.events_request("host.mounts", json!(op)).await?;
        let status = result["status"]
            .as_u64()
            .and_then(|s| u16::try_from(s).ok())
            .unwrap_or(503);
        Ok(response(status, &result["value"]))
    }

    async fn handle_event(
        &self,
        env: EventEnvelope,
        host: &GuestHostApi,
    ) -> Result<Value, PluginError> {
        let op = crate::plan::event(&env.topic)
            .ok_or_else(|| PluginError::new("INVALID_OPERATION", "invalid workspace event"))?;
        host.events_request("host.mounts", json!(op)).await
    }
}
