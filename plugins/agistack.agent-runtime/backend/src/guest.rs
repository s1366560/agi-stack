//! Independently delivered session control. The guest selects operations and
//! decides command admission, catalog visibility and recovery from bounded
//! evidence. The host verifies identities and persists the resulting receipts.
use agistack_agent_runtime_contracts::operations::operation;
use agistack_plugin_sdk::{
    agistack_plugin, AgiStackPlugin, EventEnvelope, GuestHostApi, PluginError, PluginHttpRequest,
    PluginHttpResponse, PluginManifestV2,
};
use serde_json::Value;

const PORT: &str = "host.harness";

#[agistack_plugin(AgentRuntimeGuestFactory)]
#[derive(Default)]
pub struct AgentRuntimeGuest;

#[agistack_plugin_sdk::async_trait(?Send)]
impl AgiStackPlugin for AgentRuntimeGuest {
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
        if env.source_plugin == "host"
            && matches!(
                env.topic.as_str(),
                "agent.command"
                    | "agent.permission"
                    | "agent.presets"
                    | "agent.recover"
                    | "agent.starter_markers"
                    | "agent.starters"
                    | "agent.schedule_title"
            )
        {
            return crate::policy::dispatch(&env.topic, env.payload)
                .ok_or_else(|| PluginError::new("INVALID_OPERATION", "invalid session evidence"));
        }
        match operation("EVENT", &env.topic) {
            Some(op) => host.resource_event(PORT, op).await.map_err(|err| {
                if op == "session.authorize" && err.message.contains("not found") {
                    PluginError::new("not_found", "not found")
                } else {
                    err
                }
            }),
            None if matches!(
                env.topic.as_str(),
                "llm.model.rebound"
                    | "sandbox.config.updated"
                    | "workspace.switched"
                    | "workspace.reload"
                    | "host.plugin.activated"
                    | "host.plugin.deactivated"
            ) =>
            {
                Ok(Value::Null)
            }
            None => Err(PluginError::new(
                "INVALID_OPERATION",
                "unknown session command",
            )),
        }
    }

    async fn handle_route(
        &self,
        req: PluginHttpRequest,
        host: &GuestHostApi,
    ) -> Result<PluginHttpResponse, PluginError> {
        let Some(op) = crate::policy::route(&req.method, &req.relative_path, &req.path_params)
        else {
            return Ok(PluginHttpResponse::not_found());
        };
        host.resource_route(PORT, op).await
    }
}
