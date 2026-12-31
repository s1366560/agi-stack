use agistack_plugin_sdk::{
    agistack_plugin, AgiStackPlugin, EventEnvelope, GuestHostApi, PluginError, PluginHttpRequest,
    PluginHttpResponse, PluginManifestV2,
};
use serde_json::{json, Value};

const PORT: &str = "host.tool_runtime";

#[agistack_plugin(WorkspaceToolsGuestFactory)]
#[derive(Default)]
pub struct WorkspaceToolsGuest;

#[agistack_plugin_sdk::async_trait(?Send)]
impl AgiStackPlugin for WorkspaceToolsGuest {
    fn manifest() -> PluginManifestV2 {
        Self::build_manifest()
    }

    async fn activate(&mut self, _: &GuestHostApi) -> Result<(), PluginError> {
        Ok(())
    }

    async fn handle_event(
        &self,
        env: EventEnvelope,
        host: &GuestHostApi,
    ) -> Result<Value, PluginError> {
        // Workspace reconciliation is attached to the same host resource
        // lease. Notifications must not cause additional tool invocations.
        if matches!(
            env.topic.as_str(),
            "workspace.switched"
                | "workspace.reload"
                | "host.plugin.activated"
                | "host.plugin.deactivated"
        ) {
            return Ok(Value::Null);
        }
        let request = crate::policy::decision(&env.topic, &env.payload).ok_or_else(|| {
            PluginError::new("INVALID_OPERATION", "invalid workspace tool request")
        })?;
        let value = host.events_request(PORT, request).await?;
        if env.topic != "tools.catalog" {
            return Ok(value);
        }
        let mut payload = env.payload;
        let mut tools = payload["tools"].as_array().cloned().unwrap_or_default();
        let approved = value.as_array().ok_or_else(|| {
            PluginError::new("INVALID_CATALOG", "invalid workspace catalog response")
        })?;
        tools.extend_from_slice(approved);
        payload["tools"] = Value::Array(tools);
        Ok(json!({"payload":payload}))
    }

    async fn handle_route(
        &self,
        req: PluginHttpRequest,
        host: &GuestHostApi,
    ) -> Result<PluginHttpResponse, PluginError> {
        if req.method != "GET" || req.relative_path != "/status" {
            return Ok(PluginHttpResponse::not_found());
        }
        let state = host.events_request(PORT, json!({})).await?;
        let body = json!({
            "tools": state["tools"],
            "sandbox_backend": state["sandbox_backend"],
            "sandbox_mode": state["sandbox_mode"],
            "docker_image": state["docker_image"],
            "enforced_backend": state["enforced_backend"],
            "docker_hardening": state["docker_hardening"],
            "os_confinement_available": state["os_confinement_available"],
            "docker_available": state["docker_available"],
        });
        Ok(PluginHttpResponse {
            status: 200,
            headers: [
                ("content-type".into(), "application/json".into()),
                ("cache-control".into(), "no-store".into()),
            ]
            .into(),
            body: body.to_string().into_bytes(),
        })
    }
}
