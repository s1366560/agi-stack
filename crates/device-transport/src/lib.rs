//! Authenticated device transport, per-owner cloud connections and durable delivery.
//! A legacy HTTP continuation is available only in explicit compatibility builds.
pub const CLOUD_EDGE_PLUGIN_ID: &str = "agistack.cloud-edge";

mod binding_store;
mod cloud_client;
mod cloud_ws_bridge;
mod device_registry;
mod execution_model;
#[cfg(any(feature = "legacy", test))]
mod plugin;
mod relay;
#[cfg(any(feature = "legacy", test))]
mod routes;
mod task_dispatcher;
mod tunnel_client;
mod tunnel_server;

#[cfg(any(feature = "legacy", test))]
pub fn manifest() -> agistack_plugin_sdk::PluginManifestV2 {
    serde_json::from_str(include_str!("legacy/manifest-v03.json")).expect("frozen v2 edge contract")
}

#[cfg(any(feature = "legacy", test))]
pub use plugin::{legacy_service_manifest, CloudEdgeFactory, CloudEdgePlugin};
pub use relay::{DeviceTunnelRelayPort, RelayedTunnelFrame};
mod port;
pub use port::register;
