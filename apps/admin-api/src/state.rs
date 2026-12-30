//! Shared Axum application state (`AppState`), durable audit helper, and
//! anti-replay double-confirmation redemption helper.

use std::path::PathBuf;
use std::sync::Arc;

use agistack_admin_contracts::{
    ConfirmSubmissionDto, PlatformAuditAccessKind, PlatformAuditOutcome,
};
use agistack_saas_governance::{
    ConfirmRedemptionRecord, ConfirmRedemptionStore, ConfirmVerifyInput, DoubleConfirmService,
    ExternalResourceStore, InMemoryConfirmRedemptionStore, InMemoryExternalResourceStore,
    InMemoryPlatformAuditStore, InMemoryPlatformAuthStore, InMemoryQuotaLedger, NewAuditEvent,
    PlatformAuditStore, PlatformAuthStore, QuotaLedger,
};
use serde_json::{json, Value};
use sqlx::PgPool;

use crate::auth::{AdminPrincipal, AuditTarget};
use crate::cluster_telemetry::{
    ClusterObservabilityReader, HostForwardClient, HostMetricsScraper,
    InMemoryClusterObservabilityReader, MockHostForwardClient, MockHostMetricsScraper,
};
use crate::cubesandbox_client::{CubeSandboxAdminClient, MockCubeSandboxClient};
use crate::error::{AdminError, AdminResult};
use crate::metrics::AdminMetrics;
use crate::operator_port::{FakeOperatorPort, OperatorControlPort};
use crate::rate_limit::LoginRateLimiter;
use crate::secret_vault::{InMemoryProviderSecretStore, ProviderSecretStore};

/// Shared runtime state cloned cheaply into Axum handlers via `Arc`.
#[derive(Clone)]
pub struct AppState {
    pub secret_key: Arc<Vec<u8>>,
    pub pg_pool: Option<PgPool>,
    pub pg_project_id: String,
    pub watch_namespace: Option<String>,
    pub webhook_secret: Option<String>,
    pub session_ttl_secs: u64,
    pub cors_origins: Vec<String>,
    pub trust_proxy_headers: bool,
    pub web_dist: Option<PathBuf>,
    pub auth_store: Arc<dyn PlatformAuthStore>,
    pub quota_ledger: Arc<dyn QuotaLedger>,
    pub audit_store: Arc<dyn PlatformAuditStore>,
    pub external_store: Arc<dyn ExternalResourceStore>,
    pub secret_store: Arc<dyn ProviderSecretStore>,
    pub confirm_service: DoubleConfirmService,
    pub confirm_store: Arc<dyn ConfirmRedemptionStore>,
    pub operator_port: Arc<dyn OperatorControlPort>,
    pub cubesandbox_client: Arc<dyn CubeSandboxAdminClient>,
    pub observability_reader: Arc<dyn ClusterObservabilityReader>,
    pub host_metrics_scraper: Arc<dyn HostMetricsScraper>,
    pub host_forward_client: Arc<dyn HostForwardClient>,
    pub login_limiter: LoginRateLimiter,
    pub metrics: Arc<AdminMetrics>,
}

/// Parameters for redeeming a double-confirmation token on a high-risk mutation.
#[derive(Debug, Clone, Copy)]
pub struct ConfirmRedeemRequest<'a> {
    pub trace_id: &'a str,
    pub action: &'a str,
    pub resource_type: &'a str,
    pub target_ref: &'a str,
    pub target_tenant_id: Option<&'a str>,
    pub payload: &'a Value,
}

/// Outcome and summary details for a durable audit event.
#[derive(Debug, Clone)]
pub struct AuditDetails {
    pub access_kind: PlatformAuditAccessKind,
    pub outcome: PlatformAuditOutcome,
    pub reason: Option<String>,
    pub summary: Value,
}

impl AuditDetails {
    pub fn allowed_read(summary: Value) -> Self {
        Self {
            access_kind: PlatformAuditAccessKind::Read,
            outcome: PlatformAuditOutcome::Allowed,
            reason: None,
            summary,
        }
    }

    pub fn allowed_write(summary: Value) -> Self {
        Self {
            access_kind: PlatformAuditAccessKind::Write,
            outcome: PlatformAuditOutcome::Allowed,
            reason: None,
            summary,
        }
    }

    pub fn denied(access_kind: PlatformAuditAccessKind, reason: String, summary: Value) -> Self {
        Self {
            access_kind,
            outcome: PlatformAuditOutcome::Denied,
            reason: Some(reason),
            summary,
        }
    }

    pub fn failed(access_kind: PlatformAuditAccessKind, reason: String, summary: Value) -> Self {
        Self {
            access_kind,
            outcome: PlatformAuditOutcome::Failed,
            reason: Some(reason),
            summary,
        }
    }
}

impl AppState {
    /// Persist a redacted durable audit event without masking primary HTTP responses.
    pub async fn record_audit_event(&self, event: NewAuditEvent) {
        if let Err(err) = self.audit_store.record(event).await {
            tracing::error!(error = %err, "failed to persist platform audit event");
        }
    }

    /// Persist a redacted durable audit record attributed to `principal`.
    pub async fn record_audit(
        &self,
        principal: &AdminPrincipal,
        trace_id: &str,
        target: AuditTarget<'_>,
        details: AuditDetails,
    ) {
        self.record_audit_event(NewAuditEvent {
            trace_id: trace_id.to_string(),
            actor_user_id: principal.user_id.clone(),
            actor_role: principal.platform_role.as_str().to_string(),
            actor_tenant_id: principal.tenant_id.clone(),
            target_tenant_id: target.target_tenant_id.map(str::to_string),
            action: target.action.to_string(),
            resource_type: target.resource_type.to_string(),
            resource_id: target.resource_id.to_string(),
            access_kind: details.access_kind,
            outcome: details.outcome,
            reason: details.reason,
            summary: details.summary,
        })
        .await;
    }

    /// Atomically verify and redeem a double-confirmation submission against live actor context.
    /// Replayed `jti` or `idempotency_key` submissions fail closed with `409 Conflict`.
    pub async fn redeem_confirmation(
        &self,
        principal: &AdminPrincipal,
        req: ConfirmRedeemRequest<'_>,
        submission: &ConfirmSubmissionDto,
    ) -> AdminResult<ConfirmRedemptionRecord> {
        let verify_input = ConfirmVerifyInput {
            actor_user_id: &principal.user_id,
            actor_session_id: Some(&principal.session_id),
            actor_platform_role: principal.platform_role.as_str(),
            action: req.action,
            target_ref: req.target_ref,
            payload: req.payload,
        };
        match self
            .confirm_service
            .verify_and_redeem(self.confirm_store.as_ref(), &verify_input, submission)
            .await
        {
            Ok(rec) => {
                self.metrics.inc_confirm_redeemed();
                Ok(rec)
            }
            Err(err) => {
                let mapped = AdminError::from(err);
                if matches!(
                    mapped,
                    AdminError::Conflict {
                        code: "confirm_replay",
                        ..
                    }
                ) {
                    self.metrics.inc_confirm_replay();
                }
                self.record_audit(
                    principal,
                    req.trace_id,
                    AuditTarget {
                        action: req.action,
                        resource_type: req.resource_type,
                        resource_id: req.target_ref,
                        target_tenant_id: req.target_tenant_id,
                    },
                    AuditDetails::denied(
                        PlatformAuditAccessKind::Write,
                        mapped.message(),
                        json!({
                            "code": mapped.code(),
                            "idempotency_key": submission.idempotency_key,
                        }),
                    ),
                )
                .await;
                Err(mapped)
            }
        }
    }

    /// Construct a fully wired in-memory `AppState` with deterministic test doubles.
    pub fn in_memory_with_doubles(
        secret_key: Vec<u8>,
        operator_port: Arc<dyn OperatorControlPort>,
        cubesandbox_client: Arc<dyn CubeSandboxAdminClient>,
        observability_reader: Arc<dyn ClusterObservabilityReader>,
        host_metrics_scraper: Arc<dyn HostMetricsScraper>,
        host_forward_client: Arc<dyn HostForwardClient>,
    ) -> AdminResult<Self> {
        let confirm_service = DoubleConfirmService::new(secret_key.clone())?;
        Ok(Self {
            secret_key: Arc::new(secret_key),
            pg_pool: None,
            pg_project_id: "default".into(),
            watch_namespace: None,
            webhook_secret: None,
            session_ttl_secs: crate::config::DEFAULT_SESSION_TTL_SECS,
            cors_origins: Vec::new(),
            trust_proxy_headers: false,
            web_dist: None,
            auth_store: Arc::new(InMemoryPlatformAuthStore::new()),
            quota_ledger: Arc::new(InMemoryQuotaLedger::new()),
            audit_store: Arc::new(InMemoryPlatformAuditStore::new()),
            external_store: Arc::new(InMemoryExternalResourceStore::new()),
            secret_store: Arc::new(InMemoryProviderSecretStore::new()),
            confirm_service,
            confirm_store: Arc::new(InMemoryConfirmRedemptionStore::new()),
            operator_port,
            cubesandbox_client,
            observability_reader,
            host_metrics_scraper,
            host_forward_client,
            login_limiter: LoginRateLimiter::default(),
            metrics: Arc::new(AdminMetrics::new()),
        })
    }

    /// Convenience constructor for quick in-memory router tests with default fake ports.
    pub fn in_memory_default(secret_key: Vec<u8>) -> AdminResult<Self> {
        Self::in_memory_with_doubles(
            secret_key,
            Arc::new(FakeOperatorPort::with_sample_clusters()),
            Arc::new(MockCubeSandboxClient::new()),
            Arc::new(InMemoryClusterObservabilityReader::new()),
            Arc::new(MockHostMetricsScraper::new()),
            Arc::new(MockHostForwardClient::new()),
        )
    }
}
