//! Connection pools, trusted device leases and operator credentials.
//! V2 route registration is built only for the migration distribution.
#[cfg(feature = "legacy")]
pub fn manifest() -> agistack_plugin_sdk::PluginManifestV2 {
    agistack_plugin_sdk::decode_manifest(include_str!("legacy.json"))
}
mod plugin;
pub use plugin::*;

mod bot;

mod execd_transport;
pub use agistack_mcp::{
    decode_config_store_value, encode_config_store_value, DiskMcpServerConfig, McpConfigStore,
    McpError, PersistedMcpServerConfig,
};
pub use execd_transport::{
    build_execd_mcp_config, resolve_local_execd_binary, ExecdMountSpec, ExecdTransportMode,
};
