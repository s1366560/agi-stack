//! Transactional PostgreSQL CAS adapter implementing [`agistack_mcp::McpConfigStore`]
//! on top of `plugin_scoped_kv` (`("default", "agistack.mcp", "mcp_servers_v1")`).
//!
//! Uses [`PgScopedStorage::compare_and_swap_revision`] (`pg_advisory_xact_lock` +
//! `SELECT ... FOR UPDATE`) so concurrent Cloud replicas adding, updating, or removing
//! MCP servers never lose each other's changes.

use agistack_mcp::{
    decode_config_store_snapshot, encode_versioned_config_store_value, McpConfigCasOutcome,
    McpConfigSnapshot, McpConfigStore, McpError, PersistedMcpServerConfig,
};
use agistack_storage_pg::{PgKvCasOutcome, PgKvCasRequest, PgScopedStorage};
use async_trait::async_trait;

const MCP_KV_TENANT_ID: &str = "default";
const MCP_KV_PLUGIN_ID: &str = "agistack.mcp";
const MCP_KV_KEY: &str = "mcp_servers_v1";

/// Multi-replica PostgreSQL [`McpConfigStore`] backed by `plugin_scoped_kv` with atomic CAS.
#[derive(Clone)]
pub struct PgMcpConfigStore {
    storage: PgScopedStorage,
}

impl PgMcpConfigStore {
    pub fn new(storage: PgScopedStorage) -> Self {
        Self { storage }
    }
}

#[async_trait]
impl McpConfigStore for PgMcpConfigStore {
    async fn load_snapshot(&self) -> Result<Option<McpConfigSnapshot>, McpError> {
        let raw = self
            .storage
            .load_json(MCP_KV_TENANT_ID, MCP_KV_PLUGIN_ID, MCP_KV_KEY)
            .await
            .map_err(|e| McpError::SecretStore(e.to_string()))?;
        raw.map(decode_config_store_snapshot).transpose()
    }

    async fn compare_and_swap_entries(
        &self,
        expected_revision: u32,
        next_revision: u32,
        entries: &[PersistedMcpServerConfig],
    ) -> Result<McpConfigCasOutcome, McpError> {
        let value_json = encode_versioned_config_store_value(next_revision, entries)?;
        let outcome = self
            .storage
            .compare_and_swap_revision(PgKvCasRequest {
                tenant_id: MCP_KV_TENANT_ID,
                plugin_id: MCP_KV_PLUGIN_ID,
                key: MCP_KV_KEY,
                expected_revision,
                value_json,
                notify_channel: None,
                notify_payload: None,
            })
            .await
            .map_err(|e| McpError::SecretStore(e.to_string()))?;
        Ok(match outcome {
            PgKvCasOutcome::Committed => McpConfigCasOutcome::Committed,
            PgKvCasOutcome::Conflict { current_revision } => {
                McpConfigCasOutcome::Conflict { current_revision }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use agistack_mcp::encode_config_store_value;
    use agistack_mcp::secret_store::PersistedMcpTransportConfig;
    use agistack_runtime::ScopedStoragePort;
    use agistack_storage_pg::PgStore;

    use super::*;

    fn sample_entry(name: &str) -> PersistedMcpServerConfig {
        PersistedMcpServerConfig {
            name: name.to_string(),
            transport: PersistedMcpTransportConfig::StreamableHttp {
                url: format!("https://mcp.example/{name}"),
                bearer_token_secret_key: None,
                header_secret_keys: BTreeMap::new(),
                empty_header_keys: BTreeSet::new(),
            },
            call_timeout_ms: 30_000,
            enabled: true,
        }
    }

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL or DATABASE_URL"]
    async fn pg_mcp_config_store_cas_upgrades_legacy_array_and_detects_conflicts() {
        let Ok(url) = std::env::var("TEST_DATABASE_URL").or_else(|_| std::env::var("DATABASE_URL"))
        else {
            return;
        };
        let pg = PgStore::connect(&url, 4).await.expect("connect PG");
        pg.migrate().await.expect("run migrations");
        let scoped = pg.scoped_storage();
        let _ = scoped
            .delete_value(MCP_KV_TENANT_ID, MCP_KV_PLUGIN_ID, MCP_KV_KEY)
            .await;

        // Seed a legacy bare JSON array payload without a revision envelope.
        let legacy = encode_config_store_value(&[sample_entry("legacy-server")]).unwrap();
        scoped
            .set_value(MCP_KV_TENANT_ID, MCP_KV_PLUGIN_ID, MCP_KV_KEY, legacy)
            .await
            .expect("seed legacy array");

        let store = PgMcpConfigStore::new(scoped.clone());
        let snap = store.load_snapshot().await.unwrap().expect("snapshot");
        assert_eq!(snap.revision, 0);
        assert_eq!(snap.entries.len(), 1);
        assert_eq!(snap.entries[0].name, "legacy-server");

        // Replica A upgrades 0 -> 1.
        let out_a = store
            .compare_and_swap_entries(
                0,
                1,
                &[sample_entry("legacy-server"), sample_entry("srv-a")],
            )
            .await
            .unwrap();
        assert_eq!(out_a, McpConfigCasOutcome::Committed);

        // Concurrent Replica B trying stale expected_revision=0 gets Conflict { current_revision: 1 }.
        let out_b_stale = store
            .compare_and_swap_entries(
                0,
                1,
                &[sample_entry("legacy-server"), sample_entry("srv-b")],
            )
            .await
            .unwrap();
        assert_eq!(
            out_b_stale,
            McpConfigCasOutcome::Conflict {
                current_revision: 1
            }
        );

        // Replica B reloads revision 1, merges srv-b, and commits 1 -> 2.
        let reloaded = store.load_snapshot().await.unwrap().expect("reloaded");
        assert_eq!(reloaded.revision, 1);
        assert_eq!(reloaded.entries.len(), 2);
        let out_b_ok = store
            .compare_and_swap_entries(
                1,
                2,
                &[
                    sample_entry("legacy-server"),
                    sample_entry("srv-a"),
                    sample_entry("srv-b"),
                ],
            )
            .await
            .unwrap();
        assert_eq!(out_b_ok, McpConfigCasOutcome::Committed);

        let final_snap = store.load_snapshot().await.unwrap().expect("final");
        assert_eq!(final_snap.revision, 2);
        let names: Vec<_> = final_snap.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["legacy-server", "srv-a", "srv-b"]);

        let _ = scoped
            .delete_value(MCP_KV_TENANT_ID, MCP_KV_PLUGIN_ID, MCP_KV_KEY)
            .await;
    }
}
