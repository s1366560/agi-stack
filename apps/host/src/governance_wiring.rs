//! PostgreSQL-backed governance guard wired into `agistack-host` in Cloud PG mode.
//!
//! Enforces tenant suspension (`tenants.status != 'active'` or missing tenant) across HTTP/WS
//! API routes and authoritative, renewable `concurrent_turns` quota reservations inside
//! [`HarnessRuntime`] against the shared PostgreSQL governance tables
//! (`0014_saas_admin_governance.sql`) without duplicating identity or quota logic.

use std::sync::Arc;

use agistack_admin_contracts::{
    AdminTenantStatus, PlatformAuditAccessKind, PlatformAuditOutcome, QuotaDimension,
    QuotaReservationState,
};
use agistack_api::metrics::{GovernanceDenialReason, HostMetrics, QuotaDimensionLabel};
use agistack_api::{
    ApiQuotaDimension, GovernanceDenial, HostAuditAccessKind, HostAuditOutcome,
    HostPlatformAuditEvent, HostPlatformAuditSink, TenantGovernanceGuard, VerifiedPrincipalAccess,
};
use agistack_harness::runtime::{
    HarnessRuntime, ModelTokenUsageRecord, TurnQuotaLease, TurnQuotaPort, TurnQuotaRejection,
};
use agistack_runtime::PrincipalContext;
use agistack_saas_governance::{
    DataPlaneAccessVerdict, GovernanceError, NewAuditEvent, PgPlatformAuditStore,
    PgPlatformAuthStore, PgQuotaLedger, PlatformAuditStore, PlatformAuthStore, QuotaLedger,
    RecordUsageInput, ReserveOutcome, ReserveQuotaInput, DEFAULT_RESERVATION_TTL_MS,
    DEFAULT_SHORT_RESERVATION_TTL_MS,
};
use agistack_storage_pg::PgStore;
use async_trait::async_trait;

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn default_count_cache_tokens() -> bool {
    std::env::var("AGISTACK_QUOTA_COUNT_CACHE_TOKENS")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

fn map_api_dimension(dim: ApiQuotaDimension) -> QuotaDimension {
    match dim {
        ApiQuotaDimension::Members => QuotaDimension::Members,
        ApiQuotaDimension::ApiKeys => QuotaDimension::ApiKeys,
        ApiQuotaDimension::UiLeases => QuotaDimension::UiLeases,
    }
}

fn map_metric_dimension(dim: QuotaDimension) -> QuotaDimensionLabel {
    QuotaDimensionLabel::from_str_lossy(dim.as_str())
}

/// Authoritative Cloud PG governance guard shared by all `agistack-host` replicas,
/// serving HTTP/WS tenant status + host quota gates, Harness session/turn/token admission,
/// and D-4 monthly model token metering.
#[derive(Clone)]
pub struct PgTenantGovernanceGuard {
    auth: PgPlatformAuthStore,
    quota: PgQuotaLedger,
    count_cache_tokens: bool,
    metrics: Option<Arc<HostMetrics>>,
}

impl PgTenantGovernanceGuard {
    pub fn new(pg: &PgStore) -> Arc<Self> {
        let pool = pg.pool().clone();
        Arc::new(Self {
            auth: PgPlatformAuthStore::new(pool.clone()),
            quota: PgQuotaLedger::new(pool),
            count_cache_tokens: false,
            metrics: None,
        })
    }

    pub fn from_pg(pg: &PgStore) -> Arc<dyn TenantGovernanceGuard> {
        Self::new(pg)
    }

    /// Return a cloned guard with `count_cache_tokens` explicitly configured (default: `false`).
    pub fn with_count_cache_tokens(&self, enabled: bool) -> Arc<Self> {
        let mut cloned = self.clone();
        cloned.count_cache_tokens = enabled;
        Arc::new(cloned)
    }

    /// Return a cloned guard wired to shared Host Prometheus metrics.
    pub fn with_metrics(&self, metrics: Option<Arc<HostMetrics>>) -> Arc<Self> {
        let mut cloned = self.clone();
        cloned.metrics = metrics;
        Arc::new(cloned)
    }

    async fn check_tenant_active(&self, tenant_id: &str) -> Result<(), TurnQuotaRejection> {
        match self.auth.get_tenant(tenant_id).await {
            Ok(Some(t)) if t.status != AdminTenantStatus::Active => {
                Err(TurnQuotaRejection::TenantSuspended(format!(
                    "tenant '{tenant_id}' is {}",
                    t.status.as_str()
                )))
            }
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(TurnQuotaRejection::TenantSuspended(format!(
                "tenant '{tenant_id}' is unavailable"
            ))),
            Err(err) => Err(TurnQuotaRejection::Unavailable(format!(
                "tenant status check failed: {err}"
            ))),
        }
    }

    fn record_turn_quota_metric(&self, dimension: QuotaDimension, rej: &TurnQuotaRejection) {
        let Some(ref m) = self.metrics else {
            return;
        };
        match rej {
            TurnQuotaRejection::TenantSuspended(_) => {
                m.record_governance_denial(GovernanceDenialReason::TenantSuspended);
            }
            TurnQuotaRejection::QuotaExceeded { .. } => {
                m.record_governance_denial(GovernanceDenialReason::QuotaExceeded);
                m.record_quota_denial(map_metric_dimension(dimension));
            }
            TurnQuotaRejection::LeaseLost(_) | TurnQuotaRejection::Unavailable(_) => {
                m.record_governance_denial(GovernanceDenialReason::Unavailable);
            }
        }
    }

    fn map_turn_rejection_to_denial(rej: TurnQuotaRejection) -> GovernanceDenial {
        match rej {
            TurnQuotaRejection::TenantSuspended(m) => GovernanceDenial::TenantSuspended(m),
            TurnQuotaRejection::QuotaExceeded { message, .. } => {
                GovernanceDenial::QuotaExceeded(message)
            }
            TurnQuotaRejection::LeaseLost(m) | TurnQuotaRejection::Unavailable(m) => {
                GovernanceDenial::Unavailable(m)
            }
        }
    }

    fn map_quota_error(tenant_id: &str, err: GovernanceError) -> TurnQuotaRejection {
        match err {
            GovernanceError::NotFound(_) => {
                TurnQuotaRejection::TenantSuspended(format!("tenant '{tenant_id}' is unavailable"))
            }
            GovernanceError::QuotaExceeded {
                tenant_id,
                dimension,
                current,
                requested,
                limit,
            } => TurnQuotaRejection::QuotaExceeded {
                message: format!(
                    "tenant '{tenant_id}' exceeded '{}' quota (current={current}, requested={requested}, limit={limit})",
                    dimension.as_str()
                ),
                limit,
            },
            GovernanceError::Conflict(msg) => TurnQuotaRejection::LeaseLost(msg),
            other => TurnQuotaRejection::Unavailable(format!("quota operation failed: {other}")),
        }
    }
}

/// Attach PostgreSQL-backed authoritative [`TurnQuotaPort`] to [`HarnessRuntime`] in Cloud PG mode.
pub fn maybe_attach_turn_quota(
    builder: HarnessRuntime,
    pg: Option<&PgStore>,
    metrics: Option<Arc<HostMetrics>>,
) -> HarnessRuntime {
    match pg {
        Some(store) => builder.with_turn_quota(
            PgTenantGovernanceGuard::new(store)
                .with_count_cache_tokens(default_count_cache_tokens())
                .with_metrics(metrics),
        ),
        None => builder,
    }
}

#[async_trait]
impl TenantGovernanceGuard for PgTenantGovernanceGuard {
    async fn ensure_tenant_active(&self, tenant_id: &str) -> Result<(), GovernanceDenial> {
        self.check_tenant_active(tenant_id)
            .await
            .map_err(Self::map_turn_rejection_to_denial)
    }

    async fn record_login_session(
        &self,
        session_id: &str,
        user_id: &str,
        tenant_id: &str,
        token_hash: &str,
        expires_at_ms: i64,
    ) -> Result<(), GovernanceDenial> {
        self.auth
            .create_session_with_id(session_id, user_id, tenant_id, token_hash, expires_at_ms)
            .await
            .map(|_| ())
            .map_err(|err| {
                GovernanceDenial::Unavailable(format!("session persistence failed: {err}"))
            })
    }

    async fn revoke_login_session(&self, session_id: &str) -> Result<bool, GovernanceDenial> {
        self.auth.revoke_session(session_id).await.map_err(|err| {
            GovernanceDenial::Unavailable(format!("session revocation failed: {err}"))
        })
    }

    async fn verify_principal_access(
        &self,
        principal: &PrincipalContext,
        session_id: Option<&str>,
    ) -> Result<VerifiedPrincipalAccess, GovernanceDenial> {
        match self
            .auth
            .verify_data_plane_access(
                &principal.user_id,
                &principal.tenant_id,
                session_id,
                &principal.auth_method,
                Some(principal.role.as_str()),
            )
            .await
        {
            Ok(DataPlaneAccessVerdict::Allowed {
                is_platform_superadmin,
            }) => Ok(VerifiedPrincipalAccess {
                is_platform_superadmin,
            }),
            Ok(DataPlaneAccessVerdict::TenantSuspended(msg)) => {
                Err(GovernanceDenial::TenantSuspended(msg))
            }
            Ok(DataPlaneAccessVerdict::SessionRevoked(msg)) => {
                Err(GovernanceDenial::SessionRevoked(msg))
            }
            Ok(DataPlaneAccessVerdict::UserInactive(msg)) => {
                Err(GovernanceDenial::UserInactive(msg))
            }
            Err(err) => Err(GovernanceDenial::Unavailable(format!(
                "principal governance verification failed: {err}"
            ))),
        }
    }

    async fn reserve_api_quota(
        &self,
        tenant_id: &str,
        dimension: ApiQuotaDimension,
        amount: u64,
        resource_ref: &str,
        idempotency_key: &str,
    ) -> Result<Option<String>, GovernanceDenial> {
        self.check_tenant_active(tenant_id)
            .await
            .map_err(Self::map_turn_rejection_to_denial)?;
        let res = self
            .quota
            .reserve(ReserveQuotaInput {
                tenant_id: tenant_id.to_string(),
                dimension: map_api_dimension(dimension),
                amount: amount.max(1),
                resource_ref: resource_ref.to_string(),
                idempotency_key: idempotency_key.to_string(),
                ttl_ms: DEFAULT_SHORT_RESERVATION_TTL_MS,
            })
            .await
            .map_err(|e| Self::map_turn_rejection_to_denial(Self::map_quota_error(tenant_id, e)))?;
        let (ReserveOutcome::Reserved(r) | ReserveOutcome::IdempotentReplay(r)) = res;
        Ok(Some(r.reservation_id))
    }

    async fn commit_api_quota(&self, reservation_id: &str) -> Result<(), GovernanceDenial> {
        self.quota
            .commit_reservation(reservation_id)
            .await
            .map(|_| ())
            .map_err(|e| GovernanceDenial::Unavailable(format!("quota commit failed: {e}")))
    }

    async fn release_api_quota(&self, reservation_id: &str) {
        let _ = self.quota.release_reservation(reservation_id).await;
    }
}

#[async_trait]
impl TurnQuotaPort for PgTenantGovernanceGuard {
    async fn reserve_turn(
        &self,
        tenant_id: &str,
        resource_ref: &str,
        idempotency_key: &str,
        ttl_ms: i64,
    ) -> Result<TurnQuotaLease, TurnQuotaRejection> {
        if let Err(rej) = self.check_tenant_active(tenant_id).await {
            self.record_turn_quota_metric(QuotaDimension::ConcurrentTurns, &rej);
            return Err(rej);
        }
        let effective_ttl = if ttl_ms <= 0 {
            DEFAULT_RESERVATION_TTL_MS
        } else {
            ttl_ms
        };
        match self
            .quota
            .reserve(ReserveQuotaInput {
                tenant_id: tenant_id.to_string(),
                dimension: QuotaDimension::ConcurrentTurns,
                amount: 1,
                resource_ref: resource_ref.to_string(),
                idempotency_key: idempotency_key.to_string(),
                ttl_ms: effective_ttl,
            })
            .await
        {
            Ok(ReserveOutcome::Reserved(r) | ReserveOutcome::IdempotentReplay(r)) => {
                // Never treat a historical settled/released/expired reservation receipt
                // as currently valid authorization.
                if r.state != QuotaReservationState::Active || r.lease_expires_at_ms <= now_ms() {
                    let rej = TurnQuotaRejection::LeaseLost(format!(
                        "reservation '{}' is no longer active",
                        r.reservation_id
                    ));
                    self.record_turn_quota_metric(QuotaDimension::ConcurrentTurns, &rej);
                    return Err(rej);
                }
                Ok(TurnQuotaLease {
                    reservation_id: r.reservation_id,
                    lease_expires_at_ms: r.lease_expires_at_ms,
                })
            }
            Err(err) => {
                let rej = Self::map_quota_error(tenant_id, err);
                self.record_turn_quota_metric(QuotaDimension::ConcurrentTurns, &rej);
                Err(rej)
            }
        }
    }

    async fn renew_turn_reservation(
        &self,
        tenant_id: &str,
        reservation_id: &str,
        ttl_ms: i64,
    ) -> Result<TurnQuotaLease, TurnQuotaRejection> {
        self.check_tenant_active(tenant_id).await?;
        match self.quota.renew_reservation(reservation_id, ttl_ms).await {
            Ok(r)
                if r.state == QuotaReservationState::Active && r.lease_expires_at_ms > now_ms() =>
            {
                Ok(TurnQuotaLease {
                    reservation_id: r.reservation_id,
                    lease_expires_at_ms: r.lease_expires_at_ms,
                })
            }
            Ok(r) => Err(TurnQuotaRejection::LeaseLost(format!(
                "renewed reservation '{}' is not active",
                r.reservation_id
            ))),
            Err(GovernanceError::Conflict(msg) | GovernanceError::NotFound(msg)) => {
                Err(TurnQuotaRejection::LeaseLost(msg))
            }
            Err(err) => Err(TurnQuotaRejection::Unavailable(format!(
                "quota renewal failed: {err}"
            ))),
        }
    }

    async fn release_turn_reservation(&self, reservation_id: &str) {
        let _ = self.quota.release_reservation(reservation_id).await;
    }

    async fn reserve_session(
        &self,
        tenant_id: &str,
        session_id: &str,
        idempotency_key: &str,
    ) -> Result<Option<String>, TurnQuotaRejection> {
        if let Err(rej) = self.check_tenant_active(tenant_id).await {
            self.record_turn_quota_metric(QuotaDimension::Sessions, &rej);
            return Err(rej);
        }
        let res = self
            .quota
            .reserve(ReserveQuotaInput {
                tenant_id: tenant_id.to_string(),
                dimension: QuotaDimension::Sessions,
                amount: 1,
                resource_ref: format!("session/{session_id}"),
                idempotency_key: idempotency_key.to_string(),
                ttl_ms: DEFAULT_SHORT_RESERVATION_TTL_MS,
            })
            .await
            .map_err(|err| {
                let rej = Self::map_quota_error(tenant_id, err);
                self.record_turn_quota_metric(QuotaDimension::Sessions, &rej);
                rej
            })?;
        let (ReserveOutcome::Reserved(r) | ReserveOutcome::IdempotentReplay(r)) = res;
        Ok(Some(r.reservation_id))
    }

    async fn commit_quota_reservation(
        &self,
        reservation_id: &str,
    ) -> Result<(), TurnQuotaRejection> {
        self.quota
            .commit_reservation(reservation_id)
            .await
            .map(|_| ())
            .map_err(|err| TurnQuotaRejection::Unavailable(format!("quota commit failed: {err}")))
    }

    async fn release_quota_reservation(&self, reservation_id: &str) {
        let _ = self.quota.release_reservation(reservation_id).await;
    }

    async fn check_monthly_token_budget(&self, tenant_id: &str) -> Result<(), TurnQuotaRejection> {
        if let Err(rej) = self.check_tenant_active(tenant_id).await {
            self.record_turn_quota_metric(QuotaDimension::MonthlyModelTokens, &rej);
            return Err(rej);
        }
        let policy = self
            .quota
            .get_policy(tenant_id)
            .await
            .map_err(|err| Self::map_quota_error(tenant_id, err))?;
        let Some(limit) = policy.limits.max_monthly_model_tokens else {
            return Ok(());
        };
        let used = self
            .quota
            .current_dimension_usage(tenant_id, QuotaDimension::MonthlyModelTokens)
            .await
            .map_err(|err| Self::map_quota_error(tenant_id, err))?;
        if used >= limit {
            if policy.enforcement_mode.eq_ignore_ascii_case("audit_only") {
                tracing::warn!(
                    tenant_id,
                    used,
                    limit,
                    "monthly_model_tokens quota exceeded in audit_only mode; allowing step"
                );
                return Ok(());
            }
            let rej = TurnQuotaRejection::QuotaExceeded {
                message: format!(
                    "tenant '{tenant_id}' exceeded 'monthly_model_tokens' quota (used={used}, limit={limit})"
                ),
                limit,
            };
            self.record_turn_quota_metric(QuotaDimension::MonthlyModelTokens, &rej);
            return Err(rej);
        }
        Ok(())
    }

    async fn record_model_token_usage(
        &self,
        record: ModelTokenUsageRecord,
    ) -> Result<(), TurnQuotaRejection> {
        let mut billable = record.input_tokens.saturating_add(record.output_tokens);
        if self.count_cache_tokens {
            billable = billable
                .saturating_add(record.cache_read_tokens)
                .saturating_add(record.cache_creation_tokens);
        }
        if billable == 0 {
            return Ok(());
        }
        let delta = i64::try_from(billable).unwrap_or(i64::MAX);
        self.quota
            .record_usage(RecordUsageInput {
                tenant_id: record.tenant_id.clone(),
                user_id: record.user_id,
                session_id: Some(record.session_id),
                dimension: QuotaDimension::MonthlyModelTokens,
                delta,
                unit: "tokens".to_string(),
                provider_id: Some(record.provider_id),
                model_id: Some(record.model_id),
                resource_ref: record.resource_ref,
                idempotency_key: record.idempotency_key,
            })
            .await
            .map(|_| ())
            .map_err(|err| Self::map_quota_error(&record.tenant_id, err))
    }
}

/// PostgreSQL-backed durable [`HostPlatformAuditSink`] persisting Host API write audit
/// records into `platform_audit_events` in Cloud PG mode.
#[derive(Clone)]
pub struct PgHostPlatformAuditSink {
    store: PgPlatformAuditStore,
}

impl PgHostPlatformAuditSink {
    pub fn from_pg(pg: &PgStore) -> Arc<dyn HostPlatformAuditSink> {
        Arc::new(Self {
            store: PgPlatformAuditStore::new(pg.pool().clone()),
        })
    }
}

#[async_trait]
impl HostPlatformAuditSink for PgHostPlatformAuditSink {
    async fn record(&self, event: HostPlatformAuditEvent) -> Result<(), String> {
        let access_kind = match event.access_kind {
            HostAuditAccessKind::Read => PlatformAuditAccessKind::Read,
            HostAuditAccessKind::Write => PlatformAuditAccessKind::Write,
        };
        let outcome = match event.outcome {
            HostAuditOutcome::Allowed => PlatformAuditOutcome::Allowed,
            HostAuditOutcome::Denied => PlatformAuditOutcome::Denied,
            HostAuditOutcome::Failed => PlatformAuditOutcome::Failed,
        };
        self.store
            .record(NewAuditEvent {
                trace_id: event.trace_id,
                actor_user_id: event.actor_user_id,
                actor_role: event.actor_role,
                actor_tenant_id: event.actor_tenant_id,
                target_tenant_id: event.target_tenant_id,
                action: event.action,
                resource_type: event.resource_type,
                resource_id: event.resource_id,
                access_kind,
                outcome,
                reason: event.reason,
                summary: event.summary,
            })
            .await
            .map(|_| ())
            .map_err(|err| err.to_string())
    }
}

#[cfg(test)]
#[path = "governance_wiring_tests.rs"]
mod tests;
