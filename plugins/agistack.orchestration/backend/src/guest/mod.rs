//! Standalone Schema 2.2 `execution = "process"` v2 Wasm guest for
//! `agistack.orchestration`.
//!
//! Zero `host.service.orchestration` coupling: all schedule state, delivery
//! receipts, durable timers, goals, and bounded jobs run strictly over
//! `GuestHostApi` (`storage:journal:self`, `timer:self`, `storage:kv:self`,
//! and `agistack.agent-runtime` EventBus commands).
mod events;
mod goals_jobs;
mod planning;
mod routes;
mod state;
mod timer;

use agistack_plugin_sdk::{
    agistack_plugin, async_trait, AgiStackPlugin, EventEnvelope, GuestHostApi, PluginError,
    PluginHttpRequest, PluginHttpResponse, PluginManifestV2,
};
use serde_json::Value;

#[agistack_plugin(OrchestrationGuestFactory)]
#[derive(Default)]
pub struct OrchestrationGuest;

#[async_trait(?Send)]
impl AgiStackPlugin for OrchestrationGuest {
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
