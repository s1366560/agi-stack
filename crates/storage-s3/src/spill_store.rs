//! Production S3-backed [`SpillStorePort`] with optional durable reservation ledger
//! coordination (`SpillReservationLedger`), strict multi-tenant namespacing,
//! conditional immutable writes (`If-None-Match: *`), SHA-256 integrity checks,
//! and prefix-safe session cleanup.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use agistack_core::agent::spill::{SpillStorePort, MAX_BLOB_BYTES};
use agistack_core::ports::{CoreError, CoreResult};
use async_trait::async_trait;
use sha2::{Digest, Sha256};

use crate::config::{validate_id, validate_key_prefix};
use crate::prepared_spill_objects::PreparedSpillObjects;
use crate::S3ObjectStore;

/// Durable metadata record for a reserved S3 spill object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpillReservation {
    pub tenant_id: String,
    pub project_id: String,
    pub session_id: String,
    pub spill_id: String,
    pub object_key: String,
    pub byte_len: u64,
    pub sha256_hex: String,
    pub created_at_ms: i64,
}

/// Result of attempting an atomic spill reservation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpillReservationOutcome {
    /// Freshly reserved by this caller.
    Reserved,
    /// Identical `(object_key, byte_len, sha256_hex)` reservation already exists.
    AlreadyExists(SpillReservation),
    /// Existing reservation disagrees on key, byte length, or SHA-256 digest.
    Conflict,
}

/// Decoupled coordination ledger trait (implemented in production via PostgreSQL
/// `spill_reservations` and in standalone tests via [`InMemorySpillReservationLedger`]).
#[async_trait]
pub trait SpillReservationLedger: Send + Sync {
    async fn reserve(&self, rec: &SpillReservation) -> CoreResult<SpillReservationOutcome>;

    async fn lookup(
        &self,
        tenant_id: &str,
        project_id: &str,
        session_id: &str,
        spill_id: &str,
    ) -> CoreResult<Option<SpillReservation>>;

    async fn delete(
        &self,
        tenant_id: &str,
        project_id: &str,
        session_id: &str,
        spill_id: &str,
    ) -> CoreResult<bool>;

    async fn delete_for_session(
        &self,
        tenant_id: &str,
        project_id: &str,
        session_id: &str,
    ) -> CoreResult<Vec<String>>;
}

type LedgerKey = (String, String, String, String);

/// Thread-safe in-memory [`SpillReservationLedger`] for unit and mock-S3 integration tests.
#[derive(Default, Clone)]
pub struct InMemorySpillReservationLedger {
    rows: Arc<Mutex<BTreeMap<LedgerKey, SpillReservation>>>,
}

impl InMemorySpillReservationLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return a snapshot of all current reservation records (useful in tests).
    pub fn snapshot(&self) -> Vec<SpillReservation> {
        self.rows
            .lock()
            .map(|g| g.values().cloned().collect())
            .unwrap_or_default()
    }
}

#[async_trait]
impl SpillReservationLedger for InMemorySpillReservationLedger {
    async fn reserve(&self, rec: &SpillReservation) -> CoreResult<SpillReservationOutcome> {
        let mut guard = self
            .rows
            .lock()
            .map_err(|_| CoreError::Storage("in-memory spill ledger lock poisoned".into()))?;
        let key = (
            rec.tenant_id.clone(),
            rec.project_id.clone(),
            rec.session_id.clone(),
            rec.spill_id.clone(),
        );
        if let Some(existing) = guard.get(&key) {
            if existing.object_key == rec.object_key
                && existing.byte_len == rec.byte_len
                && existing.sha256_hex == rec.sha256_hex
            {
                return Ok(SpillReservationOutcome::AlreadyExists(existing.clone()));
            }
            return Ok(SpillReservationOutcome::Conflict);
        }
        guard.insert(key, rec.clone());
        Ok(SpillReservationOutcome::Reserved)
    }

    async fn lookup(
        &self,
        tenant_id: &str,
        project_id: &str,
        session_id: &str,
        spill_id: &str,
    ) -> CoreResult<Option<SpillReservation>> {
        let guard = self
            .rows
            .lock()
            .map_err(|_| CoreError::Storage("in-memory spill ledger lock poisoned".into()))?;
        let key = (
            tenant_id.to_string(),
            project_id.to_string(),
            session_id.to_string(),
            spill_id.to_string(),
        );
        Ok(guard.get(&key).cloned())
    }

    async fn delete(
        &self,
        tenant_id: &str,
        project_id: &str,
        session_id: &str,
        spill_id: &str,
    ) -> CoreResult<bool> {
        let mut guard = self
            .rows
            .lock()
            .map_err(|_| CoreError::Storage("in-memory spill ledger lock poisoned".into()))?;
        let key = (
            tenant_id.to_string(),
            project_id.to_string(),
            session_id.to_string(),
            spill_id.to_string(),
        );
        Ok(guard.remove(&key).is_some())
    }

    async fn delete_for_session(
        &self,
        tenant_id: &str,
        project_id: &str,
        session_id: &str,
    ) -> CoreResult<Vec<String>> {
        let mut guard = self
            .rows
            .lock()
            .map_err(|_| CoreError::Storage("in-memory spill ledger lock poisoned".into()))?;
        let mut removed_keys = Vec::new();
        let to_remove: Vec<LedgerKey> = guard
            .keys()
            .filter(|(t, p, s, _)| t == tenant_id && p == project_id && s == session_id)
            .cloned()
            .collect();
        for key in to_remove {
            if let Some(rec) = guard.remove(&key) {
                removed_keys.push(rec.object_key);
            }
        }
        Ok(removed_keys)
    }
}

/// Optional quota admission port for S3 spill object uploads (`StorageBytes`).
#[async_trait]
pub trait SpillQuotaPort: Send + Sync {
    /// Reserve `byte_len` bytes of `StorageBytes` for `tenant_id` before writing a new spill object.
    /// Returns `Ok(Some(reservation_id))` when enforced (caller must commit on durable upload or
    /// release on error / idempotent skip), or `Ok(None)` when quota enforcement is inactive.
    async fn reserve_storage_bytes(
        &self,
        tenant_id: &str,
        byte_len: u64,
        resource_ref: &str,
        idempotency_key: &str,
    ) -> CoreResult<Option<String>>;

    /// Commit a previously reserved storage quota slot after durable upload succeeds.
    async fn commit_storage_reservation(&self, reservation_id: &str) -> CoreResult<()>;

    /// Release a previously reserved storage quota slot on failure or idempotent skip.
    async fn release_storage_reservation(&self, reservation_id: &str);
}

static SPILL_QUOTA_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_spill_quota_key(tenant_id: &str, session_id: &str, spill_id: &str) -> String {
    let now_ns = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
    let seq = SPILL_QUOTA_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("spill:{tenant_id}:{session_id}:{spill_id}:{now_ns}:{seq}")
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Multi-tenant S3 implementation of [`SpillStorePort`].
///
/// Canonical object key layout:
/// `[{key_prefix}/]agistack-spills/v1/{tenant_id}/{project_id}/{account_id}/{session_id}/{spill_id}`
#[derive(Clone)]
pub struct S3SpillStore {
    backend: S3ObjectStore,
    key_prefix: Option<String>,
    tenant_id: String,
    project_id: String,
    account_id: String,
    max_blob_bytes: usize,
    ledger: Option<Arc<dyn SpillReservationLedger>>,
    quota: Option<Arc<dyn SpillQuotaPort>>,
}

impl S3SpillStore {
    pub fn new(
        backend: S3ObjectStore,
        tenant_id: impl Into<String>,
        project_id: impl Into<String>,
        account_id: impl Into<String>,
    ) -> CoreResult<Self> {
        let tenant_id = tenant_id.into();
        let project_id = project_id.into();
        let account_id = account_id.into();
        for id in [&tenant_id, &project_id, &account_id] {
            validate_id(id)?;
        }
        Ok(Self {
            backend,
            key_prefix: None,
            tenant_id,
            project_id,
            account_id,
            max_blob_bytes: MAX_BLOB_BYTES,
            ledger: None,
            quota: None,
        })
    }

    pub fn with_key_prefix(mut self, key_prefix: Option<&str>) -> CoreResult<Self> {
        self.key_prefix = match key_prefix {
            Some(raw) => Some(validate_key_prefix(raw)?),
            None => None,
        };
        Ok(self)
    }

    pub fn with_max_blob_bytes(mut self, max_blob_bytes: usize) -> Self {
        self.max_blob_bytes = max_blob_bytes.clamp(1, MAX_BLOB_BYTES);
        self
    }

    pub fn with_ledger(mut self, ledger: Arc<dyn SpillReservationLedger>) -> Self {
        self.ledger = Some(ledger);
        self
    }

    pub fn with_quota(mut self, quota: Arc<dyn SpillQuotaPort>) -> Self {
        self.quota = Some(quota);
        self
    }

    pub fn tenant_id(&self) -> &str {
        &self.tenant_id
    }

    pub fn project_id(&self) -> &str {
        &self.project_id
    }

    fn scope_for_session(&self, session_id: &str) -> CoreResult<PreparedSpillObjects> {
        Ok(PreparedSpillObjects::bind_authorized_scope_with_prefix(
            self.backend.clone(),
            self.key_prefix.as_deref(),
            &self.tenant_id,
            &self.project_id,
            &self.account_id,
            session_id,
        )?
        .with_max_bytes(self.max_blob_bytes))
    }

    pub fn object_key(&self, session_id: &str, spill_id: &str) -> CoreResult<String> {
        self.scope_for_session(session_id)?.object_key(spill_id)
    }

    async fn reserve_quota_if_needed(
        &self,
        session_id: &str,
        spill_id: &str,
        key: &str,
        byte_len: u64,
    ) -> CoreResult<Option<String>> {
        if byte_len == 0 {
            return Ok(None);
        }
        let Some(ref quota) = self.quota else {
            return Ok(None);
        };
        let idem = next_spill_quota_key(&self.tenant_id, session_id, spill_id);
        quota
            .reserve_storage_bytes(&self.tenant_id, byte_len, key, &idem)
            .await
    }

    async fn commit_quota_if_reserved(&self, res_id: Option<String>) {
        if let (Some(quota), Some(id)) = (&self.quota, res_id) {
            if let Err(err) = quota.commit_storage_reservation(&id).await {
                tracing::warn!(
                    tenant_id = %self.tenant_id,
                    reservation_id = %id,
                    error = %err,
                    "failed to commit spill storage quota reservation after durable upload"
                );
            }
        }
    }

    async fn release_quota_if_reserved(&self, res_id: Option<String>) {
        if let (Some(quota), Some(id)) = (&self.quota, res_id) {
            quota.release_storage_reservation(&id).await;
        }
    }
}

#[async_trait]
impl SpillStorePort for S3SpillStore {
    async fn save(&self, session_id: &str, spill_id: &str, content: &str) -> CoreResult<()> {
        let scope = self.scope_for_session(session_id)?;
        let key = scope.object_key(spill_id)?;
        if content.len() > self.max_blob_bytes {
            return Err(CoreError::Tool(
                "spill text exceeds storage byte limit".into(),
            ));
        }
        let byte_len = content.len() as u64;
        let content_sha = sha256_hex(content.as_bytes());

        if let Some(ref ledger) = self.ledger {
            if let Some(existing) = ledger
                .lookup(&self.tenant_id, &self.project_id, session_id, spill_id)
                .await?
            {
                if existing.object_key == key
                    && existing.byte_len == byte_len
                    && existing.sha256_hex == content_sha
                {
                    // Already accounted for in the durable spill ledger; self-heal S3 object.
                    scope.put_once(spill_id, content).await?;
                    return Ok(());
                }
                return Err(CoreError::Storage(
                    "immutable spill reservation conflict".into(),
                ));
            }

            // Reserve StorageBytes BEFORE writing to `spill_reservations` so the quota ledger
            // does not double-count this object's bytes against the same reservation.
            let quota_res = self
                .reserve_quota_if_needed(session_id, spill_id, &key, byte_len)
                .await?;

            let rec = SpillReservation {
                tenant_id: self.tenant_id.clone(),
                project_id: self.project_id.clone(),
                session_id: session_id.to_string(),
                spill_id: spill_id.to_string(),
                object_key: key,
                byte_len,
                sha256_hex: content_sha,
                created_at_ms: chrono::Utc::now().timestamp_millis(),
            };
            let outcome = match ledger.reserve(&rec).await {
                Ok(outcome) => outcome,
                Err(err) => {
                    self.release_quota_if_reserved(quota_res).await;
                    return Err(err);
                }
            };
            match outcome {
                SpillReservationOutcome::Conflict => {
                    self.release_quota_if_reserved(quota_res).await;
                    return Err(CoreError::Storage(
                        "immutable spill reservation conflict".into(),
                    ));
                }
                SpillReservationOutcome::Reserved => {
                    if let Err(err) = scope.put_once(spill_id, content).await {
                        let _ = ledger
                            .delete(&self.tenant_id, &self.project_id, session_id, spill_id)
                            .await;
                        self.release_quota_if_reserved(quota_res).await;
                        return Err(err);
                    }
                    self.commit_quota_if_reserved(quota_res).await;
                    return Ok(());
                }
                SpillReservationOutcome::AlreadyExists(_) => {
                    // Concurrent writer won the ledger race; release our duplicate quota slot
                    // and self-heal S3 upload idempotently.
                    self.release_quota_if_reserved(quota_res).await;
                    scope.put_once(spill_id, content).await?;
                    return Ok(());
                }
            }
        }

        let quota_res = self
            .reserve_quota_if_needed(session_id, spill_id, &key, byte_len)
            .await?;
        if let Err(err) = scope.put_once(spill_id, content).await {
            self.release_quota_if_reserved(quota_res).await;
            return Err(err);
        }
        self.commit_quota_if_reserved(quota_res).await;
        Ok(())
    }

    async fn load(&self, session_id: &str, spill_id: &str) -> CoreResult<Option<Arc<str>>> {
        let scope = self.scope_for_session(session_id)?;
        let expected_key = scope.object_key(spill_id)?;

        if let Some(ref ledger) = self.ledger {
            let Some(rec) = ledger
                .lookup(&self.tenant_id, &self.project_id, session_id, spill_id)
                .await?
            else {
                return Ok(None);
            };
            if rec.object_key != expected_key {
                return Err(CoreError::Storage(
                    "spill reservation object_key mismatch".into(),
                ));
            }
            let Some(text) = scope.read_key(&expected_key).await? else {
                return Ok(None);
            };
            if text.len() as u64 != rec.byte_len || sha256_hex(text.as_bytes()) != rec.sha256_hex {
                return Err(CoreError::Storage(
                    "stored spill failed integrity verification against reservation ledger".into(),
                ));
            }
            return Ok(Some(Arc::from(text)));
        }

        Ok(scope.load(spill_id).await?.map(Arc::from))
    }

    fn scoped_for_tenant(&self, tenant_id: &str) -> CoreResult<Option<Arc<dyn SpillStorePort>>> {
        validate_id(tenant_id)?;
        let mut cloned = self.clone();
        cloned.tenant_id = tenant_id.to_string();
        Ok(Some(Arc::new(cloned)))
    }

    async fn delete_session_spills(&self, session_id: &str) -> CoreResult<usize> {
        let scope = self.scope_for_session(session_id)?;
        let session_prefix = format!("{}/", scope.scope_prefix());
        let mut deleted = 0usize;

        if let Some(ref ledger) = self.ledger {
            let reserved_keys = ledger
                .delete_for_session(&self.tenant_id, &self.project_id, session_id)
                .await?;
            for key in reserved_keys {
                if key.starts_with(&session_prefix) {
                    scope.delete_key(&key).await?;
                    deleted += 1;
                }
            }
        }
        // Sweep any remaining objects under `{session_prefix}` (e.g., if ledger was absent or
        // an object remained from an interrupted upload).
        deleted += scope.delete_all_in_scope().await?;
        Ok(deleted)
    }
}
