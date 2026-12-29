//! PostgreSQL implementation of [`QuotaLedger`] using dimension-scoped, row-locked transactions.

use std::collections::BTreeMap;

use agistack_admin_contracts::{
    QuotaDimension, QuotaReservationDto, QuotaReservationState, TenantQuotaLimitsDto,
    TenantQuotaPolicyDto, TenantUsageSummaryDto, UsageLedgerEventDto,
};
use async_trait::async_trait;
use sqlx::{PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

use crate::error::{now_ms, GovernanceError, GovernanceResult};
pub use crate::pg_audit::PgPlatformAuditStore;
#[cfg(test)]
pub(crate) use crate::pg_quota_counters::rolling_30d_window_bounds;
pub(crate) use crate::pg_quota_counters::HOUR_MS;
use crate::pg_quota_counters::{
    fetch_counter_for_dimension_tx, fetch_counters_tx, row_to_policy, row_to_reservation,
    row_to_usage_event,
};
#[cfg(test)]
pub(crate) use crate::quota::THIRTY_DAYS_MS;
use crate::quota::{
    build_usage_summary, limit_for_dimension, reservation_matches_input, usage_event_matches_input,
    InMemoryQuotaLedger, QuotaLedger, RecordUsageInput, ReserveOutcome, ReserveQuotaInput,
    DEFAULT_RESERVATION_TTL_MS,
};

fn pg_err(ctx: &str, err: sqlx::Error) -> GovernanceError {
    crate::error::map_pg_err(ctx, err)
}

fn state_label(state: QuotaReservationState) -> &'static str {
    match state {
        QuotaReservationState::Active => "active",
        QuotaReservationState::Committed => "committed",
        QuotaReservationState::Released => "released",
        QuotaReservationState::Expired => "expired",
    }
}

/// PostgreSQL-backed authoritative [`QuotaLedger`] with transactional advisory locking.
#[derive(Clone)]
pub struct PgQuotaLedger {
    pool: PgPool,
}

impl PgQuotaLedger {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Dimension-scoped current authoritative usage (excluding active reservations), avoiding
    /// multi-table scans on hot-path admission checks such as `MonthlyModelTokens`.
    pub async fn current_dimension_usage(
        &self,
        tenant_id: &str,
        dimension: QuotaDimension,
    ) -> GovernanceResult<u64> {
        let mut tx = self.pool.begin().await.map_err(|e| pg_err("begin tx", e))?;
        let used = fetch_counter_for_dimension_tx(&mut tx, tenant_id, dimension, now_ms()).await?;
        tx.commit()
            .await
            .map_err(|e| pg_err("commit dim usage", e))?;
        Ok(used)
    }

    /// Evaluate tenant usage summary at an explicit timestamp `now` (epoch ms).
    pub async fn summarize_usage_at(
        &self,
        tenant_id: &str,
        now: i64,
    ) -> GovernanceResult<TenantUsageSummaryDto> {
        let policy = self.get_policy(tenant_id).await?;
        let mut tx = self.pool.begin().await.map_err(|e| pg_err("begin tx", e))?;
        let counters = fetch_counters_tx(&mut tx, tenant_id, now).await?;
        let res_rows = sqlx::query(
            "SELECT dimension, COALESCE(SUM(amount), 0)::BIGINT AS total \
             FROM quota_reservations WHERE tenant_id = $1 AND state = 'active' AND lease_expires_at_ms > $2 \
             GROUP BY dimension",
        )
        .bind(tenant_id)
        .bind(now)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| pg_err("sum active reservations by dim", e))?;
        tx.commit().await.map_err(|e| pg_err("commit summary", e))?;
        let mut active_reserved = BTreeMap::new();
        for r in res_rows {
            if let Some(dim) = QuotaDimension::parse(&r.get::<String, _>("dimension")) {
                active_reserved.insert(dim, r.get::<i64, _>("total").max(0) as u64);
            }
        }
        Ok(build_usage_summary(
            tenant_id,
            &policy,
            &counters,
            &active_reserved,
            now,
        ))
    }

    async fn resolve_existing_idempotent_tx(
        tx: &mut Transaction<'_, Postgres>,
        existing: QuotaReservationDto,
        input: &ReserveQuotaInput,
        now: i64,
    ) -> GovernanceResult<ReserveOutcome> {
        if !reservation_matches_input(&existing, input) {
            return Err(GovernanceError::Conflict(
                "idempotency_key reused with different reservation parameters".into(),
            ));
        }
        if existing.state == QuotaReservationState::Active && existing.lease_expires_at_ms > now {
            return Ok(ReserveOutcome::IdempotentReplay(existing));
        }
        if existing.state == QuotaReservationState::Active && existing.lease_expires_at_ms <= now {
            let _ = sqlx::query(
                "UPDATE quota_reservations SET state = 'expired', updated_at_ms = $2 \
                 WHERE reservation_id = $1 AND state = 'active' AND lease_expires_at_ms <= $2",
            )
            .bind(&existing.reservation_id)
            .bind(now)
            .execute(&mut **tx)
            .await;
            return Err(GovernanceError::Conflict(format!(
                "idempotency_key '{}' refers to an expired reservation and cannot be replayed",
                input.idempotency_key
            )));
        }
        Err(GovernanceError::Conflict(format!(
            "idempotency_key '{}' refers to a '{}' reservation and cannot be replayed",
            input.idempotency_key,
            state_label(existing.state)
        )))
    }
}

#[async_trait]
impl QuotaLedger for PgQuotaLedger {
    async fn get_policy(&self, tenant_id: &str) -> GovernanceResult<TenantQuotaPolicyDto> {
        let row = sqlx::query(
            "SELECT tenant_id, revision, enforcement_mode, limits_json, updated_by, updated_at_ms \
             FROM tenant_quota_policies WHERE tenant_id = $1",
        )
        .bind(tenant_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| pg_err("get quota policy", e))?;
        Ok(match row {
            Some(r) => row_to_policy(r),
            None => InMemoryQuotaLedger::default_policy(tenant_id),
        })
    }

    async fn list_policies(&self) -> GovernanceResult<Vec<TenantQuotaPolicyDto>> {
        let rows = sqlx::query(
            "SELECT tenant_id, revision, enforcement_mode, limits_json, updated_by, updated_at_ms \
             FROM tenant_quota_policies ORDER BY tenant_id ASC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| pg_err("list quota policies", e))?;
        Ok(rows.into_iter().map(row_to_policy).collect())
    }

    async fn upsert_policy(
        &self,
        tenant_id: &str,
        expected_revision: u64,
        enforcement_mode: &str,
        limits: TenantQuotaLimitsDto,
        actor: &str,
    ) -> GovernanceResult<TenantQuotaPolicyDto> {
        let mode = enforcement_mode.trim().to_ascii_lowercase();
        if mode != "enforce" && mode != "audit_only" {
            return Err(GovernanceError::Validation(
                "enforcement_mode must be 'enforce' or 'audit_only'".into(),
            ));
        }
        let limits_json = serde_json::to_value(&limits)
            .map_err(|e| GovernanceError::Storage(format!("serialize limits: {e}")))?;
        let now = now_ms();
        let mut tx = self.pool.begin().await.map_err(|e| pg_err("begin tx", e))?;
        let existing: Option<i64> = sqlx::query_scalar(
            "SELECT revision FROM tenant_quota_policies WHERE tenant_id = $1 FOR UPDATE",
        )
        .bind(tenant_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| pg_err("lock quota policy", e))?;
        let current_rev = existing.unwrap_or(0).max(0) as u64;
        if current_rev != expected_revision {
            return Err(GovernanceError::Conflict(format!(
                "quota policy revision mismatch for tenant '{tenant_id}': expected {expected_revision}, actual {current_rev}"
            )));
        }
        let next_rev = current_rev + 1;
        if existing.is_some() {
            sqlx::query(
                "UPDATE tenant_quota_policies SET revision = $2, enforcement_mode = $3, limits_json = $4, \
                 updated_by = $5, updated_at_ms = $6 WHERE tenant_id = $1",
            )
            .bind(tenant_id)
            .bind(next_rev as i64)
            .bind(&mode)
            .bind(&limits_json)
            .bind(actor)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|e| pg_err("update quota policy", e))?;
        } else {
            sqlx::query(
                "INSERT INTO tenant_quota_policies (tenant_id, revision, enforcement_mode, limits_json, updated_by, updated_at_ms) \
                 VALUES ($1, $2, $3, $4, $5, $6)",
            )
            .bind(tenant_id)
            .bind(next_rev as i64)
            .bind(&mode)
            .bind(&limits_json)
            .bind(actor)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|e| pg_err("insert quota policy", e))?;
        }
        tx.commit()
            .await
            .map_err(|e| pg_err("commit policy tx", e))?;
        Ok(TenantQuotaPolicyDto {
            tenant_id: tenant_id.to_string(),
            revision: next_rev,
            enforcement_mode: mode,
            limits,
            updated_by: actor.to_string(),
            updated_at_ms: now,
        })
    }

    async fn reserve(&self, input: ReserveQuotaInput) -> GovernanceResult<ReserveOutcome> {
        if input.idempotency_key.trim().is_empty() {
            return Err(GovernanceError::Validation(
                "idempotency_key must be non-empty".into(),
            ));
        }
        let amount_i64 = i64::try_from(input.amount).map_err(|_| {
            GovernanceError::Validation(format!(
                "reservation amount {} exceeds maximum supported i64 value",
                input.amount
            ))
        })?;
        if matches!(
            input.dimension,
            QuotaDimension::ModelCostUsd
                | QuotaDimension::TenantClusterCpuMillis
                | QuotaDimension::TenantClusterMemoryMb
        ) {
            return Err(GovernanceError::Validation(format!(
                "dimension '{:?}' is unsupported for quota reservations",
                input.dimension
            )));
        }
        let now = now_ms();
        let mut tx = self.pool.begin().await.map_err(|e| pg_err("begin tx", e))?;

        // Serialize per-tenant reservations via advisory xact lock.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(&input.tenant_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| pg_err("advisory lock tenant quota", e))?;

        if let Some(row) = sqlx::query(
            "SELECT reservation_id, tenant_id, dimension, amount, resource_ref, idempotency_key, state, lease_expires_at_ms, created_at_ms \
             FROM quota_reservations WHERE idempotency_key = $1",
        )
        .bind(&input.idempotency_key)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| pg_err("lookup idempotent reservation", e))?
        {
            let existing = row_to_reservation(row);
            let outcome = Self::resolve_existing_idempotent_tx(&mut tx, existing, &input, now).await;
            match outcome {
                Ok(replay) => {
                    tx.commit().await.map_err(|e| pg_err("commit replay", e))?;
                    return Ok(replay);
                }
                Err(err) => {
                    let _ = tx.commit().await;
                    return Err(err);
                }
            }
        }

        // Expire stale active leases for this tenant/dimension before checking limits.
        sqlx::query(
            "UPDATE quota_reservations SET state = 'expired', updated_at_ms = $3 \
             WHERE tenant_id = $1 AND dimension = $2 AND state = 'active' AND lease_expires_at_ms <= $3",
        )
        .bind(&input.tenant_id)
        .bind(input.dimension.as_str())
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|e| pg_err("expire stale reservations", e))?;

        let policy = sqlx::query(
            "SELECT tenant_id, revision, enforcement_mode, limits_json, updated_by, updated_at_ms \
             FROM tenant_quota_policies WHERE tenant_id = $1",
        )
        .bind(&input.tenant_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| pg_err("read tenant policy", e))?
        .map(row_to_policy)
        .unwrap_or_else(|| InMemoryQuotaLedger::default_policy(&input.tenant_id));

        let active_reserved: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(amount), 0)::BIGINT FROM quota_reservations \
             WHERE tenant_id = $1 AND dimension = $2 AND state = 'active'",
        )
        .bind(&input.tenant_id)
        .bind(input.dimension.as_str())
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| pg_err("sum active reservations", e))?;

        let base_used =
            fetch_counter_for_dimension_tx(&mut tx, &input.tenant_id, input.dimension, now).await?;
        let current = base_used.saturating_add(active_reserved.max(0) as u64);

        if policy.enforcement_mode == "enforce" {
            if let Some(limit) = limit_for_dimension(&policy.limits, input.dimension) {
                if current.saturating_add(input.amount) > limit {
                    return Err(GovernanceError::QuotaExceeded {
                        tenant_id: input.tenant_id,
                        dimension: input.dimension,
                        current,
                        requested: input.amount,
                        limit,
                    });
                }
            }
        }

        let ttl = if input.ttl_ms <= 0 {
            DEFAULT_RESERVATION_TTL_MS
        } else {
            input.ttl_ms
        };
        let reservation_id = format!("qres_{}", Uuid::new_v4().simple());
        let lease_expires_at_ms = now.saturating_add(ttl);
        let inserted = sqlx::query(
            "INSERT INTO quota_reservations (reservation_id, tenant_id, dimension, amount, resource_ref, idempotency_key, state, lease_expires_at_ms, created_at_ms, updated_at_ms) \
             VALUES ($1, $2, $3, $4, $5, $6, 'active', $7, $8, $8) \
             ON CONFLICT (idempotency_key) DO NOTHING",
        )
        .bind(&reservation_id)
        .bind(&input.tenant_id)
        .bind(input.dimension.as_str())
        .bind(amount_i64)
        .bind(&input.resource_ref)
        .bind(&input.idempotency_key)
        .bind(lease_expires_at_ms)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|e| pg_err("insert quota_reservation", e))?;

        if inserted.rows_affected() == 0 {
            let existing = sqlx::query(
                "SELECT reservation_id, tenant_id, dimension, amount, resource_ref, idempotency_key, state, lease_expires_at_ms, created_at_ms \
                 FROM quota_reservations WHERE idempotency_key = $1",
            )
            .bind(&input.idempotency_key)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| pg_err("re-read conflicting quota_reservation", e))?
            .map(row_to_reservation)
            .ok_or_else(|| {
                GovernanceError::Conflict(
                    "idempotency_key conflicted with a concurrent reservation".into(),
                )
            })?;
            let outcome =
                Self::resolve_existing_idempotent_tx(&mut tx, existing, &input, now).await;
            match outcome {
                Ok(replay) => {
                    tx.commit().await.map_err(|e| pg_err("commit replay", e))?;
                    return Ok(replay);
                }
                Err(err) => {
                    let _ = tx.commit().await;
                    return Err(err);
                }
            }
        }

        tx.commit().await.map_err(|e| pg_err("commit reserve", e))?;
        Ok(ReserveOutcome::Reserved(QuotaReservationDto {
            reservation_id,
            tenant_id: input.tenant_id,
            dimension: input.dimension,
            amount: input.amount,
            resource_ref: input.resource_ref,
            idempotency_key: input.idempotency_key,
            state: QuotaReservationState::Active,
            lease_expires_at_ms,
            created_at_ms: now,
        }))
    }

    async fn commit_reservation(
        &self,
        reservation_id: &str,
    ) -> GovernanceResult<QuotaReservationDto> {
        let now = now_ms();
        let row = sqlx::query(
            "UPDATE quota_reservations SET state = 'committed', updated_at_ms = $2 \
             WHERE reservation_id = $1 AND state = 'active' AND lease_expires_at_ms > $2 \
             RETURNING reservation_id, tenant_id, dimension, amount, resource_ref, idempotency_key, state, lease_expires_at_ms, created_at_ms",
        )
        .bind(reservation_id)
        .bind(now)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| pg_err("commit reservation", e))?;
        if let Some(r) = row {
            return Ok(row_to_reservation(r));
        }
        let existing_row = sqlx::query(
            "SELECT reservation_id, tenant_id, dimension, amount, resource_ref, idempotency_key, state, lease_expires_at_ms, created_at_ms \
             FROM quota_reservations WHERE reservation_id = $1",
        )
        .bind(reservation_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| pg_err("fetch reservation", e))?
        .ok_or_else(|| GovernanceError::NotFound(format!("reservation '{reservation_id}'")))?;
        let existing = row_to_reservation(existing_row);
        match existing.state {
            QuotaReservationState::Committed => Ok(existing),
            QuotaReservationState::Active if existing.lease_expires_at_ms <= now => {
                let _ = sqlx::query(
                    "UPDATE quota_reservations SET state = 'expired', updated_at_ms = $2 \
                     WHERE reservation_id = $1 AND state = 'active' AND lease_expires_at_ms <= $2",
                )
                .bind(reservation_id)
                .bind(now)
                .execute(&self.pool)
                .await;
                Err(GovernanceError::Conflict(format!(
                    "reservation '{reservation_id}' expired and cannot be committed"
                )))
            }
            other => Err(GovernanceError::Conflict(format!(
                "reservation '{reservation_id}' is '{}' and cannot be committed",
                state_label(other)
            ))),
        }
    }

    async fn release_reservation(
        &self,
        reservation_id: &str,
    ) -> GovernanceResult<QuotaReservationDto> {
        let row = sqlx::query(
            "UPDATE quota_reservations SET state = 'released', updated_at_ms = $2 \
             WHERE reservation_id = $1 AND state = 'active' \
             RETURNING reservation_id, tenant_id, dimension, amount, resource_ref, idempotency_key, state, lease_expires_at_ms, created_at_ms",
        )
        .bind(reservation_id)
        .bind(now_ms())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| pg_err("release reservation", e))?;
        if let Some(r) = row {
            return Ok(row_to_reservation(r));
        }
        let existing = sqlx::query(
            "SELECT reservation_id, tenant_id, dimension, amount, resource_ref, idempotency_key, state, lease_expires_at_ms, created_at_ms \
             FROM quota_reservations WHERE reservation_id = $1",
        )
        .bind(reservation_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| pg_err("fetch reservation", e))?
        .ok_or_else(|| GovernanceError::NotFound(format!("reservation '{reservation_id}'")))?;
        Ok(row_to_reservation(existing))
    }

    async fn renew_reservation(
        &self,
        reservation_id: &str,
        ttl_ms: i64,
    ) -> GovernanceResult<QuotaReservationDto> {
        let ttl = if ttl_ms <= 0 {
            DEFAULT_RESERVATION_TTL_MS
        } else {
            ttl_ms
        };
        let now = now_ms();
        let next_exp = now.saturating_add(ttl);
        let row = sqlx::query(
            "UPDATE quota_reservations SET lease_expires_at_ms = $2, updated_at_ms = $3 \
             WHERE reservation_id = $1 AND state = 'active' AND lease_expires_at_ms > $3 \
             RETURNING reservation_id, tenant_id, dimension, amount, resource_ref, idempotency_key, state, lease_expires_at_ms, created_at_ms",
        )
        .bind(reservation_id)
        .bind(next_exp)
        .bind(now)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| pg_err("renew reservation", e))?;
        if let Some(r) = row {
            return Ok(row_to_reservation(r));
        }
        let existing = sqlx::query(
            "SELECT state, lease_expires_at_ms FROM quota_reservations WHERE reservation_id = $1",
        )
        .bind(reservation_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| pg_err("lookup reservation for renew", e))?
        .ok_or_else(|| GovernanceError::NotFound(format!("reservation '{reservation_id}'")))?;
        let state: String = existing.get("state");
        let lease_exp: i64 = existing.get("lease_expires_at_ms");
        if state == "active" && lease_exp <= now {
            let _ = sqlx::query(
                "UPDATE quota_reservations SET state = 'expired', updated_at_ms = $2 \
                 WHERE reservation_id = $1 AND state = 'active' AND lease_expires_at_ms <= $2",
            )
            .bind(reservation_id)
            .bind(now)
            .execute(&self.pool)
            .await;
            return Err(GovernanceError::Conflict(format!(
                "reservation '{reservation_id}' expired and cannot be renewed"
            )));
        }
        Err(GovernanceError::Conflict(format!(
            "reservation '{reservation_id}' is '{state}' and cannot be renewed"
        )))
    }

    async fn list_reservations(
        &self,
        tenant_id: &str,
        active_only: bool,
    ) -> GovernanceResult<Vec<QuotaReservationDto>> {
        let rows = if active_only {
            sqlx::query(
                "SELECT reservation_id, tenant_id, dimension, amount, resource_ref, idempotency_key, state, lease_expires_at_ms, created_at_ms \
                 FROM quota_reservations WHERE tenant_id = $1 AND state = 'active' AND lease_expires_at_ms > $2 \
                 ORDER BY created_at_ms DESC LIMIT 200",
            )
            .bind(tenant_id)
            .bind(now_ms())
            .fetch_all(&self.pool)
            .await
            .map_err(|e| pg_err("list active reservations", e))?
        } else {
            sqlx::query(
                "SELECT reservation_id, tenant_id, dimension, amount, resource_ref, idempotency_key, state, lease_expires_at_ms, created_at_ms \
                 FROM quota_reservations WHERE tenant_id = $1 ORDER BY created_at_ms DESC LIMIT 200",
            )
            .bind(tenant_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| pg_err("list reservations", e))?
        };
        Ok(rows.into_iter().map(row_to_reservation).collect())
    }

    async fn reap_expired_reservations(&self, current_ms: i64) -> GovernanceResult<u64> {
        let res = sqlx::query(
            "UPDATE quota_reservations SET state = 'expired', updated_at_ms = $1 \
             WHERE state = 'active' AND lease_expires_at_ms <= $1",
        )
        .bind(current_ms)
        .execute(&self.pool)
        .await
        .map_err(|e| pg_err("reap expired reservations", e))?;
        Ok(res.rows_affected())
    }

    async fn record_usage(&self, input: RecordUsageInput) -> GovernanceResult<UsageLedgerEventDto> {
        if input.idempotency_key.trim().is_empty() {
            return Err(GovernanceError::Validation(
                "usage ledger idempotency_key must be non-empty".into(),
            ));
        }
        let now = now_ms();
        let event_id = format!("use_{}", Uuid::new_v4().simple());
        let bucket = now.div_euclid(HOUR_MS) * HOUR_MS;
        let mut tx = self.pool.begin().await.map_err(|e| pg_err("begin tx", e))?;
        let inserted = sqlx::query(
            "INSERT INTO usage_ledger_events (event_id, tenant_id, user_id, session_id, dimension, delta, unit, provider_id, model_id, resource_ref, idempotency_key, recorded_at_ms) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) \
             ON CONFLICT (idempotency_key) DO NOTHING",
        )
        .bind(&event_id)
        .bind(&input.tenant_id)
        .bind(&input.user_id)
        .bind(&input.session_id)
        .bind(input.dimension.as_str())
        .bind(input.delta)
        .bind(&input.unit)
        .bind(&input.provider_id)
        .bind(&input.model_id)
        .bind(&input.resource_ref)
        .bind(&input.idempotency_key)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|e| pg_err("insert usage_ledger_events", e))?;
        if inserted.rows_affected() > 0 {
            sqlx::query(
                "INSERT INTO usage_rollups_hourly (tenant_id, dimension, bucket_start_ms, total_delta, updated_at_ms) \
                 VALUES ($1, $2, $3, $4, $5) \
                 ON CONFLICT (tenant_id, dimension, bucket_start_ms) \
                 DO UPDATE SET total_delta = usage_rollups_hourly.total_delta + EXCLUDED.total_delta, updated_at_ms = EXCLUDED.updated_at_ms",
            )
            .bind(&input.tenant_id)
            .bind(input.dimension.as_str())
            .bind(bucket)
            .bind(input.delta)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|e| pg_err("upsert usage_rollups_hourly", e))?;
            tx.commit().await.map_err(|e| pg_err("commit usage", e))?;
            return Ok(UsageLedgerEventDto {
                event_id,
                tenant_id: input.tenant_id,
                user_id: input.user_id,
                session_id: input.session_id,
                dimension: input.dimension,
                delta: input.delta,
                unit: input.unit,
                provider_id: input.provider_id,
                model_id: input.model_id,
                resource_ref: input.resource_ref,
                idempotency_key: input.idempotency_key,
                recorded_at_ms: now,
            });
        }
        let existing = sqlx::query(
            "SELECT event_id, tenant_id, user_id, session_id, dimension, delta, unit, provider_id, model_id, resource_ref, idempotency_key, recorded_at_ms \
             FROM usage_ledger_events WHERE idempotency_key = $1",
        )
        .bind(&input.idempotency_key)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| pg_err("select usage_ledger_events", e))?
        .map(row_to_usage_event)
        .ok_or_else(|| {
            GovernanceError::Conflict(
                "idempotency_key conflicted with a concurrent usage submission".into(),
            )
        })?;
        if !usage_event_matches_input(&existing, &input) {
            let _ = tx.rollback().await;
            return Err(GovernanceError::Conflict(
                "idempotency_key already used with different usage parameters".into(),
            ));
        }
        tx.commit()
            .await
            .map_err(|e| pg_err("commit usage replay", e))?;
        Ok(existing)
    }

    async fn list_usage_ledger(
        &self,
        tenant_id: &str,
        limit: usize,
    ) -> GovernanceResult<Vec<UsageLedgerEventDto>> {
        let rows = sqlx::query(
            "SELECT event_id, tenant_id, user_id, session_id, dimension, delta, unit, provider_id, model_id, resource_ref, idempotency_key, recorded_at_ms \
             FROM usage_ledger_events WHERE tenant_id = $1 ORDER BY recorded_at_ms DESC LIMIT $2",
        )
        .bind(tenant_id)
        .bind(limit.clamp(1, 500) as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| pg_err("list usage_ledger_events", e))?;
        Ok(rows.into_iter().map(row_to_usage_event).collect())
    }

    async fn summarize_usage(&self, tenant_id: &str) -> GovernanceResult<TenantUsageSummaryDto> {
        self.summarize_usage_at(tenant_id, now_ms()).await
    }

    async fn count_active_reservations_all(&self) -> GovernanceResult<u64> {
        let cnt: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM quota_reservations WHERE state = 'active' AND lease_expires_at_ms > $1",
        )
        .bind(now_ms())
        .fetch_one(&self.pool)
        .await
        .map_err(|e| pg_err("count active reservations", e))?;
        Ok(cnt.max(0) as u64)
    }
}
