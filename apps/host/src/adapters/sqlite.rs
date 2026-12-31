use std::collections::BTreeMap;

use agistack_runtime::{RuntimeError, RuntimeResult, ScopedStoragePort};
use agistack_storage_sqlite::SqliteStateStore;
use async_trait::async_trait;
use serde_json::Value;

/// Bridges `SqliteStateStore` into `ScopedStoragePort` using isolated
/// `kv:{tenant_id}:{plugin_id}:{key}` namespaces in `runtime_settings`.
pub struct SqliteScopedStorageAdapter {
    state_store: SqliteStateStore,
}

impl SqliteScopedStorageAdapter {
    pub fn new(state_store: SqliteStateStore) -> Self {
        Self { state_store }
    }

    fn key_ns(tenant_id: &str, plugin_id: &str, key: &str) -> RuntimeResult<String> {
        if tenant_id.contains(':') || plugin_id.contains(':') {
            return Err(RuntimeError::Other(
                "invalid scoped storage namespace".into(),
            ));
        }
        Ok(format!("kv:{tenant_id}:{plugin_id}:{key}"))
    }
}

#[async_trait]
impl ScopedStoragePort for SqliteScopedStorageAdapter {
    fn requires_persistent_vault(&self) -> bool {
        true
    }

    async fn append_once(
        &self,
        tenant: &str,
        plugin: &str,
        prefix: &str,
        item: &str,
        value: Value,
        check: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> RuntimeResult<Value> {
        let key = Self::key_ns(tenant, plugin, prefix)?;
        let saved = self
            .state_store
            .append_setting_once(
                key,
                item.into(),
                value.to_string(),
                chrono::Utc::now().timestamp_millis(),
                check,
            )
            .await
            .map_err(|e| RuntimeError::Other(e.to_string()))?;
        serde_json::from_str(&saved)
            .map_err(|_| RuntimeError::Other("invalid stored plugin data".into()))
    }

    async fn get_value(
        &self,
        tenant_id: &str,
        plugin_id: &str,
        key: &str,
    ) -> RuntimeResult<Option<Value>> {
        let target = Self::key_ns(tenant_id, plugin_id, key)?;
        let row = self
            .state_store
            .get_setting_async(target)
            .await
            .map_err(|e| RuntimeError::Other(e.to_string()))?;
        row.map(|r| {
            serde_json::from_str(&r.value_json)
                .map_err(|_| RuntimeError::Other("invalid stored plugin data".into()))
        })
        .transpose()
    }

    async fn set_value(
        &self,
        tenant_id: &str,
        plugin_id: &str,
        key: &str,
        value: Value,
    ) -> RuntimeResult<()> {
        let target = Self::key_ns(tenant_id, plugin_id, key)?;
        self.state_store
            .save_setting_async(
                target,
                value.to_string(),
                chrono::Utc::now().timestamp_millis(),
            )
            .await
            .map_err(|e| RuntimeError::Other(e.to_string()))
    }

    async fn create_if_absent(
        &self,
        tenant_id: &str,
        plugin_id: &str,
        key: &str,
        value: Value,
    ) -> RuntimeResult<bool> {
        let target = Self::key_ns(tenant_id, plugin_id, key)?;
        self.state_store
            .create_setting_if_absent_async(
                target,
                value.to_string(),
                chrono::Utc::now().timestamp_millis(),
            )
            .await
            .map_err(|e| RuntimeError::Other(e.to_string()))
    }

    async fn delete_value(
        &self,
        tenant_id: &str,
        plugin_id: &str,
        key: &str,
    ) -> RuntimeResult<bool> {
        let target = Self::key_ns(tenant_id, plugin_id, key)?;
        self.state_store
            .delete_setting_async(target)
            .await
            .map_err(|e| RuntimeError::Other(e.to_string()))
    }

    async fn list_keys(
        &self,
        tenant_id: &str,
        plugin_id: &str,
        prefix: &str,
    ) -> RuntimeResult<Vec<String>> {
        let base = Self::key_ns(tenant_id, plugin_id, "")?;
        let ns_prefix = format!("{base}{prefix}");
        let rows = self
            .state_store
            .list_setting_keys(ns_prefix)
            .await
            .map_err(|e| RuntimeError::Other(e.to_string()))?;
        Ok(rows
            .into_iter()
            .filter_map(|key| key.strip_prefix(&base).map(str::to_string))
            .collect())
    }

    async fn plugin_data_counts(&self, plugin_id: &str) -> RuntimeResult<(u64, u64)> {
        let rows = self
            .state_store
            .list_setting_keys("kv:".into())
            .await
            .map_err(|e| RuntimeError::Other(e.to_string()))?;
        let mut tenants = std::collections::BTreeSet::new();
        let mut keys = 0;
        for key in &rows {
            let mut parts = key.splitn(4, ':');
            if let (Some("kv"), Some(tenant), Some(plugin), Some(_)) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            {
                if plugin == plugin_id {
                    tenants.insert(tenant);
                    keys += 1;
                }
            }
        }
        Ok((tenants.len() as u64, keys))
    }

    async fn purge_plugin(&self, plugin_id: &str) -> RuntimeResult<u64> {
        let rows = self
            .state_store
            .list_setting_keys("kv:".to_string())
            .await
            .map_err(|e| RuntimeError::Other(e.to_string()))?;
        let mut removed = 0u64;
        for full_key in rows {
            // Format: kv:{tenant_id}:{plugin_id}:{key}
            let mut parts = full_key.splitn(4, ':');
            if parts.next() == Some("kv")
                && parts.next().is_some()
                && parts.next() == Some(plugin_id)
                && parts.next().is_some()
                && self
                    .state_store
                    .delete_setting_async(full_key)
                    .await
                    .map_err(|e| RuntimeError::Other(e.to_string()))?
            {
                removed += 1;
            }
        }
        Ok(removed)
    }
}

/// Read any previously saved settings from SQLite so first-boot migration into
/// per-plugin Schema v2 settings is lossless.
pub fn load_legacy_settings_map(state_store: &SqliteStateStore) -> BTreeMap<String, Value> {
    let rows = state_store
        .load_settings()
        .or_else(|_| state_store.load_settings());
    let Ok(rows) = rows else {
        // Never turn a failed policy read into a fresh installation.
        return BTreeMap::from([("permissions".to_owned(), Value::Null)]);
    };
    rows.into_iter()
        .filter(|row| {
            !row.namespace
                .starts_with(agistack_harness::DURABLE_INBOX_KEY_PREFIX)
        })
        .filter_map(|row| {
            let value = serde_json::from_str::<Value>(&row.value_json)
                .ok()
                .or_else(|| (row.namespace == "permissions").then_some(Value::Null))?;
            Some((row.namespace, value))
        })
        .collect()
}

#[cfg(test)]
mod scoped_storage_adapter_tests {
    use super::*;
    use agistack_storage_sqlite::SqliteStore;
    use serde_json::json;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_releases_append_once_in_commit_order_and_recheck_authority() {
        let store = SqliteStore::open_in_memory().unwrap();
        let v1 = SqliteScopedStorageAdapter::new(store.state());
        let v2 = SqliteScopedStorageAdapter::new(store.state());
        let prefix = "cards:3:a_b:";
        let yes = || std::sync::Arc::new(|| true) as std::sync::Arc<dyn Fn() -> bool + Send + Sync>;
        let (a, b) = tokio::join!(
            v1.append_once("t", "p", prefix, "call:a", json!(1), yes()),
            v2.append_once("t", "p", prefix, "call:b", json!(2), yes())
        );
        assert_eq!(a.unwrap(), json!(1));
        assert_eq!(b.unwrap(), json!(2));
        let keys = v1.list_keys("t", "p", prefix).await.unwrap();
        assert_eq!(keys.len(), 2);
        assert!(keys[0].starts_with("cards:3:a_b:0000000000000000:"));
        assert!(keys[1].starts_with("cards:3:a_b:0000000000000001:"));
        let (a, b) = tokio::join!(
            v1.append_once("t", "p", prefix, "call:c", json!(3), yes()),
            v2.append_once("t", "p", prefix, "call:c", json!(4), yes())
        );
        assert_eq!(a.unwrap(), b.unwrap());
        assert_eq!(
            v2.append_once("t", "p", prefix, "call:a", json!(5), yes())
                .await
                .unwrap(),
            json!(1)
        );
        assert!(v1
            .append_once(
                "t",
                "p",
                prefix,
                "revoked",
                json!(6),
                std::sync::Arc::new(|| false)
            )
            .await
            .is_err());
        // The authority can expire between the insert and commit.
        let allowed = std::sync::atomic::AtomicBool::new(true);
        let expires =
            std::sync::Arc::new(move || allowed.swap(false, std::sync::atomic::Ordering::SeqCst));
        assert!(v1
            .append_once("t", "p", prefix, "expired", json!(7), expires)
            .await
            .is_err());
        assert_eq!(v2.list_keys("t", "p", prefix).await.unwrap().len(), 3);
        assert!(v2.list_keys("other", "p", prefix).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn retirement_counts_and_deletes_the_same_namespace() {
        let store = SqliteStore::open_in_memory().unwrap();
        let port = SqliteScopedStorageAdapter::new(store.state());
        for (tenant, plugin) in [("one", "demo"), ("two", "demo"), ("one", "demo.other")] {
            port.set_value(tenant, plugin, "nested:key", json!(tenant))
                .await
                .unwrap();
        }
        assert!(port
            .set_value("one:demo", "other", "key", json!(true))
            .await
            .is_err());
        assert!(port
            .create_if_absent("one:demo", "other", "key", json!(true))
            .await
            .is_err());
        assert!(port
            .create_if_absent("one", "demo:other", "key", json!(true))
            .await
            .is_err());
        assert!(!port
            .create_if_absent("one", "demo", "nested:key", json!("replacement"))
            .await
            .unwrap());
        assert_eq!(port.plugin_data_counts("demo").await.unwrap(), (2, 2));
        assert_eq!(port.purge_plugin("demo").await.unwrap(), 2);
        assert_eq!(port.plugin_data_counts("demo").await.unwrap(), (0, 0));
        assert_eq!(port.plugin_data_counts("demo.other").await.unwrap(), (1, 1));
    }

    #[tokio::test]
    async fn invalid_scoped_storage_is_not_an_absent_record() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.state().save_setting("kv:t:p:broken", "{", 1).unwrap();
        let adapter = SqliteScopedStorageAdapter::new(store.state());
        assert!(adapter.get_value("t", "p", "broken").await.is_err());
        assert_eq!(adapter.get_value("t", "p", "missing").await.unwrap(), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sqlite_scoped_storage_adapter_uses_indexed_kv_and_physical_deletes() {
        let dir = std::env::temp_dir().join(format!("agistack-scoped-kv-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SqliteStore::open(&dir.join("scoped_kv.db")).unwrap();
        let adapter = SqliteScopedStorageAdapter::new(store.state());

        adapter
            .set_value("tenant_a", "plug_1", "k_b", json!({"n": 2}))
            .await
            .unwrap();
        adapter
            .set_value("tenant_a", "plug_1", "k_a", json!(null))
            .await
            .unwrap();
        adapter
            .set_value("tenant_a", "plug_1", "K_a", json!("upper"))
            .await
            .unwrap();
        adapter
            .set_value("tenant_a", "plugX1", "k_b", json!("cross_plugin"))
            .await
            .unwrap();
        adapter
            .set_value("tenant_b", "plug_1", "k_b", json!("cross_tenant"))
            .await
            .unwrap();

        assert_eq!(
            adapter
                .get_value("tenant_a", "plug_1", "k_b")
                .await
                .unwrap(),
            Some(json!({"n": 2}))
        );
        assert_eq!(
            adapter
                .get_value("tenant_a", "plug_1", "k_a")
                .await
                .unwrap(),
            Some(Value::Null)
        );
        assert_eq!(
            adapter.list_keys("tenant_a", "plug_1", "k_").await.unwrap(),
            vec!["k_a".to_string(), "k_b".to_string()]
        );
        assert_eq!(
            adapter.list_keys("tenant_a", "plug_1", "K_").await.unwrap(),
            vec!["K_a".to_string()]
        );

        assert!(adapter
            .delete_value("tenant_a", "plug_1", "k_b")
            .await
            .unwrap());
        assert!(!adapter
            .delete_value("tenant_a", "plug_1", "k_b")
            .await
            .unwrap());
        assert_eq!(
            adapter
                .get_value("tenant_a", "plug_1", "k_b")
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            adapter.list_keys("tenant_a", "plug_1", "k_").await.unwrap(),
            vec!["k_a".to_string()]
        );
        drop(adapter);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
