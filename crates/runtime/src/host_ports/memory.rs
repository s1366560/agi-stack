use super::*;
use std::sync::RwLock;

type ScopedKvMap = BTreeMap<(String, String, String), Value>;

/// Pure in-memory default [`ScopedStoragePort`] (wasm32-clean).
#[derive(Clone, Default)]
pub struct InMemoryScopedStorage {
    data: Arc<RwLock<ScopedKvMap>>,
}

impl InMemoryScopedStorage {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl ScopedStoragePort for InMemoryScopedStorage {
    async fn append_once(
        &self,
        tenant: &str,
        plugin: &str,
        prefix: &str,
        item: &str,
        value: Value,
        check: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> RuntimeResult<Value> {
        let mut data = self
            .data
            .write()
            .map_err(|_| RuntimeError::Other("kv store lock poisoned".into()))?;
        if !check() {
            return Err(RuntimeError::Other("storage authority expired".into()));
        }
        let mut next = 0;
        for ((t, p, key), stored) in data.iter() {
            if t != tenant || p != plugin {
                continue;
            }
            let Some(suffix) = key.strip_prefix(prefix) else {
                continue;
            };
            let (index, id) = suffix
                .split_once(':')
                .filter(|(i, _)| i.len() == 16)
                .ok_or_else(|| RuntimeError::Other("invalid sequence".into()))?;
            if id == item {
                return Ok(stored.clone());
            }
            let seq = index
                .parse::<u64>()
                .ok()
                .filter(|n| *n < 9_999_999_999_999_999)
                .ok_or_else(|| RuntimeError::Other("invalid sequence".into()))?;
            next = next.max(seq + 1);
        }
        data.insert(
            (
                tenant.into(),
                plugin.into(),
                format!("{prefix}{next:016}:{item}"),
            ),
            value.clone(),
        );
        Ok(value)
    }
    async fn get_value(
        &self,
        tenant_id: &str,
        plugin_id: &str,
        key: &str,
    ) -> RuntimeResult<Option<Value>> {
        let guard = self
            .data
            .read()
            .map_err(|_| RuntimeError::Other("kv store lock poisoned".into()))?;
        Ok(guard
            .get(&(
                tenant_id.to_string(),
                plugin_id.to_string(),
                key.to_string(),
            ))
            .cloned())
    }

    async fn set_value(
        &self,
        tenant_id: &str,
        plugin_id: &str,
        key: &str,
        value: Value,
    ) -> RuntimeResult<()> {
        let mut guard = self
            .data
            .write()
            .map_err(|_| RuntimeError::Other("kv store lock poisoned".into()))?;
        guard.insert(
            (
                tenant_id.to_string(),
                plugin_id.to_string(),
                key.to_string(),
            ),
            value,
        );
        Ok(())
    }

    async fn create_if_absent(
        &self,
        tenant_id: &str,
        plugin_id: &str,
        key: &str,
        value: Value,
    ) -> RuntimeResult<bool> {
        let mut guard = self
            .data
            .write()
            .map_err(|_| RuntimeError::Other("kv store lock poisoned".into()))?;
        let full = (
            tenant_id.to_string(),
            plugin_id.to_string(),
            key.to_string(),
        );
        if guard.contains_key(&full) {
            return Ok(false);
        }
        guard.insert(full, value);
        Ok(true)
    }

    async fn delete_value(
        &self,
        tenant_id: &str,
        plugin_id: &str,
        key: &str,
    ) -> RuntimeResult<bool> {
        let mut guard = self
            .data
            .write()
            .map_err(|_| RuntimeError::Other("kv store lock poisoned".into()))?;
        Ok(guard
            .remove(&(
                tenant_id.to_string(),
                plugin_id.to_string(),
                key.to_string(),
            ))
            .is_some())
    }

    async fn list_keys(
        &self,
        tenant_id: &str,
        plugin_id: &str,
        prefix: &str,
    ) -> RuntimeResult<Vec<String>> {
        let guard = self
            .data
            .read()
            .map_err(|_| RuntimeError::Other("kv store lock poisoned".into()))?;
        Ok(guard
            .keys()
            .filter(|(t, p, k)| t == tenant_id && p == plugin_id && k.starts_with(prefix))
            .map(|(_, _, k)| k.clone())
            .collect())
    }

    async fn plugin_data_counts(&self, plugin_id: &str) -> RuntimeResult<(u64, u64)> {
        let data = self
            .data
            .read()
            .map_err(|_| RuntimeError::Other("kv store lock poisoned".into()))?;
        let mut tenants = std::collections::BTreeSet::new();
        let mut keys = 0;
        for (tenant, plugin, _) in data.keys() {
            if plugin == plugin_id {
                tenants.insert(tenant);
                keys += 1;
            }
        }
        Ok((tenants.len() as u64, keys))
    }

    async fn purge_plugin(&self, plugin_id: &str) -> RuntimeResult<u64> {
        let mut guard = self
            .data
            .write()
            .map_err(|_| RuntimeError::Other("kv store lock poisoned".into()))?;
        let before = guard.len();
        guard.retain(|(_, p, _), _| p != plugin_id);
        Ok(before.saturating_sub(guard.len()) as u64)
    }
}
