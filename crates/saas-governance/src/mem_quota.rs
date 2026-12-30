//! In-memory authoritative [`QuotaLedger`] implementation for deterministic unit tests
//! and loopback synthetic admin mode.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use agistack_admin_contracts::{
    QuotaDimension, QuotaReservationDto, QuotaReservationState, TenantQuotaLimitsDto,
    TenantQuotaPolicyDto, TenantUsageSummaryDto, UsageLedgerEventDto,
};
use async_trait::async_trait;
use uuid::Uuid;

use crate::error::{now_ms, GovernanceError, GovernanceResult};
use crate::quota::{
    base_usage_for_dimension, build_usage_summary, limit_for_dimension, reservation_matches_input,
    usage_event_matches_input, AuthoritativeCounters, QuotaLedger, RecordUsageInput,
    ReserveOutcome, ReserveQuotaInput, DEFAULT_RESERVATION_TTL_MS, THIRTY_DAYS_MS,
};

#[derive(Default)]
pub(crate) struct MemQuotaState {
    pub(crate) policies: BTreeMap<String, TenantQuotaPolicyDto>,
    pub(crate) reservations: BTreeMap<String, QuotaReservationDto>,
    pub(crate) idempotency_to_res: BTreeMap<String, String>,
    pub(crate) ledger: Vec<UsageLedgerEventDto>,
    pub(crate) idempotency_to_event: BTreeMap<String, UsageLedgerEventDto>,
    pub(crate) counters: BTreeMap<String, AuthoritativeCounters>,
}

impl MemQuotaState {
    /// Returns authoritative counters for `tenant_id` at `now`, combining any injected
    /// synthetic baseline with the signed rolling 30-day sum of recorded token ledger events.
    fn effective_counters_at(&self, tenant_id: &str, now: i64) -> AuthoritativeCounters {
        let mut counters = self.counters.get(tenant_id).cloned().unwrap_or_default();
        let window_start = now.saturating_sub(THIRTY_DAYS_MS);
        let mut signed_total = i128::from(counters.monthly_model_tokens);
        for ev in &self.ledger {
            if ev.tenant_id == tenant_id
                && ev.dimension == QuotaDimension::MonthlyModelTokens
                && ev.recorded_at_ms >= window_start
            {
                signed_total = signed_total.saturating_add(i128::from(ev.delta));
            }
        }
        counters.monthly_model_tokens = signed_total.clamp(0, i128::from(u64::MAX)) as u64;
        counters
    }
}

/// Thread-safe in-memory [`QuotaLedger`] with strict mutex serialization for deterministic tests
/// and loopback synthetic admin mode.
#[derive(Clone, Default)]
pub struct InMemoryQuotaLedger {
    pub(crate) state: Arc<Mutex<MemQuotaState>>,
}

impl InMemoryQuotaLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_counters(&self, tenant_id: &str, counters: AuthoritativeCounters) {
        if let Ok(mut guard) = self.state.lock() {
            guard.counters.insert(tenant_id.to_string(), counters);
        }
    }

    pub fn default_policy(tenant_id: &str) -> TenantQuotaPolicyDto {
        TenantQuotaPolicyDto {
            tenant_id: tenant_id.to_string(),
            revision: 0,
            enforcement_mode: "enforce".to_string(),
            limits: TenantQuotaLimitsDto::default(),
            updated_by: "system".to_string(),
            updated_at_ms: 0,
        }
    }
}

fn state_label(state: QuotaReservationState) -> &'static str {
    match state {
        QuotaReservationState::Active => "active",
        QuotaReservationState::Committed => "committed",
        QuotaReservationState::Released => "released",
        QuotaReservationState::Expired => "expired",
    }
}

#[async_trait]
impl QuotaLedger for InMemoryQuotaLedger {
    async fn get_policy(&self, tenant_id: &str) -> GovernanceResult<TenantQuotaPolicyDto> {
        let guard = self
            .state
            .lock()
            .map_err(|_| GovernanceError::Storage("quota lock poisoned".into()))?;
        Ok(guard
            .policies
            .get(tenant_id)
            .cloned()
            .unwrap_or_else(|| Self::default_policy(tenant_id)))
    }

    async fn list_policies(&self) -> GovernanceResult<Vec<TenantQuotaPolicyDto>> {
        let guard = self
            .state
            .lock()
            .map_err(|_| GovernanceError::Storage("quota lock poisoned".into()))?;
        Ok(guard.policies.values().cloned().collect())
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
        let mut guard = self
            .state
            .lock()
            .map_err(|_| GovernanceError::Storage("quota lock poisoned".into()))?;
        let current_rev = guard
            .policies
            .get(tenant_id)
            .map(|p| p.revision)
            .unwrap_or(0);
        if current_rev != expected_revision {
            return Err(GovernanceError::Conflict(format!(
                "quota policy revision mismatch for tenant '{tenant_id}': expected {expected_revision}, actual {current_rev}"
            )));
        }
        let next = TenantQuotaPolicyDto {
            tenant_id: tenant_id.to_string(),
            revision: current_rev + 1,
            enforcement_mode: mode,
            limits,
            updated_by: actor.to_string(),
            updated_at_ms: now_ms(),
        };
        guard.policies.insert(tenant_id.to_string(), next.clone());
        Ok(next)
    }

    async fn reserve(&self, input: ReserveQuotaInput) -> GovernanceResult<ReserveOutcome> {
        if input.idempotency_key.trim().is_empty() {
            return Err(GovernanceError::Validation(
                "idempotency_key must be non-empty".into(),
            ));
        }
        i64::try_from(input.amount).map_err(|_| {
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
        let mut guard = self
            .state
            .lock()
            .map_err(|_| GovernanceError::Storage("quota lock poisoned".into()))?;

        let now = now_ms();
        if let Some(existing_id) = guard
            .idempotency_to_res
            .get(&input.idempotency_key)
            .cloned()
        {
            if let Some(existing) = guard.reservations.get_mut(&existing_id) {
                if !reservation_matches_input(existing, &input) {
                    return Err(GovernanceError::Conflict(
                        "idempotency_key already used with different reservation parameters".into(),
                    ));
                }
                if existing.state == QuotaReservationState::Active
                    && existing.lease_expires_at_ms <= now
                {
                    existing.state = QuotaReservationState::Expired;
                }
                if existing.state == QuotaReservationState::Active {
                    return Ok(ReserveOutcome::IdempotentReplay(existing.clone()));
                }
                return Err(GovernanceError::Conflict(format!(
                    "idempotency_key '{}' refers to a '{}' reservation and cannot be replayed",
                    input.idempotency_key,
                    state_label(existing.state)
                )));
            }
        }

        for res in guard.reservations.values_mut() {
            if res.state == QuotaReservationState::Active && res.lease_expires_at_ms <= now {
                res.state = QuotaReservationState::Expired;
            }
        }

        let policy = guard
            .policies
            .get(&input.tenant_id)
            .cloned()
            .unwrap_or_else(|| Self::default_policy(&input.tenant_id));
        let counters = guard.effective_counters_at(&input.tenant_id, now);

        let active_reserved: u64 = guard
            .reservations
            .values()
            .filter(|r| {
                r.tenant_id == input.tenant_id
                    && r.dimension == input.dimension
                    && r.state == QuotaReservationState::Active
            })
            .map(|r| r.amount)
            .sum();

        let base_used = base_usage_for_dimension(&counters, input.dimension);
        let current = base_used.saturating_add(active_reserved);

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
        let dto = QuotaReservationDto {
            reservation_id: format!("qres_{}", Uuid::new_v4().simple()),
            tenant_id: input.tenant_id,
            dimension: input.dimension,
            amount: input.amount,
            resource_ref: input.resource_ref,
            idempotency_key: input.idempotency_key.clone(),
            state: QuotaReservationState::Active,
            lease_expires_at_ms: now.saturating_add(ttl),
            created_at_ms: now,
        };
        guard
            .idempotency_to_res
            .insert(input.idempotency_key, dto.reservation_id.clone());
        guard
            .reservations
            .insert(dto.reservation_id.clone(), dto.clone());
        Ok(ReserveOutcome::Reserved(dto))
    }

    async fn commit_reservation(
        &self,
        reservation_id: &str,
    ) -> GovernanceResult<QuotaReservationDto> {
        let now = now_ms();
        let mut guard = self
            .state
            .lock()
            .map_err(|_| GovernanceError::Storage("quota lock poisoned".into()))?;
        let res = guard
            .reservations
            .get_mut(reservation_id)
            .ok_or_else(|| GovernanceError::NotFound(format!("reservation '{reservation_id}'")))?;
        match res.state {
            QuotaReservationState::Active if res.lease_expires_at_ms > now => {
                res.state = QuotaReservationState::Committed;
                Ok(res.clone())
            }
            QuotaReservationState::Active => {
                res.state = QuotaReservationState::Expired;
                Err(GovernanceError::Conflict(format!(
                    "reservation '{reservation_id}' expired and cannot be committed"
                )))
            }
            QuotaReservationState::Committed => Ok(res.clone()),
            QuotaReservationState::Released | QuotaReservationState::Expired => {
                Err(GovernanceError::Conflict(format!(
                    "reservation '{reservation_id}' is '{}' and cannot be committed",
                    state_label(res.state)
                )))
            }
        }
    }

    async fn release_reservation(
        &self,
        reservation_id: &str,
    ) -> GovernanceResult<QuotaReservationDto> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| GovernanceError::Storage("quota lock poisoned".into()))?;
        let res = guard
            .reservations
            .get_mut(reservation_id)
            .ok_or_else(|| GovernanceError::NotFound(format!("reservation '{reservation_id}'")))?;
        if res.state == QuotaReservationState::Active {
            res.state = QuotaReservationState::Released;
        }
        Ok(res.clone())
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
        let mut guard = self
            .state
            .lock()
            .map_err(|_| GovernanceError::Storage("quota lock poisoned".into()))?;
        let res = guard
            .reservations
            .get_mut(reservation_id)
            .ok_or_else(|| GovernanceError::NotFound(format!("reservation '{reservation_id}'")))?;
        if res.state != QuotaReservationState::Active {
            return Err(GovernanceError::Conflict(format!(
                "reservation '{reservation_id}' is '{}' and cannot be renewed",
                state_label(res.state)
            )));
        }
        if res.lease_expires_at_ms <= now {
            res.state = QuotaReservationState::Expired;
            return Err(GovernanceError::Conflict(format!(
                "reservation '{reservation_id}' expired and cannot be renewed"
            )));
        }
        res.lease_expires_at_ms = now.saturating_add(ttl);
        Ok(res.clone())
    }

    async fn list_reservations(
        &self,
        tenant_id: &str,
        active_only: bool,
    ) -> GovernanceResult<Vec<QuotaReservationDto>> {
        let guard = self
            .state
            .lock()
            .map_err(|_| GovernanceError::Storage("quota lock poisoned".into()))?;
        let now = now_ms();
        let mut out: Vec<QuotaReservationDto> = guard
            .reservations
            .values()
            .filter(|r| {
                r.tenant_id == tenant_id
                    && (!active_only
                        || (r.state == QuotaReservationState::Active
                            && r.lease_expires_at_ms > now))
            })
            .cloned()
            .collect();
        out.sort_by_key(|a| std::cmp::Reverse(a.created_at_ms));
        Ok(out)
    }

    async fn reap_expired_reservations(&self, current_ms: i64) -> GovernanceResult<u64> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| GovernanceError::Storage("quota lock poisoned".into()))?;
        let mut reaped = 0u64;
        for res in guard.reservations.values_mut() {
            if res.state == QuotaReservationState::Active && res.lease_expires_at_ms <= current_ms {
                res.state = QuotaReservationState::Expired;
                reaped += 1;
            }
        }
        Ok(reaped)
    }

    async fn record_usage(&self, input: RecordUsageInput) -> GovernanceResult<UsageLedgerEventDto> {
        if input.idempotency_key.trim().is_empty() {
            return Err(GovernanceError::Validation(
                "usage ledger idempotency_key must be non-empty".into(),
            ));
        }
        let mut guard = self
            .state
            .lock()
            .map_err(|_| GovernanceError::Storage("quota lock poisoned".into()))?;
        if let Some(existing) = guard.idempotency_to_event.get(&input.idempotency_key) {
            if !usage_event_matches_input(existing, &input) {
                return Err(GovernanceError::Conflict(
                    "idempotency_key already used with different usage parameters".into(),
                ));
            }
            return Ok(existing.clone());
        }
        let dto = UsageLedgerEventDto {
            event_id: format!("use_{}", Uuid::new_v4().simple()),
            tenant_id: input.tenant_id.clone(),
            user_id: input.user_id,
            session_id: input.session_id,
            dimension: input.dimension,
            delta: input.delta,
            unit: input.unit,
            provider_id: input.provider_id,
            model_id: input.model_id,
            resource_ref: input.resource_ref,
            idempotency_key: input.idempotency_key.clone(),
            recorded_at_ms: now_ms(),
        };
        guard
            .idempotency_to_event
            .insert(input.idempotency_key, dto.clone());
        guard.ledger.push(dto.clone());
        Ok(dto)
    }

    async fn list_usage_ledger(
        &self,
        tenant_id: &str,
        limit: usize,
    ) -> GovernanceResult<Vec<UsageLedgerEventDto>> {
        let guard = self
            .state
            .lock()
            .map_err(|_| GovernanceError::Storage("quota lock poisoned".into()))?;
        let mut rows: Vec<UsageLedgerEventDto> = guard
            .ledger
            .iter()
            .filter(|e| e.tenant_id == tenant_id)
            .cloned()
            .collect();
        rows.sort_by_key(|a| std::cmp::Reverse(a.recorded_at_ms));
        rows.truncate(limit.clamp(1, 500));
        Ok(rows)
    }

    async fn summarize_usage(&self, tenant_id: &str) -> GovernanceResult<TenantUsageSummaryDto> {
        let guard = self
            .state
            .lock()
            .map_err(|_| GovernanceError::Storage("quota lock poisoned".into()))?;
        let now = now_ms();
        let policy = guard
            .policies
            .get(tenant_id)
            .cloned()
            .unwrap_or_else(|| Self::default_policy(tenant_id));
        let counters = guard.effective_counters_at(tenant_id, now);
        let mut active_reserved: BTreeMap<QuotaDimension, u64> = BTreeMap::new();
        for res in guard.reservations.values() {
            if res.tenant_id == tenant_id
                && res.state == QuotaReservationState::Active
                && res.lease_expires_at_ms > now
            {
                *active_reserved.entry(res.dimension).or_insert(0) += res.amount;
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

    async fn count_active_reservations_all(&self) -> GovernanceResult<u64> {
        let guard = self
            .state
            .lock()
            .map_err(|_| GovernanceError::Storage("quota lock poisoned".into()))?;
        let now = now_ms();
        let count = guard
            .reservations
            .values()
            .filter(|r| r.state == QuotaReservationState::Active && r.lease_expires_at_ms > now)
            .count() as u64;
        Ok(count)
    }
}
