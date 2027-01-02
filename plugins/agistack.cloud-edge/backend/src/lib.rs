//! Zero-privilege `agistack.cloud-edge` plugin.
//!
//! Delivers end-cloud fusion:
//! 1. Client Local vs. Cloud/Device execution target routing (`agent.execution.*` bail hooks)
//! 2. Cloud-to-Client task dispatch over authenticated reverse WebSocket tunnel + Agent-First tools
//! 3. Tenant- and user-scoped logged-in device registry with live presence

pub const CLOUD_EDGE_PLUGIN_ID: &str = "agistack.cloud-edge";

pub fn manifest() -> agistack_plugin_sdk::PluginManifestV2 {
    agistack_plugin_sdk::plugin_manifest!()
}

#[cfg(feature = "in-host")]
pub use agistack_device_transport::{
    legacy_service_manifest, manifest as legacy_manifest, CloudEdgeFactory, CloudEdgePlugin,
    DeviceTunnelRelayPort, RelayedTunnelFrame,
};

#[cfg(any(test, target_arch = "wasm32"))]
mod guest;

#[test]
fn manifest_matches_package_directory() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    assert_eq!(
        dir.parent().unwrap().file_name().unwrap(),
        manifest().id.as_str()
    );
}
