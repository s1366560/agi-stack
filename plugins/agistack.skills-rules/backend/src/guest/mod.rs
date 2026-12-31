//! Standalone in-process Wasm guest for `agistack.skills-rules`.
//!
//! Zero `host.service.skills-rules` coupling: all workspace filesystem reads,
//! atomic CAS writes, directory watcher diffs, plugin `[assets]` mounts,
//! ephemeral runtime skills, and brokered dynamic providers execute strictly
//! through the fail-closed Host ports `host.workspace_fs` and `host.plugin_assets`.
mod detail;
mod events;
mod ports;
mod routes;
mod rules;
mod scanner;

use agistack_plugin_sdk::{
    agistack_plugin, async_trait, AgiStackPlugin, EventEnvelope, GuestHostApi, PluginError,
    PluginHttpRequest, PluginHttpResponse, PluginManifestV2,
};
use serde_json::Value;

#[agistack_plugin(SkillsRulesGuestFactory)]
#[derive(Default)]
pub struct SkillsRulesGuest;

#[async_trait(?Send)]
impl AgiStackPlugin for SkillsRulesGuest {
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
