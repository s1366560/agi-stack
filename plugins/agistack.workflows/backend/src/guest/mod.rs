//! Standalone dual-slot in-process Wasm entrypoint for `agistack.workflows`.
//! Owns declarative workflow catalog resolution, signed journal checkpoints,
//! dual-slot pure policy evaluation, and Host-port execution (`host.workspace_fs`,
//! `host.plugin_assets`, `host.task`, `storage:shared_catalog:self`, `storage:journal:self`).
use agistack_plugin_sdk::{
    agistack_plugin, async_trait, AgiStackPlugin, EventEnvelope, GuestHostApi, PluginError,
    PluginHttpRequest, PluginHttpResponse, PluginManifestV2,
};
use serde_json::Value;

mod catalog;
mod checkpoint;
mod engine;
mod events;
mod journal;
mod routes;

#[agistack_plugin(WorkflowsGuestFactory)]
#[derive(Default)]
pub struct WorkflowsGuest;

#[async_trait(?Send)]
impl AgiStackPlugin for WorkflowsGuest {
    fn manifest() -> PluginManifestV2 {
        Self::build_manifest()
    }

    async fn activate(&mut self, _host: &GuestHostApi) -> Result<(), PluginError> {
        Ok(())
    }

    async fn handle_route(
        &self,
        req: PluginHttpRequest,
        host: &GuestHostApi,
    ) -> Result<PluginHttpResponse, PluginError> {
        Ok(routes::handle_route(req, host).await)
    }

    async fn handle_event(
        &self,
        env: EventEnvelope,
        host: &GuestHostApi,
    ) -> Result<Value, PluginError> {
        events::handle_event(env, host).await
    }
}
