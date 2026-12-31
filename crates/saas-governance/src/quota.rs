//! Authoritative tenant quota policy, atomic reservation/commit/release/reap engine,
//! and usage ledger shared between Control Plane (`apps/admin-api`) and Data Plane (`apps/host`).

use std::collections::BTreeMap;

use agistack_admin_contracts::{
    ClusterIsolationMode, QuotaDimension, QuotaMeteringSupport, QuotaReservationDto,
    QuotaUsageItemDto, TenantQuotaLimitsDto, TenantQuotaPolicyDto, TenantUsageSummaryDto,
    UsageLedgerEventDto,
};
use async_trait::async_trait;

use crate::error::GovernanceResult;
pub use crate::mem_quota::InMemoryQuotaLedger;

/// Default reservation lease duration (5 minutes) for legacy callers.
pub const DEFAULT_RESERVATION_TTL_MS: i64 = 5 * 60 * 1000;

/// Short-lived reservation TTL (45 seconds) for reserve-then-commit operations
/// and heartbeated turn leases (`P1-S5`).
pub const DEFAULT_SHORT_RESERVATION_TTL_MS: i64 = 45_000;

/// Hard platform cap on active UI leases per tenant (`P0-Q1` / `P0-Q2`).
pub const DEFAULT_UI_LEASE_CAP: u64 = 256;

/// Input for atomically reserving quota units before admitting a resource or workload.
#[derive(Debug, Clone)]
pub struct ReserveQuotaInput {
    pub tenant_id: String,
    pub dimension: QuotaDimension,
    pub amount: u64,
    pub resource_ref: String,
    pub idempotency_key: String,
    pub ttl_ms: i64,
}

/// Outcome of an atomic [`QuotaLedger::reserve`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReserveOutcome {
    Reserved(QuotaReservationDto),
    IdempotentReplay(QuotaReservationDto),
}

/// Input for appending a durable usage event into `usage_ledger_events`.
#[derive(Debug, Clone)]
pub struct RecordUsageInput {
    pub tenant_id: String,
    pub user_id: Option<String>,
    pub session_id: Option<String>,
    pub dimension: QuotaDimension,
    pub delta: i64,
    pub unit: String,
    pub provider_id: Option<String>,
    pub model_id: Option<String>,
    pub resource_ref: String,
    pub idempotency_key: String,
}

/// Authoritative counters collected from storage tables for usage reporting and limit checks.
#[derive(Debug, Clone, Default)]
pub struct AuthoritativeCounters {
    pub members: u64,
    pub api_keys: u64,
    pub sessions: u64,
    pub ui_leases: u64,
    pub spill_bytes: u64,
    pub attachment_bytes: u64,
    pub active_sandboxes: u64,
    pub sandbox_vcpu_millis: u64,
    pub sandbox_memory_mb: u64,
    pub monthly_model_tokens: u64,
    pub isolation_mode: Option<ClusterIsolationMode>,
}

/// Resolve the configured limit for a single [`QuotaDimension`].
///
/// `UiLeases` always enforces at least the platform hard cap of [`DEFAULT_UI_LEASE_CAP`] (`256`).
pub fn limit_for_dimension(limits: &TenantQuotaLimitsDto, dim: QuotaDimension) -> Option<u64> {
    match dim {
        QuotaDimension::Members => limits.max_members,
        QuotaDimension::ApiKeys => limits.max_api_keys,
        QuotaDimension::Sessions => limits.max_sessions,
        QuotaDimension::UiLeases => Some(
            limits
                .max_ui_leases
                .map(|v| v.min(DEFAULT_UI_LEASE_CAP))
                .unwrap_or(DEFAULT_UI_LEASE_CAP),
        ),
        QuotaDimension::ConcurrentTurns => limits.max_concurrent_turns,
        QuotaDimension::ConcurrentSandboxes => limits.max_concurrent_sandboxes,
        QuotaDimension::StorageBytes => limits.max_storage_bytes,
        QuotaDimension::MonthlyModelTokens => limits.max_monthly_model_tokens,
        QuotaDimension::SandboxVcpuMillis => limits.max_sandbox_vcpu_millis,
        QuotaDimension::SandboxMemoryMb => limits.max_sandbox_memory_mb,
        QuotaDimension::ModelCostUsd
        | QuotaDimension::TenantClusterCpuMillis
        | QuotaDimension::TenantClusterMemoryMb => None,
    }
}

/// Build the truthful per-dimension usage summary, explicitly marking unsupported dimensions.
pub fn build_usage_summary(
    tenant_id: &str,
    policy: &TenantQuotaPolicyDto,
    counters: &AuthoritativeCounters,
    active_reserved: &BTreeMap<QuotaDimension, u64>,
    observed_at_ms: i64,
) -> TenantUsageSummaryDto {
    let r = |d: QuotaDimension| *active_reserved.get(&d).unwrap_or(&0);
    let storage_used = counters
        .spill_bytes
        .saturating_add(counters.attachment_bytes);
    let dedicated_note = match counters.isolation_mode {
        Some(ClusterIsolationMode::Dedicated) => {
            "Dedicated cluster physical CPU/memory is governed by Kubernetes ResourceQuota (not yet scraped per tenant)"
        }
        _ => "Shared cluster Pod CPU/memory is physical infrastructure telemetry, not a tenant quota",
    };

    let items = vec![
        QuotaUsageItemDto {
            dimension: QuotaDimension::Members,
            unit: "count".into(),
            support: QuotaMeteringSupport::Authoritative,
            used: Some(counters.members),
            reserved: r(QuotaDimension::Members),
            limit: policy.limits.max_members,
            note: "Authoritative count from memberships".into(),
        },
        QuotaUsageItemDto {
            dimension: QuotaDimension::ApiKeys,
            unit: "count".into(),
            support: QuotaMeteringSupport::Authoritative,
            used: Some(counters.api_keys),
            reserved: r(QuotaDimension::ApiKeys),
            limit: policy.limits.max_api_keys,
            note: "Authoritative active count from api_keys".into(),
        },
        QuotaUsageItemDto {
            dimension: QuotaDimension::Sessions,
            unit: "count".into(),
            support: QuotaMeteringSupport::Authoritative,
            used: Some(counters.sessions),
            reserved: r(QuotaDimension::Sessions),
            limit: policy.limits.max_sessions,
            note: "Authoritative count from session_headers".into(),
        },
        QuotaUsageItemDto {
            dimension: QuotaDimension::UiLeases,
            unit: "count".into(),
            support: QuotaMeteringSupport::Authoritative,
            used: Some(counters.ui_leases),
            reserved: r(QuotaDimension::UiLeases),
            limit: limit_for_dimension(&policy.limits, QuotaDimension::UiLeases),
            note: "Authoritative active count from client_ui_leases (default platform cap 256)"
                .into(),
        },
        QuotaUsageItemDto {
            dimension: QuotaDimension::ConcurrentTurns,
            unit: "concurrency".into(),
            support: QuotaMeteringSupport::Authoritative,
            used: Some(r(QuotaDimension::ConcurrentTurns)),
            reserved: r(QuotaDimension::ConcurrentTurns),
            limit: policy.limits.max_concurrent_turns,
            note: "Authoritative active reservations in quota_reservations".into(),
        },
        QuotaUsageItemDto {
            dimension: QuotaDimension::ConcurrentSandboxes,
            unit: "instances".into(),
            support: QuotaMeteringSupport::Authoritative,
            used: Some(counters.active_sandboxes),
            reserved: r(QuotaDimension::ConcurrentSandboxes),
            limit: policy.limits.max_concurrent_sandboxes,
            note: "Authoritative tenant-attributed instances + in-flight reservations".into(),
        },
        QuotaUsageItemDto {
            dimension: QuotaDimension::StorageBytes,
            unit: "bytes".into(),
            support: QuotaMeteringSupport::Authoritative,
            used: Some(storage_used),
            reserved: r(QuotaDimension::StorageBytes),
            limit: policy.limits.max_storage_bytes,
            note: "Authoritative sum of spill_reservations + tenant-attributed attachments".into(),
        },
        QuotaUsageItemDto {
            dimension: QuotaDimension::MonthlyModelTokens,
            unit: "tokens".into(),
            support: QuotaMeteringSupport::Authoritative,
            used: Some(counters.monthly_model_tokens),
            reserved: r(QuotaDimension::MonthlyModelTokens),
            limit: policy.limits.max_monthly_model_tokens,
            note: "Authoritative rolling 30-day sum from usage_ledger_events".into(),
        },
        QuotaUsageItemDto {
            dimension: QuotaDimension::SandboxVcpuMillis,
            unit: "millicores".into(),
            support: QuotaMeteringSupport::Authoritative,
            used: Some(counters.sandbox_vcpu_millis),
            reserved: r(QuotaDimension::SandboxVcpuMillis),
            limit: policy.limits.max_sandbox_vcpu_millis,
            note: "Authoritative sum of active external sandbox template vCPU specs".into(),
        },
        QuotaUsageItemDto {
            dimension: QuotaDimension::SandboxMemoryMb,
            unit: "MiB".into(),
            support: QuotaMeteringSupport::Authoritative,
            used: Some(counters.sandbox_memory_mb),
            reserved: r(QuotaDimension::SandboxMemoryMb),
            limit: policy.limits.max_sandbox_memory_mb,
            note: "Authoritative sum of active external sandbox template memory specs".into(),
        },
        QuotaUsageItemDto {
            dimension: QuotaDimension::ModelCostUsd,
            unit: "usd".into(),
            support: QuotaMeteringSupport::Unsupported,
            used: None,
            reserved: 0,
            limit: None,
            note: "Unsupported: authoritative USD billing ledger is not enabled".into(),
        },
        QuotaUsageItemDto {
            dimension: QuotaDimension::TenantClusterCpuMillis,
            unit: "millicores".into(),
            support: QuotaMeteringSupport::Unsupported,
            used: None,
            reserved: 0,
            limit: None,
            note: dedicated_note.into(),
        },
        QuotaUsageItemDto {
            dimension: QuotaDimension::TenantClusterMemoryMb,
            unit: "MiB".into(),
            support: QuotaMeteringSupport::Unsupported,
            used: None,
            reserved: 0,
            limit: None,
            note: dedicated_note.into(),
        },
    ];

    TenantUsageSummaryDto {
        tenant_id: tenant_id.to_string(),
        observed_at_ms,
        policy_revision: policy.revision,
        items,
    }
}

/// Authoritative quota policy, reservation, and usage ledger port.
#[async_trait]
pub trait QuotaLedger: Send + Sync {
    async fn get_policy(&self, tenant_id: &str) -> GovernanceResult<TenantQuotaPolicyDto>;

    async fn list_policies(&self) -> GovernanceResult<Vec<TenantQuotaPolicyDto>>;

    async fn upsert_policy(
        &self,
        tenant_id: &str,
        expected_revision: u64,
        enforcement_mode: &str,
        limits: TenantQuotaLimitsDto,
        actor: &str,
    ) -> GovernanceResult<TenantQuotaPolicyDto>;

    async fn reserve(&self, input: ReserveQuotaInput) -> GovernanceResult<ReserveOutcome>;

    async fn commit_reservation(
        &self,
        reservation_id: &str,
    ) -> GovernanceResult<QuotaReservationDto>;

    async fn release_reservation(
        &self,
        reservation_id: &str,
    ) -> GovernanceResult<QuotaReservationDto>;

    async fn renew_reservation(
        &self,
        reservation_id: &str,
        ttl_ms: i64,
    ) -> GovernanceResult<QuotaReservationDto>;

    async fn list_reservations(
        &self,
        tenant_id: &str,
        active_only: bool,
    ) -> GovernanceResult<Vec<QuotaReservationDto>>;

    async fn reap_expired_reservations(&self, current_ms: i64) -> GovernanceResult<u64>;

    async fn record_usage(&self, input: RecordUsageInput) -> GovernanceResult<UsageLedgerEventDto>;

    async fn list_usage_ledger(
        &self,
        tenant_id: &str,
        limit: usize,
    ) -> GovernanceResult<Vec<UsageLedgerEventDto>>;

    async fn summarize_usage(&self, tenant_id: &str) -> GovernanceResult<TenantUsageSummaryDto>;

    async fn count_active_reservations_all(&self) -> GovernanceResult<u64>;
}

pub(crate) const THIRTY_DAYS_MS: i64 = 30 * 24 * 60 * 60 * 1000;

pub(crate) fn base_usage_for_dimension(
    counters: &AuthoritativeCounters,
    dim: QuotaDimension,
) -> u64 {
    match dim {
        QuotaDimension::Members => counters.members,
        QuotaDimension::ApiKeys => counters.api_keys,
        QuotaDimension::Sessions => counters.sessions,
        QuotaDimension::UiLeases => counters.ui_leases,
        QuotaDimension::ConcurrentTurns => 0,
        QuotaDimension::ConcurrentSandboxes => counters.active_sandboxes,
        QuotaDimension::StorageBytes => counters
            .spill_bytes
            .saturating_add(counters.attachment_bytes),
        QuotaDimension::MonthlyModelTokens => counters.monthly_model_tokens,
        QuotaDimension::SandboxVcpuMillis => counters.sandbox_vcpu_millis,
        QuotaDimension::SandboxMemoryMb => counters.sandbox_memory_mb,
        QuotaDimension::ModelCostUsd
        | QuotaDimension::TenantClusterCpuMillis
        | QuotaDimension::TenantClusterMemoryMb => 0,
    }
}

pub(crate) fn reservation_matches_input(
    existing: &QuotaReservationDto,
    input: &ReserveQuotaInput,
) -> bool {
    existing.tenant_id == input.tenant_id
        && existing.dimension == input.dimension
        && existing.amount == input.amount
        && existing.resource_ref == input.resource_ref
}

pub(crate) fn usage_event_matches_input(
    existing: &UsageLedgerEventDto,
    input: &RecordUsageInput,
) -> bool {
    existing.tenant_id == input.tenant_id
        && existing.user_id == input.user_id
        && existing.session_id == input.session_id
        && existing.dimension == input.dimension
        && existing.delta == input.delta
        && existing.unit == input.unit
        && existing.provider_id == input.provider_id
        && existing.model_id == input.model_id
        && existing.resource_ref == input.resource_ref
}

#[cfg(test)]
#[path = "quota_tests.rs"]
mod signed_delta_tests;
