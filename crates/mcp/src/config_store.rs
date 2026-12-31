//! Pluggable durable store for scrubbed (secret-free) MCP server configurations.
//!
//! In Cloud PostgreSQL deployments, `agistack.mcp` persists its secret-free
//! server list into shared `plugin_scoped_kv` (`("default", "agistack.mcp", "mcp_servers_v1")`)
//! instead of Pod-local `mcp_servers.json` so all Cloud replicas observe identical
//! registrations while secrets remain strictly in the shared encrypted vault.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::protocol::McpError;
use crate::secret_store::{DiskMcpServerConfig, PersistedMcpServerConfig};

/// Versioned snapshot of MCP server configurations persisted in a shared config store.
///
/// Legacy unversioned JSON arrays are decoded with `revision == 0`; every CAS write
/// stores a non-zero monotonically advancing revision (`>= 1`).
#[derive(Debug, Clone, Default)]
pub struct McpConfigSnapshot {
    pub revision: u32,
    pub entries: Vec<DiskMcpServerConfig>,
}

/// Outcome of an optimistic compare-and-swap against a shared [`McpConfigStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpConfigCasOutcome {
    Committed,
    Conflict { current_revision: u32 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VersionedConfigStorePayload<T> {
    revision: u32,
    entries: Vec<T>,
}

/// Durable store for secret-free MCP server configuration entries with optimistic CAS.
#[async_trait]
pub trait McpConfigStore: Send + Sync {
    async fn load_entries(&self) -> Result<Option<Vec<DiskMcpServerConfig>>, McpError> {
        Ok(self.load_snapshot().await?.map(|s| s.entries))
    }

    async fn load_snapshot(&self) -> Result<Option<McpConfigSnapshot>, McpError>;

    async fn compare_and_swap_entries(
        &self,
        expected_revision: u32,
        next_revision: u32,
        entries: &[PersistedMcpServerConfig],
    ) -> Result<McpConfigCasOutcome, McpError>;
}

/// Decode a JSON value persisted in a KV store into a versioned [`McpConfigSnapshot`].
///
/// Supports both the current `{ "revision": u32, "entries": [...] }` envelope and legacy
/// bare JSON arrays `[...]` (which are decoded with `revision == 0`).
pub fn decode_config_store_snapshot(
    value: serde_json::Value,
) -> Result<McpConfigSnapshot, McpError> {
    if value.is_array() {
        let entries: Vec<DiskMcpServerConfig> = serde_json::from_value(value)?;
        return Ok(McpConfigSnapshot {
            revision: 0,
            entries,
        });
    }
    let payload: VersionedConfigStorePayload<DiskMcpServerConfig> = serde_json::from_value(value)?;
    Ok(McpConfigSnapshot {
        revision: payload.revision,
        entries: payload.entries,
    })
}

/// Decode a JSON value persisted in a KV store into disk-format MCP server entries.
pub fn decode_config_store_value(
    value: serde_json::Value,
) -> Result<Vec<DiskMcpServerConfig>, McpError> {
    decode_config_store_snapshot(value).map(|s| s.entries)
}

/// Encode scrubbed MCP server entries into a versioned JSON envelope suitable for CAS storage.
pub fn encode_versioned_config_store_value(
    revision: u32,
    entries: &[PersistedMcpServerConfig],
) -> Result<serde_json::Value, McpError> {
    Ok(serde_json::to_value(VersionedConfigStorePayload {
        revision,
        entries: entries.to_vec(),
    })?)
}

/// Encode scrubbed MCP server entries into a legacy bare JSON array.
pub fn encode_config_store_value(
    entries: &[PersistedMcpServerConfig],
) -> Result<serde_json::Value, McpError> {
    Ok(serde_json::to_value(entries)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret_store::PersistedMcpTransportConfig;

    fn sample_persisted(name: &str) -> PersistedMcpServerConfig {
        PersistedMcpServerConfig {
            name: name.to_string(),
            transport: PersistedMcpTransportConfig::StreamableHttp {
                url: format!("https://mcp.example/{name}"),
                bearer_token_secret_key: None,
                header_secret_keys: Default::default(),
                empty_header_keys: Default::default(),
            },
            call_timeout_ms: 30_000,
            enabled: true,
        }
    }

    #[test]
    fn decode_snapshot_accepts_legacy_array_as_revision_zero() {
        let legacy = encode_config_store_value(&[sample_persisted("alpha")]).unwrap();
        assert!(legacy.is_array());
        let snap = decode_config_store_snapshot(legacy.clone()).unwrap();
        assert_eq!(snap.revision, 0);
        assert_eq!(snap.entries.len(), 1);
        assert_eq!(snap.entries[0].name, "alpha");

        let entries = decode_config_store_value(legacy).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "alpha");
    }

    #[test]
    fn versioned_payload_round_trips_revision_and_entries() {
        let encoded = encode_versioned_config_store_value(7, &[sample_persisted("beta")]).unwrap();
        assert_eq!(encoded["revision"], 7);
        let snap = decode_config_store_snapshot(encoded.clone()).unwrap();
        assert_eq!(snap.revision, 7);
        assert_eq!(snap.entries.len(), 1);
        assert_eq!(snap.entries[0].name, "beta");

        let entries = decode_config_store_value(encoded).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "beta");
    }
}
