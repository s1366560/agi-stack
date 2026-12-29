//! Pluggable durable store for scrubbed (secret-free) MCP server configurations.
//!
//! In Cloud PostgreSQL deployments, `agistack.mcp` persists its secret-free
//! server list into shared `plugin_scoped_kv` (`("default", "agistack.mcp", "mcp_servers_v1")`)
//! instead of Pod-local `mcp_servers.json` so all Cloud replicas observe identical
//! registrations while secrets remain strictly in the shared encrypted vault.

use async_trait::async_trait;

use crate::protocol::McpError;
use crate::secret_store::{DiskMcpServerConfig, PersistedMcpServerConfig};

/// Durable store for secret-free MCP server configuration entries.
#[async_trait]
pub trait McpConfigStore: Send + Sync {
    async fn load_entries(&self) -> Result<Option<Vec<DiskMcpServerConfig>>, McpError>;
    async fn save_entries(&self, entries: &[PersistedMcpServerConfig]) -> Result<(), McpError>;
}

/// Decode a JSON value persisted in a KV store into disk-format MCP server entries.
pub fn decode_config_store_value(
    value: serde_json::Value,
) -> Result<Vec<DiskMcpServerConfig>, McpError> {
    Ok(serde_json::from_value(value)?)
}

/// Encode scrubbed MCP server entries into a JSON value suitable for KV storage.
pub fn encode_config_store_value(
    entries: &[PersistedMcpServerConfig],
) -> Result<serde_json::Value, McpError> {
    Ok(serde_json::to_value(entries)?)
}
