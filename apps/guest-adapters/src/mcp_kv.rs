//! Bridges [`agistack_runtime::ScopedStoragePort`] into [`agistack_mcp_plugin::McpConfigStore`]
//! so Cloud PostgreSQL deployments persist secret-free MCP server lists in shared
//! `plugin_scoped_kv` (`("default", "agistack.mcp", "mcp_servers_v1")`).

use std::sync::Arc;

use agistack_mcp_plugin::{
    decode_config_store_value, encode_config_store_value, DiskMcpServerConfig, McpConfigStore,
    McpError, PersistedMcpServerConfig, MCP_PLUGIN_ID,
};
use agistack_runtime::ScopedStoragePort;
use async_trait::async_trait;

const MCP_KV_TENANT_ID: &str = "default";
const MCP_KV_KEY: &str = "mcp_servers_v1";

pub(crate) struct ScopedStorageMcpConfigStore {
    pub(crate) storage: Arc<dyn ScopedStoragePort>,
}

#[async_trait]
impl McpConfigStore for ScopedStorageMcpConfigStore {
    async fn load_entries(&self) -> Result<Option<Vec<DiskMcpServerConfig>>, McpError> {
        let raw = self
            .storage
            .get_value(MCP_KV_TENANT_ID, MCP_PLUGIN_ID, MCP_KV_KEY)
            .await
            .map_err(|e| McpError::SecretStore(e.to_string()))?;
        raw.map(decode_config_store_value).transpose()
    }

    async fn save_entries(&self, entries: &[PersistedMcpServerConfig]) -> Result<(), McpError> {
        let val = encode_config_store_value(entries)?;
        self.storage
            .set_value(MCP_KV_TENANT_ID, MCP_PLUGIN_ID, MCP_KV_KEY, val)
            .await
            .map_err(|e| McpError::SecretStore(e.to_string()))
    }
}
