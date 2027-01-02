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
    agistack_bot_bridge::legacy_bridge_contract(legacy_bridge_manifest(), true, version)
}

#[cfg(any(test, all(target_arch = "wasm32", not(feature = "in-host"))))]
mod guest;

#[cfg(any(feature = "in-host", target_arch = "wasm32", test))]
mod policy;

#[cfg(all(test, feature = "in-host"))]
mod upgrade_tests;

#[test]
fn manifest_matches_package_directory() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    assert_eq!(
        dir.parent().unwrap().file_name().unwrap(),
        manifest().id.as_str()
    );
}

#[test]
fn standalone_manifest_binds_only_the_duplex_port_and_a_private_continuation() {
    let package = manifest();
    assert_eq!(package.schema_version, "3.0");
    assert!(package.runtime.is_process());
    package.validate().unwrap();
    assert_eq!(
        package.delivery.unwrap().provides["capability:bot.acp.v1"],
        1
    );
    let grants = package.permissions.required;
    assert!(grants
        .iter()
        .any(|p| p == "event:request:host.sandbox_duplex"));
    assert!(grants
        .iter()
        .any(|p| p == "event:request:bot.acp.channel.v1"));
    assert!(!grants
        .iter()
        .any(|p| p.starts_with("event:request:host.service.")));
}
