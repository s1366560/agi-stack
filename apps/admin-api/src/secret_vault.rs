//! Encrypted external provider credential storage backed by `SecretCipher` + `PgSecretStore`
//! (or an isolated in-memory store for offline/synthetic tests).

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use agistack_storage_pg::PgSecretStore;
use agistack_vault_auth::SecretCipher;
use async_trait::async_trait;

use crate::error::{AdminError, AdminResult};

/// Canonical record key for an external provider's API credential.
pub fn provider_secret_record_key(provider_id: &str) -> String {
    format!("admin:external_provider:{}:api_key", provider_id.trim())
}

/// Encrypted credential port for external providers (never leaks plaintext to DTOs or audit logs).
#[async_trait]
pub trait ProviderSecretStore: Send + Sync {
    async fn put_provider_api_key(&self, provider_id: &str, api_key: &str) -> AdminResult<String>;
    async fn get_provider_api_key(&self, provider_id: &str) -> AdminResult<Option<String>>;
    async fn delete_provider_api_key(&self, provider_id: &str) -> AdminResult<()>;
}

/// PostgreSQL-backed AEAD-encrypted provider secret store (`plugin_encrypted_secrets`).
#[derive(Clone)]
pub struct PgProviderSecretStore {
    store: PgSecretStore,
    cipher: Option<SecretCipher>,
}

impl PgProviderSecretStore {
    pub fn new(store: PgSecretStore, cipher: Option<SecretCipher>) -> Self {
        Self { store, cipher }
    }
}

#[async_trait]
impl ProviderSecretStore for PgProviderSecretStore {
    async fn put_provider_api_key(&self, provider_id: &str, api_key: &str) -> AdminResult<String> {
        let Some(ref cipher) = self.cipher else {
            return Err(AdminError::ServiceUnavailable(
                "AGISTACK_VAULT_MASTER_KEY is required to persist external provider API keys"
                    .into(),
            ));
        };
        let key = provider_secret_record_key(provider_id);
        let encrypted = cipher
            .encrypt(&key, api_key)
            .map_err(|_| AdminError::Internal("failed to encrypt provider API key".into()))?;
        self.store
            .put(&key, &encrypted)
            .await
            .map_err(|e| AdminError::Internal(format!("persist provider secret: {e}")))?;
        Ok(key)
    }

    async fn get_provider_api_key(&self, provider_id: &str) -> AdminResult<Option<String>> {
        let key = provider_secret_record_key(provider_id);
        let Some(ciphertext) = self
            .store
            .get(&key)
            .await
            .map_err(|e| AdminError::Internal(format!("read provider secret: {e}")))?
        else {
            return Ok(None);
        };
        let Some(ref cipher) = self.cipher else {
            return Err(AdminError::ServiceUnavailable(
                "AGISTACK_VAULT_MASTER_KEY is required to decrypt external provider API keys"
                    .into(),
            ));
        };
        let plaintext = cipher
            .decrypt(&key, &ciphertext)
            .map_err(|_| AdminError::Internal("failed to decrypt provider API key".into()))?;
        Ok(Some(plaintext))
    }

    async fn delete_provider_api_key(&self, provider_id: &str) -> AdminResult<()> {
        let key = provider_secret_record_key(provider_id);
        let _ = self
            .store
            .delete(&key)
            .await
            .map_err(|e| AdminError::Internal(format!("delete provider secret: {e}")))?;
        Ok(())
    }
}

/// In-memory provider secret store for deterministic unit and integration tests.
#[derive(Clone, Default)]
pub struct InMemoryProviderSecretStore {
    entries: Arc<RwLock<BTreeMap<String, String>>>,
}

impl InMemoryProviderSecretStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl ProviderSecretStore for InMemoryProviderSecretStore {
    async fn put_provider_api_key(&self, provider_id: &str, api_key: &str) -> AdminResult<String> {
        let key = provider_secret_record_key(provider_id);
        let mut g = self
            .entries
            .write()
            .map_err(|_| AdminError::Internal("secret store lock poisoned".into()))?;
        g.insert(key.clone(), api_key.to_string());
        Ok(key)
    }

    async fn get_provider_api_key(&self, provider_id: &str) -> AdminResult<Option<String>> {
        let key = provider_secret_record_key(provider_id);
        let g = self
            .entries
            .read()
            .map_err(|_| AdminError::Internal("secret store lock poisoned".into()))?;
        Ok(g.get(&key).cloned())
    }

    async fn delete_provider_api_key(&self, provider_id: &str) -> AdminResult<()> {
        let key = provider_secret_record_key(provider_id);
        let mut g = self
            .entries
            .write()
            .map_err(|_| AdminError::Internal("secret store lock poisoned".into()))?;
        g.remove(&key);
        Ok(())
    }
}
