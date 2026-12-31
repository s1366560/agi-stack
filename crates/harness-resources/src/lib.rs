//! Request-bound journal, model and session handles. The guest chooses a
//! semantic operation. This crate retains authorization, CAS and wire custody.
pub use agistack_agent_runtime_contracts::{operations::operation, AGENT_RUNTIME_PLUGIN_ID};

#[cfg(any(feature = "legacy-services", test))]
pub fn legacy_agent_manifest() -> agistack_plugin_sdk::PluginManifestV2 {
    agistack_plugin_sdk::decode_manifest(include_str!("legacy_agent.json"))
}

#[cfg(any(feature = "legacy-services", test))]
mod legacy_policy;

mod plugin;
pub use plugin::{
    collect_lagged_wire_projections, record_recent_wire_session, HarnessResources,
    RECENT_WIRE_SESSIONS_CAP,
};
