//! Package metadata is available without loading the native service dependencies.
pub fn manifest() -> agistack_plugin_sdk::PluginManifestV2 {
    agistack_plugin_sdk::plugin_manifest!()
}

#[cfg(any(test, feature = "in-host"))]
pub fn legacy_bridge_manifest() -> agistack_plugin_sdk::PluginManifestV2 {
    agistack_plugin_sdk::decode_manifest(include_str!("legacy_service_v03.json"))
}

#[cfg(feature = "in-host")]
mod plugin;
#[cfg(feature = "in-host")]
pub use plugin::*;

#[cfg(feature = "in-host")]
pub fn legacy_service_manifest(
    _profile: &str,
    version: &str,
) -> Option<agistack_plugin_sdk::PluginManifestV2> {
    agistack_bot_bridge::legacy_bridge_contract(legacy_bridge_manifest(), false, version)
}

#[cfg(any(test, all(target_arch = "wasm32", not(feature = "in-host"))))]
mod guest;
#[cfg(any(test, feature = "in-host", target_arch = "wasm32"))]
mod turn;

#[test]
fn manifest_matches_package_directory() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    assert_eq!(
        dir.parent().unwrap().file_name().unwrap(),
        manifest().id.as_str()
    );
}

#[cfg(any(test, feature = "in-host", target_arch = "wasm32"))]
mod policy;

#[test]
fn guest_declares_a_standalone_v3_protocol() {
    let package = manifest();
    assert_eq!(package.schema_version, "3.0");
    package.validate().unwrap();
    assert!(package.runtime.is_process());
    let contract = package.delivery.unwrap();
    assert_eq!(contract.provides["capability:bot.agent.v1"], 1);
    let delegation = &contract.delegations["bot.agent.v1"];
    assert_eq!(delegation.source, "agistack.bot");
    assert_eq!(delegation.provider, turn::PROVIDER);
    assert_eq!(delegation.topic, turn::SEND);
    assert_eq!(delegation.permission, "agistack.agent-runtime:write");
    assert!(!package
        .permissions
        .required
        .iter()
        .any(|p| p.starts_with("event:request:host.service.")));
    assert!(package
        .permissions
        .required
        .iter()
        .any(|p| p == "event:request:host.task"));
    {
        let old = legacy_bridge_manifest();
        old.validate().unwrap();
        assert_eq!(old.id, package.id);
        assert!(old
            .permissions
            .required
            .iter()
            .any(|p| p == "event:request:host.service.bot-agent-bridge"));
        #[cfg(feature = "in-host")]
        assert!(legacy_service_manifest("desktop", "0.2.2").is_some());
    }
}
