//! Shared SaaS governance, authoritative quota engine, platform RBAC/session revocation,
//! double-confirmation challenges, durable audit trail, and external resource attribution ledger.

pub mod audit;
pub mod auth_store;
pub mod confirm;
pub mod confirm_store;
#[cfg(test)]
mod data_plane_tests;
pub mod error;
pub mod external_resources;
pub mod mem_auth;
mod mem_auth_prefs;
mod mem_auth_users;
pub mod mem_quota;
#[cfg(test)]
mod p3_parity_tests;
pub mod pg_audit;
pub mod pg_auth;
mod pg_auth_prefs;
mod pg_auth_users;
pub mod pg_external;
pub mod pg_quota;
mod pg_quota_counters;
pub mod pg_retention;
#[cfg(test)]
mod pr2b_tests;
pub mod quota;
#[cfg(test)]
mod tests;

pub use audit::{
    redact_audit_json, AuditQueryFilter, InMemoryPlatformAuditStore, NewAuditEvent,
    PlatformAuditStore,
};
pub use auth_store::{
    DataPlaneAccessVerdict, PlatformAuthStore, PlatformRoleBinding, VerifiedIdentity,
};
pub use confirm::{
    ConfirmChallengeInput, ConfirmRedemptionRecord, ConfirmRedemptionStore, ConfirmVerifyInput,
    DoubleConfirmService, InMemoryConfirmRedemptionStore, PgConfirmRedemptionStore,
    VerifiedConfirmToken, DEFAULT_CONFIRM_TTL_MS, MIN_CONFIRM_SECRET_BYTES,
};
pub use error::{now_ms, GovernanceError, GovernanceResult};
pub use external_resources::{
    default_capabilities_for_kind, default_limitations_note, derive_provider_freshness,
    ExternalResourceStore, InMemoryExternalResourceStore, RecordWebhookInput, UpsertProviderInput,
    UpsertSandboxInstanceInput, WebhookRecordOutcome, PROVIDER_FRESHNESS_STALE_MS,
};
pub use mem_auth::InMemoryPlatformAuthStore;
pub use pg_audit::PgPlatformAuditStore;
pub use pg_auth::PgPlatformAuthStore;
pub use pg_external::PgExternalResourceStore;
pub use pg_quota::PgQuotaLedger;
pub use pg_retention::{
    run_governance_retention_once, GovernanceRetentionStats, GOVERNANCE_RETENTION_WINDOW_MS,
};
pub use quota::{
    build_usage_summary, limit_for_dimension, AuthoritativeCounters, InMemoryQuotaLedger,
    QuotaLedger, RecordUsageInput, ReserveOutcome, ReserveQuotaInput, DEFAULT_RESERVATION_TTL_MS,
    DEFAULT_SHORT_RESERVATION_TTL_MS, DEFAULT_UI_LEASE_CAP,
};
