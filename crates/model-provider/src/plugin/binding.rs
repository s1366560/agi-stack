//! Serialize edits to the active provider and its credential. The durable
//! binding is the restart authority. Never publish a handle on failed storage.
use super::llm_catalog_dto::ACTIVE_BINDING_STORAGE_KEY;
use super::llm_secrets::{EndpointKey, LLM_SECRET_TENANT};
use agistack_plugin_sdk::native::{RuntimeResult, ScopedHostApi};
use serde_json::{json, Value};
use uuid::Uuid;

fn selection(provider: &str, model: &str, base_url: &str) -> Value {
    json!({"provider":provider, "model":model, "base_url":base_url})
}

pub(super) fn active_binding(provider: &str, model: &str, base_url: &str, cloud: bool) -> Value {
    let mut binding = selection(provider, model, base_url);
    // A new client can capture a different vault key at the same endpoint.
    // Stamp each such activation, including a rapid switch away and back.
    // The stamp is independent of the secret and needs no shared counter.
    if cloud && !matches!(provider, "local" | "ollama") {
        binding["revision"] = json!(Uuid::new_v4().to_string());
    }
    binding
}

/// Accept the original three fields, optionally with a canonical UUID.
/// Restart and live refresh enforce the same closed set of allowed fields.
pub(super) fn matches_binding(binding: &Value, provider: &str, model: &str, base: &str) -> bool {
    let mut expected = selection(provider, model, base);
    if let Some(value) = binding.get("revision") {
        let Some(revision) = value.as_str().and_then(|s| Uuid::parse_str(s).ok()) else {
            return false;
        };
        expected["revision"] = json!(revision.to_string());
    }
    binding == &expected
}

/// Only kept in native memory while persisting an update. Neither the old
/// nor the new credential is written to KV or sent to the policy module.
pub(super) struct PreviousBinding {
    binding: Option<Value>,
    credential: Option<(String, Option<String>)>,
}

impl PreviousBinding {
    pub(super) async fn persist(
        host: &ScopedHostApi,
        binding: Value,
        target: &EndpointKey,
        key: Option<&str>,
    ) -> RuntimeResult<Self> {
        host.require_execution_capability("llm:bind")?;
        let previous = host
            .storage_get(LLM_SECRET_TENANT, ACTIVE_BINDING_STORAGE_KEY)
            .await?;
        let prior = if key.is_some() {
            let slot = target.slot();
            let old = host.secret_get(LLM_SECRET_TENANT, &slot).await?;
            Some((slot, old))
        } else {
            None
        };
        let undo = Self {
            binding: previous,
            credential: prior,
        };
        // Peers treat active_binding as a committed selection. Do not expose
        // it while the corresponding credential is still being saved.
        if let Some(value) = key {
            target.save(host, value).await?;
        }
        if let Err(err) = host
            .storage_set(LLM_SECRET_TENANT, ACTIVE_BINDING_STORAGE_KEY, binding)
            .await
        {
            undo.restore_credential(host).await?;
            return Err(err);
        }
        Ok(undo)
    }

    async fn restore_binding(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        if let Some(previous) = &self.binding {
            host.storage_set(
                LLM_SECRET_TENANT,
                ACTIVE_BINDING_STORAGE_KEY,
                previous.clone(),
            )
            .await?;
        } else {
            host.storage_delete(LLM_SECRET_TENANT, ACTIVE_BINDING_STORAGE_KEY)
                .await?;
        }
        Ok(())
    }

    pub(super) async fn rollback(self, host: &ScopedHostApi) -> RuntimeResult<()> {
        let restore = self.restore_binding(host).await;
        self.restore_credential(host).await?;
        restore
    }

    async fn restore_credential(self, host: &ScopedHostApi) -> RuntimeResult<()> {
        if let Some((slot, previous)) = self.credential {
            if let Some(value) = previous {
                host.secret_set(LLM_SECRET_TENANT, &slot, &value).await?;
            } else {
                host.secret_delete(LLM_SECRET_TENANT, &slot).await?;
            }
        }
        Ok(())
    }
}
