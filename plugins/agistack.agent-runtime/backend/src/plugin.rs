//! Optional compatibility adapter for signed v2 session providers.
use agistack_dev_workspace_contracts::WorkspaceAccess;
use agistack_harness::HarnessRuntime;
pub use agistack_harness_resources::{
    collect_lagged_wire_projections, record_recent_wire_session,
    HarnessResources as AgentRuntimePlugin, RECENT_WIRE_SESSIONS_CAP,
};
use agistack_plugin_sdk::native::{PluginFactory, PluginManifestV2, ZeroPrivilegePlugin};
use std::sync::Arc;

// All generations of this factory share the runtime's operation reservations,
// recovery fence and sole broadcast receiver. Per-package policy stays scoped.
pub struct AgentRuntimeFactory(AgentRuntimePlugin);

impl AgentRuntimeFactory {
    pub fn new(
        harness: Arc<HarnessRuntime>,
        initial_permission_preset: String,
        workspace: Arc<dyn WorkspaceAccess>,
    ) -> Self {
        Self(AgentRuntimePlugin::new(
            harness,
            initial_permission_preset,
            workspace,
        ))
    }
}

pub fn legacy_service_manifest(profile: &str, base_version: &str) -> Option<PluginManifestV2> {
    let mut contract = crate::legacy_agent_manifest();
    contract.version = base_version.into();
    contract.permissions.required.retain(|s| {
        !matches!(
            s.as_str(),
            "event:request:cua.permission.check"
                | "event:request:cua.permission.review"
                | "event:request:opensky.sharing.check"
        )
    });
    if matches!(base_version, "0.4.0" | "0.4.1") {
        return Some(contract);
    }
    contract
        .events
        .handles
        .retain(|e| e.topic != "agent.command.suggest_schedule_title");
    contract
        .permissions
        .required
        .retain(|grant| grant != "event:handle:agent.command.suggest_schedule_title");
    // Earlier guests never had the follow-up or starter routes or an explicit-default
    // policy marker. Compare the original surface and grant only those rights.
    contract.permissions.required.retain(|cap| {
        cap != "route:register:/sessions/{id}/follow-up" && cap != "route:register:/starters"
    });
    contract
        .routes
        .retain(|route| route.path != "/sessions/{id}/follow-up" && route.path != "/starters");
    if let Some(schema) = contract.settings.schema.as_mut() {
        schema["properties"]["preset"]
            .as_object_mut()?
            .remove("x-preserve-explicit");
    }
    if matches!(
        base_version,
        "0.3.6"
            | "0.3.7"
            | "0.3.8"
            | "0.3.9"
            | "0.3.10"
            | "0.3.11"
            | "0.3.12"
            | "0.3.13"
            | "0.3.14"
    ) {
        return Some(contract);
    }
    contract.runtime.parallel = matches!(
        base_version,
        "0.3.0" | "0.3.1" | "0.3.2" | "0.3.3" | "0.3.4" | "0.3.5"
    );
    match (profile, base_version) {
        ("desktop", "0.2.1" | "0.2.2" | "0.2.3" | "0.2.4" | "0.2.5") => {
            // These historical builds predate remote execution. Their
            // authority must not follow future changes to the live router.
            contract.permissions.required.retain(|cap| {
                !matches!(
                    cap.as_str(),
                    "event:request:agent.execution.dispatch"
                        | "event:request:agent.execution.control"
                )
            });
        }
        (_, "0.2.6" | "0.2.7" | "0.3.0" | "0.3.1" | "0.3.2" | "0.3.3" | "0.3.4" | "0.3.5") => {}
        _ => return None,
    }
    Some(contract)
}

impl PluginFactory for AgentRuntimeFactory {
    fn guest_contract(&self) -> PluginManifestV2 {
        crate::legacy_agent_manifest()
    }
    fn manifest(&self) -> PluginManifestV2 {
        self.0.manifest()
    }
    fn legacy_guest_contract(&self, profile: &str, base_version: &str) -> Option<PluginManifestV2> {
        legacy_service_manifest(profile, base_version)
    }
    fn build(&self) -> Arc<dyn ZeroPrivilegePlugin> {
        Arc::new(self.0.clone())
    }
}
