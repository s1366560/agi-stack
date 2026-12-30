//! Single-use redemption ledger for double-confirmation tokens (`confirm_token_redemptions`,
//! migration `0018`), preventing token replay within the 5-minute TTL across all replicas (`P1-S7`).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sqlx::PgPool;

use crate::error::{map_pg_err, GovernanceError, GovernanceResult};

/// Durable consumption record written when a double-confirmation token is redeemed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmRedemptionRecord {
    pub jti: String,
    pub idempotency_key: String,
    pub action: String,
    pub actor_user_id: String,
    pub consumed_at_ms: i64,
    pub expires_at_ms: i64,
}

/// Atomic single-use redemption store guaranteeing that neither a token's `jti` nor a
/// submission's `idempotency_key` can be replayed.
#[async_trait]
pub trait ConfirmRedemptionStore: Send + Sync {
    async fn redeem(&self, record: &ConfirmRedemptionRecord) -> GovernanceResult<()>;

    async fn prune_expired(&self, current_ms: i64) -> GovernanceResult<u64>;
}

#[derive(Default)]
struct MemRedemptionState {
    by_jti: HashMap<String, ConfirmRedemptionRecord>,
    used_idempotency_keys: HashSet<String>,
}

/// Thread-safe in-memory [`ConfirmRedemptionStore`] for deterministic unit tests.
#[derive(Clone, Default)]
pub struct InMemoryConfirmRedemptionStore {
    state: Arc<Mutex<MemRedemptionState>>,
}

impl InMemoryConfirmRedemptionStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl ConfirmRedemptionStore for InMemoryConfirmRedemptionStore {
    async fn redeem(&self, record: &ConfirmRedemptionRecord) -> GovernanceResult<()> {
        if record.jti.trim().is_empty() || record.idempotency_key.trim().is_empty() {
            return Err(GovernanceError::ConfirmationInvalid(
                "confirm_token jti and idempotency_key must be non-empty".into(),
            ));
        }
        let mut guard = self
            .state
            .lock()
            .map_err(|_| GovernanceError::Storage("confirm redemption lock poisoned".into()))?;
        if guard.by_jti.contains_key(&record.jti)
            || guard
                .used_idempotency_keys
                .contains(&record.idempotency_key)
        {
            return Err(GovernanceError::ConfirmationInvalid(
                "confirm_token or idempotency_key has already been redeemed".into(),
            ));
        }
        guard
            .used_idempotency_keys
            .insert(record.idempotency_key.clone());
        guard.by_jti.insert(record.jti.clone(), record.clone());
        Ok(())
    }

    async fn prune_expired(&self, current_ms: i64) -> GovernanceResult<u64> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| GovernanceError::Storage("confirm redemption lock poisoned".into()))?;
        let expired: Vec<(String, String)> = guard
            .by_jti
            .iter()
            .filter(|(_, rec)| rec.expires_at_ms < current_ms)
            .map(|(jti, rec)| (jti.clone(), rec.idempotency_key.clone()))
            .collect();
        let count = expired.len() as u64;
        for (jti, idem) in expired {
            guard.by_jti.remove(&jti);
            guard.used_idempotency_keys.remove(&idem);
        }
        Ok(count)
    }
}

/// PostgreSQL-backed [`ConfirmRedemptionStore`] enforcing multi-replica single-use consumption
/// via `INSERT INTO confirm_token_redemptions ... ON CONFLICT DO NOTHING`.
#[derive(Clone)]
pub struct PgConfirmRedemptionStore {
    pool: PgPool,
}

impl PgConfirmRedemptionStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl ConfirmRedemptionStore for PgConfirmRedemptionStore {
    async fn redeem(&self, record: &ConfirmRedemptionRecord) -> GovernanceResult<()> {
        if record.jti.trim().is_empty() || record.idempotency_key.trim().is_empty() {
            return Err(GovernanceError::ConfirmationInvalid(
                "confirm_token jti and idempotency_key must be non-empty".into(),
            ));
        }
        let done = sqlx::query(
            "INSERT INTO confirm_token_redemptions \
             (jti, idempotency_key, action, actor_user_id, consumed_at_ms, expires_at_ms) \
             VALUES ($1, $2, $3, $4, $5, $6) \
             ON CONFLICT DO NOTHING",
        )
        .bind(&record.jti)
        .bind(&record.idempotency_key)
        .bind(&record.action)
        .bind(&record.actor_user_id)
        .bind(record.consumed_at_ms)
        .bind(record.expires_at_ms)
        .execute(&self.pool)
        .await
        .map_err(|e| map_pg_err("insert confirm_token_redemptions", e))?;
        if done.rows_affected() != 1 {
            return Err(GovernanceError::ConfirmationInvalid(
                "confirm_token or idempotency_key has already been redeemed".into(),
            ));
        }
        Ok(())
    }

    async fn prune_expired(&self, current_ms: i64) -> GovernanceResult<u64> {
        let done = sqlx::query("DELETE FROM confirm_token_redemptions WHERE expires_at_ms < $1")
            .bind(current_ms)
            .execute(&self.pool)
            .await
            .map_err(|e| map_pg_err("prune confirm_token_redemptions", e))?;
        Ok(done.rows_affected())
    }
}
