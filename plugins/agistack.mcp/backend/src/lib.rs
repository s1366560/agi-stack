//! agistack.mcp plugin.

pub fn manifest() -> agistack_plugin_sdk::PluginManifestV2 {
    agistack_plugin_sdk::plugin_manifest!()
}

#[cfg(feature = "in-host")]
pub use agistack_mcp_connections::{
    build_execd_mcp_config, decode_config_store_value, encode_config_store_value,
    legacy_service_manifest, manifest as legacy_manifest, resolve_local_execd_binary,
    DiskMcpServerConfig, ExecdMountSpec, ExecdTransportMode, McpClientFactory, McpClientPlugin,
    McpConfigStore, McpError, PersistedMcpServerConfig, MCP_PLUGIN_ID,
};

#[cfg(all(target_arch = "wasm32", not(feature = "in-host")))]
mod guest;

#[cfg(any(test, all(target_arch = "wasm32", not(feature = "in-host"))))]
mod policy;
