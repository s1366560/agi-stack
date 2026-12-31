//! Native bindings are optional for manifest readers and package verification.
pub use agistack_agent_runtime_contracts::AGENT_RUNTIME_PLUGIN_ID;

#[cfg(feature = "in-host")]
pub use agistack_harness_resources::legacy_agent_manifest;

pub fn manifest() -> agistack_plugin_sdk::PluginManifestV2 {
    agistack_plugin_sdk::plugin_manifest!()
}

#[cfg(feature = "in-host")]
mod plugin;
#[cfg(any(feature = "in-host", target_arch = "wasm32", test))]
mod policy;
#[cfg(feature = "in-host")]
pub use plugin::{
    collect_lagged_wire_projections, legacy_service_manifest, record_recent_wire_session,
    AgentRuntimeFactory, AgentRuntimePlugin, RECENT_WIRE_SESSIONS_CAP,
};

#[cfg(all(target_arch = "wasm32", not(feature = "in-host")))]
mod guest;

#[test]
fn manifest_is_readable_before_host_assembly() {
    let manifest = manifest();
    assert_eq!(manifest.id, AGENT_RUNTIME_PLUGIN_ID);
    assert!(manifest.settings.defaults["preset"].is_string());
}

#[test]
fn standalone_session_operations_cover_the_whole_public_contract() {
    use agistack_agent_runtime_contracts::operations::operation;
    let m = manifest();
    m.validate().unwrap();
    assert_eq!(m.schema_version, "3.0");
    assert!(m
        .permissions
        .required
        .iter()
        .any(|p| p == "event:request:host.harness"));
    assert!(!m
        .permissions
        .required
        .iter()
        .any(|p| p.starts_with("event:request:host.service.")));
    for route in m.routes {
        assert!(
            operation(&route.method, &route.path).is_some(),
            "{}",
            route.path
        );
    }
    for event in m.events.handles {
        assert!(
            operation("EVENT", &event.topic).is_some(),
            "{}",
            event.topic
        );
    }
}
