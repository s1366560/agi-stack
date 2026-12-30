//! Authoritative external resource provider registry, template catalog,
//! tenant-to-sandbox ownership attribution ledger, and idempotent webhook receipt store.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use agistack_admin_contracts::{
    ExternalProviderDto, ExternalProviderKind, ExternalSandboxInstanceDto, ExternalTemplateDto,
    FreshnessState, ProviderCapabilityMatrixDto, SandboxAttributionStatus, WebhookReceiptDto,
};
use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;

use crate::audit::redact_audit_json;
use crate::error::{now_ms, GovernanceError, GovernanceResult};

/// Default capability profile for known external provider kinds.
pub fn default_capabilities_for_kind(kind: ExternalProviderKind) -> ProviderCapabilityMatrixDto {
    match kind {
        ExternalProviderKind::CubeSandbox => ProviderCapabilityMatrixDto {
            hardware_isolated: true,
            list_templates: true,
            list_instances: true,
            pause_resume: true,
            snapshots: true,
            volumes: true,
            timeout_extend: true,
            egress_rules: true,
            lifecycle_webhooks: true,
            native_multi_tenancy: false,
        },
        ExternalProviderKind::E2bCompat => ProviderCapabilityMatrixDto {
            hardware_isolated: true,
            list_templates: true,
            list_instances: true,
            pause_resume: true,
            snapshots: false,
            volumes: false,
            timeout_extend: true,
            egress_rules: false,
            lifecycle_webhooks: true,
            native_multi_tenancy: false,
        },
        ExternalProviderKind::Docker => ProviderCapabilityMatrixDto {
            hardware_isolated: false,
            list_templates: false,
            list_instances: true,
            pause_resume: false,
            snapshots: false,
            volumes: false,
            timeout_extend: false,
            egress_rules: false,
            lifecycle_webhooks: false,
            native_multi_tenancy: false,
        },
        ExternalProviderKind::Custom => ProviderCapabilityMatrixDto::default(),
    }
}

/// Default truthfulness disclaimer explaining provider-side isolation constraints.
pub fn default_limitations_note(kind: ExternalProviderKind) -> &'static str {
    match kind {
        ExternalProviderKind::CubeSandbox => {
            "CubeAPI has no native per-tenant list filter; AGI Stack enforces tenant ownership via external_sandbox_instances and never exposes raw CubeAPI keys or CubeOps /internal/v1/*."
        }
        ExternalProviderKind::E2bCompat => {
            "E2B-compatible API keys are shared per provider; AGI Stack brokers all lifecycle calls and enforces per-tenant ownership attribution."
        }
        ExternalProviderKind::Docker => {
            "Container isolation (non-MicroVM); pause/resume and snapshots are unsupported."
        }
        ExternalProviderKind::Custom => {
            "Custom external provider; capabilities are evaluated strictly from declared matrix."
        }
    }
}

/// Persisted external provider registration input.
#[derive(Debug, Clone)]
pub struct UpsertProviderInput {
    pub provider_id: String,
    pub kind: ExternalProviderKind,
    pub display_name: String,
    pub endpoint_url: String,
    pub domain: Option<String>,
    pub secret_record_key: Option<String>,
    pub operator_cr_ref: Option<String>,
    pub enabled: bool,
    pub capabilities: ProviderCapabilityMatrixDto,
    pub limitations_note: String,
}

/// Persisted external sandbox attribution row including optional encrypted `envd` token.
#[derive(Debug, Clone)]
pub struct UpsertSandboxInstanceInput {
    pub provider_id: String,
    pub external_sandbox_id: String,
    pub tenant_id: Option<String>,
    pub user_id: Option<String>,
    pub session_id: Option<String>,
    pub template_id: String,
    pub state: String,
    pub attribution: SandboxAttributionStatus,
    pub vcpu_millis: Option<u64>,
    pub memory_mb: Option<u64>,
    pub encrypted_envd_token: Option<String>,
    pub expires_at_ms: Option<i64>,
}

/// Incoming webhook receipt input (idempotent on `(provider_id, delivery_id)`).
#[derive(Debug, Clone)]
pub struct RecordWebhookInput {
    pub provider_id: String,
    pub delivery_id: String,
    pub event_type: String,
    pub external_resource_id: String,
    pub tenant_id: Option<String>,
    pub payload: Value,
    pub processed_status: String,
}

/// Result of idempotent webhook recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebhookRecordOutcome {
    Recorded(WebhookReceiptDto),
    Duplicate(WebhookReceiptDto),
}

/// Authoritative external resource store backed by PostgreSQL or in-memory state.
#[async_trait]
pub trait ExternalResourceStore: Send + Sync {
    async fn list_providers(&self) -> GovernanceResult<Vec<ExternalProviderDto>>;

    async fn get_provider(
        &self,
        provider_id: &str,
    ) -> GovernanceResult<Option<ExternalProviderDto>>;

    async fn upsert_provider(
        &self,
        input: UpsertProviderInput,
    ) -> GovernanceResult<ExternalProviderDto>;

    async fn delete_provider(&self, provider_id: &str) -> GovernanceResult<bool>;

    async fn update_provider_health(
        &self,
        provider_id: &str,
        health_status: &str,
        checked_at_ms: i64,
    ) -> GovernanceResult<ExternalProviderDto>;

    async fn list_templates(
        &self,
        provider_id: Option<&str>,
    ) -> GovernanceResult<Vec<ExternalTemplateDto>>;

    async fn upsert_templates(
        &self,
        provider_id: &str,
        templates: Vec<ExternalTemplateDto>,
    ) -> GovernanceResult<Vec<ExternalTemplateDto>>;

    async fn list_instances(
        &self,
        provider_id: Option<&str>,
        tenant_id: Option<&str>,
    ) -> GovernanceResult<Vec<ExternalSandboxInstanceDto>>;

    async fn get_instance(
        &self,
        provider_id: &str,
        external_sandbox_id: &str,
    ) -> GovernanceResult<Option<(ExternalSandboxInstanceDto, Option<String>)>>;

    async fn upsert_instance(
        &self,
        input: UpsertSandboxInstanceInput,
    ) -> GovernanceResult<ExternalSandboxInstanceDto>;

    async fn update_instance_state(
        &self,
        provider_id: &str,
        external_sandbox_id: &str,
        state: &str,
        attribution: Option<SandboxAttributionStatus>,
    ) -> GovernanceResult<Option<ExternalSandboxInstanceDto>>;

    async fn record_webhook_receipt(
        &self,
        input: RecordWebhookInput,
    ) -> GovernanceResult<WebhookRecordOutcome>;

    async fn list_webhook_receipts(
        &self,
        provider_id: Option<&str>,
        tenant_id: Option<&str>,
        limit: usize,
    ) -> GovernanceResult<Vec<WebhookReceiptDto>>;

    async fn count_active_sandboxes_all(&self) -> GovernanceResult<u64>;
}

/// Age threshold (5 minutes) after which a provider's last health check transitions from
/// [`FreshnessState::Fresh`] to [`FreshnessState::Stale`].
pub const PROVIDER_FRESHNESS_STALE_MS: i64 = 5 * 60 * 1000;

/// Compute canonical provider telemetry freshness identically across PostgreSQL and in-memory stores.
pub fn derive_provider_freshness(
    health_status: &str,
    last_health_check_ms: Option<i64>,
    now: i64,
) -> FreshnessState {
    let Some(checked_at) = last_health_check_ms else {
        return FreshnessState::Unknown;
    };
    if !matches!(health_status, "healthy" | "degraded" | "unhealthy") {
        return FreshnessState::Unknown;
    }
    if now.saturating_sub(checked_at) > PROVIDER_FRESHNESS_STALE_MS {
        FreshnessState::Stale
    } else {
        FreshnessState::Fresh
    }
}

pub(crate) fn validate_provider_endpoint_url(raw: &str) -> GovernanceResult<()> {
    let url = raw.trim();
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or_else(|| {
            GovernanceError::Validation(
                "endpoint_url must be a valid http:// or https:// URL".into(),
            )
        })?;
    if rest.is_empty() || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(GovernanceError::Validation(
            "endpoint_url must have a valid host and no whitespace".into(),
        ));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    if host.is_empty() {
        return Err(GovernanceError::Validation(
            "endpoint_url must include a non-empty host".into(),
        ));
    }
    Ok(())
}

pub(crate) fn validate_upsert_provider(input: &UpsertProviderInput) -> GovernanceResult<()> {
    if input.provider_id.trim().is_empty() {
        return Err(GovernanceError::Validation(
            "provider_id must be non-empty".into(),
        ));
    }
    if input.display_name.trim().is_empty() {
        return Err(GovernanceError::Validation(
            "display_name must be non-empty".into(),
        ));
    }
    validate_provider_endpoint_url(&input.endpoint_url)
}

pub(crate) fn validate_upsert_templates(
    provider_id: &str,
    templates: &[ExternalTemplateDto],
) -> GovernanceResult<()> {
    if provider_id.trim().is_empty() {
        return Err(GovernanceError::Validation(
            "provider_id must be non-empty".into(),
        ));
    }
    if templates.iter().any(|t| t.template_id.trim().is_empty()) {
        return Err(GovernanceError::Validation(
            "template_id must be non-empty".into(),
        ));
    }
    Ok(())
}

pub(crate) fn validate_upsert_instance_base(
    input: &UpsertSandboxInstanceInput,
) -> GovernanceResult<()> {
    if input.provider_id.trim().is_empty() {
        return Err(GovernanceError::Validation(
            "provider_id must be non-empty".into(),
        ));
    }
    if input.external_sandbox_id.trim().is_empty() {
        return Err(GovernanceError::Validation(
            "external_sandbox_id must be non-empty".into(),
        ));
    }
    if input.state.trim().is_empty() {
        return Err(GovernanceError::Validation(
            "state must be non-empty".into(),
        ));
    }
    Ok(())
}

pub(crate) fn validate_record_webhook(input: &RecordWebhookInput) -> GovernanceResult<()> {
    if input.provider_id.trim().is_empty()
        || input.delivery_id.trim().is_empty()
        || input.event_type.trim().is_empty()
        || input.external_resource_id.trim().is_empty()
    {
        return Err(GovernanceError::Validation(
            "provider_id, delivery_id, event_type, and external_resource_id must be non-empty"
                .into(),
        ));
    }
    Ok(())
}

#[derive(Default)]
struct MemExternalState {
    providers: BTreeMap<String, ExternalProviderDto>,
    templates: BTreeMap<(String, String), ExternalTemplateDto>,
    instances: BTreeMap<(String, String), (ExternalSandboxInstanceDto, Option<String>)>,
    receipts: Vec<WebhookReceiptDto>,
    receipt_keys: BTreeMap<(String, String), WebhookReceiptDto>,
}

/// Thread-safe in-memory [`ExternalResourceStore`] for unit, contract, and synthetic tests.
#[derive(Clone, Default)]
pub struct InMemoryExternalResourceStore {
    state: Arc<RwLock<MemExternalState>>,
}

impl InMemoryExternalResourceStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn materialize_provider(mut p: ExternalProviderDto, now: i64) -> ExternalProviderDto {
        p.freshness = derive_provider_freshness(&p.health_status, p.last_health_check_ms, now);
        p
    }
}

#[async_trait]
impl ExternalResourceStore for InMemoryExternalResourceStore {
    async fn list_providers(&self) -> GovernanceResult<Vec<ExternalProviderDto>> {
        let g = self
            .state
            .read()
            .map_err(|_| GovernanceError::Storage("external store lock poisoned".into()))?;
        let now = now_ms();
        Ok(g.providers
            .values()
            .cloned()
            .map(|p| Self::materialize_provider(p, now))
            .collect())
    }

    async fn get_provider(
        &self,
        provider_id: &str,
    ) -> GovernanceResult<Option<ExternalProviderDto>> {
        let g = self
            .state
            .read()
            .map_err(|_| GovernanceError::Storage("external store lock poisoned".into()))?;
        let now = now_ms();
        Ok(g.providers
            .get(provider_id)
            .cloned()
            .map(|p| Self::materialize_provider(p, now)))
    }

    async fn upsert_provider(
        &self,
        input: UpsertProviderInput,
    ) -> GovernanceResult<ExternalProviderDto> {
        validate_upsert_provider(&input)?;
        let provider_id = input.provider_id.trim().to_string();
        let mut g = self
            .state
            .write()
            .map_err(|_| GovernanceError::Storage("external store lock poisoned".into()))?;
        let existing = g.providers.get(&provider_id);
        let health_status = existing
            .map(|p| p.health_status.clone())
            .unwrap_or_else(|| "unknown".to_string());
        let last_health_check_ms = existing.and_then(|p| p.last_health_check_ms);
        let now = now_ms();
        let dto = ExternalProviderDto {
            provider_id: provider_id.clone(),
            kind: input.kind,
            display_name: input.display_name.trim().to_string(),
            endpoint_url: input.endpoint_url.trim().to_string(),
            domain: input.domain,
            enabled: input.enabled,
            has_credentials: input.secret_record_key.is_some()
                || existing.is_some_and(|p| p.has_credentials),
            operator_cr_ref: input.operator_cr_ref,
            freshness: derive_provider_freshness(&health_status, last_health_check_ms, now),
            health_status,
            last_health_check_ms,
            capabilities: input.capabilities,
            limitations_note: input.limitations_note,
        };
        g.providers.insert(provider_id, dto.clone());
        Ok(dto)
    }

    async fn delete_provider(&self, provider_id: &str) -> GovernanceResult<bool> {
        let mut g = self
            .state
            .write()
            .map_err(|_| GovernanceError::Storage("external store lock poisoned".into()))?;
        let removed = g.providers.remove(provider_id).is_some();
        if removed {
            g.templates.retain(|(pid, _), _| pid != provider_id);
            g.instances.retain(|(pid, _), _| pid != provider_id);
            g.receipts.retain(|r| r.provider_id != provider_id);
            g.receipt_keys.retain(|(pid, _), _| pid != provider_id);
        }
        Ok(removed)
    }

    async fn update_provider_health(
        &self,
        provider_id: &str,
        health_status: &str,
        checked_at_ms: i64,
    ) -> GovernanceResult<ExternalProviderDto> {
        let mut g = self
            .state
            .write()
            .map_err(|_| GovernanceError::Storage("external store lock poisoned".into()))?;
        let p = g
            .providers
            .get_mut(provider_id)
            .ok_or_else(|| GovernanceError::NotFound(format!("provider '{provider_id}'")))?;
        p.health_status = health_status.to_string();
        p.last_health_check_ms = Some(checked_at_ms);
        p.freshness = derive_provider_freshness(&p.health_status, p.last_health_check_ms, now_ms());
        Ok(p.clone())
    }

    async fn list_templates(
        &self,
        provider_id: Option<&str>,
    ) -> GovernanceResult<Vec<ExternalTemplateDto>> {
        let g = self
            .state
            .read()
            .map_err(|_| GovernanceError::Storage("external store lock poisoned".into()))?;
        Ok(g.templates
            .values()
            .filter(|t| provider_id.is_none_or(|pid| t.provider_id == pid))
            .cloned()
            .collect())
    }

    async fn upsert_templates(
        &self,
        provider_id: &str,
        templates: Vec<ExternalTemplateDto>,
    ) -> GovernanceResult<Vec<ExternalTemplateDto>> {
        validate_upsert_templates(provider_id, &templates)?;
        let provider_id = provider_id.trim();
        let mut g = self
            .state
            .write()
            .map_err(|_| GovernanceError::Storage("external store lock poisoned".into()))?;
        if !g.providers.contains_key(provider_id) {
            return Err(GovernanceError::NotFound(format!(
                "provider '{provider_id}'"
            )));
        }
        for mut tmpl in templates {
            tmpl.provider_id = provider_id.to_string();
            tmpl.template_id = tmpl.template_id.trim().to_string();
            g.templates
                .insert((provider_id.to_string(), tmpl.template_id.clone()), tmpl);
        }
        Ok(g.templates
            .values()
            .filter(|t| t.provider_id == provider_id)
            .cloned()
            .collect())
    }

    async fn list_instances(
        &self,
        provider_id: Option<&str>,
        tenant_id: Option<&str>,
    ) -> GovernanceResult<Vec<ExternalSandboxInstanceDto>> {
        let g = self
            .state
            .read()
            .map_err(|_| GovernanceError::Storage("external store lock poisoned".into()))?;
        let mut out: Vec<ExternalSandboxInstanceDto> = g
            .instances
            .values()
            .map(|(dto, _)| dto)
            .filter(|i| {
                provider_id.is_none_or(|pid| i.provider_id == pid)
                    && tenant_id.is_none_or(|tid| i.tenant_id.as_deref() == Some(tid))
            })
            .cloned()
            .collect();
        out.sort_by_key(|a| std::cmp::Reverse(a.created_at_ms));
        Ok(out)
    }

    async fn get_instance(
        &self,
        provider_id: &str,
        external_sandbox_id: &str,
    ) -> GovernanceResult<Option<(ExternalSandboxInstanceDto, Option<String>)>> {
        let g = self
            .state
            .read()
            .map_err(|_| GovernanceError::Storage("external store lock poisoned".into()))?;
        Ok(g.instances
            .get(&(provider_id.to_string(), external_sandbox_id.to_string()))
            .cloned())
    }

    async fn upsert_instance(
        &self,
        input: UpsertSandboxInstanceInput,
    ) -> GovernanceResult<ExternalSandboxInstanceDto> {
        validate_upsert_instance_base(&input)?;
        let provider_id = input.provider_id.trim().to_string();
        let external_sandbox_id = input.external_sandbox_id.trim().to_string();
        let template_id = input.template_id.trim().to_string();
        let state_str = input.state.trim().to_string();
        let mut g = self
            .state
            .write()
            .map_err(|_| GovernanceError::Storage("external store lock poisoned".into()))?;
        if !g.providers.contains_key(&provider_id) {
            return Err(GovernanceError::NotFound(format!(
                "provider '{provider_id}'"
            )));
        }
        let now = now_ms();
        let key = (provider_id.clone(), external_sandbox_id.clone());
        let prev = g.instances.get(&key);
        if prev.is_none() && template_id.is_empty() {
            return Err(GovernanceError::Validation(
                "template_id must be non-empty".into(),
            ));
        }
        let created_at_ms = prev.map(|(i, _)| i.created_at_ms).unwrap_or(now);
        let prev_token = prev.and_then(|(_, t)| t.clone());
        let dto = ExternalSandboxInstanceDto {
            provider_id,
            external_sandbox_id,
            tenant_id: input
                .tenant_id
                .or_else(|| prev.and_then(|(i, _)| i.tenant_id.clone())),
            user_id: input
                .user_id
                .or_else(|| prev.and_then(|(i, _)| i.user_id.clone())),
            session_id: input
                .session_id
                .or_else(|| prev.and_then(|(i, _)| i.session_id.clone())),
            template_id: if template_id.is_empty() {
                prev.map(|(i, _)| i.template_id.clone()).unwrap_or_default()
            } else {
                template_id
            },
            state: state_str,
            attribution: input.attribution,
            vcpu_millis: input
                .vcpu_millis
                .or_else(|| prev.and_then(|(i, _)| i.vcpu_millis)),
            memory_mb: input
                .memory_mb
                .or_else(|| prev.and_then(|(i, _)| i.memory_mb)),
            created_at_ms,
            last_seen_at_ms: now,
            expires_at_ms: input
                .expires_at_ms
                .or_else(|| prev.and_then(|(i, _)| i.expires_at_ms)),
        };
        let token = input.encrypted_envd_token.or(prev_token);
        g.instances.insert(key, (dto.clone(), token));
        Ok(dto)
    }

    async fn update_instance_state(
        &self,
        provider_id: &str,
        external_sandbox_id: &str,
        state: &str,
        attribution: Option<SandboxAttributionStatus>,
    ) -> GovernanceResult<Option<ExternalSandboxInstanceDto>> {
        let mut g = self
            .state
            .write()
            .map_err(|_| GovernanceError::Storage("external store lock poisoned".into()))?;
        let key = (provider_id.to_string(), external_sandbox_id.to_string());
        if let Some((dto, _)) = g.instances.get_mut(&key) {
            dto.state = state.to_string();
            dto.last_seen_at_ms = now_ms();
            if let Some(attr) = attribution {
                dto.attribution = attr;
            }
            return Ok(Some(dto.clone()));
        }
        Ok(None)
    }

    async fn record_webhook_receipt(
        &self,
        input: RecordWebhookInput,
    ) -> GovernanceResult<WebhookRecordOutcome> {
        validate_record_webhook(&input)?;
        let provider_id = input.provider_id.trim().to_string();
        let delivery_id = input.delivery_id.trim().to_string();
        let event_type = input.event_type.trim().to_string();
        let external_resource_id = input.external_resource_id.trim().to_string();
        let mut g = self
            .state
            .write()
            .map_err(|_| GovernanceError::Storage("external store lock poisoned".into()))?;
        if !g.providers.contains_key(&provider_id) {
            return Err(GovernanceError::NotFound(format!(
                "provider '{provider_id}'"
            )));
        }
        let dedup_key = (provider_id.clone(), delivery_id.clone());
        if let Some(existing) = g.receipt_keys.get(&dedup_key) {
            return Ok(WebhookRecordOutcome::Duplicate(existing.clone()));
        }
        let _redacted = redact_audit_json(&input.payload);
        let dto = WebhookReceiptDto {
            receipt_id: format!("whr_{}", Uuid::new_v4().simple()),
            provider_id,
            delivery_id,
            event_type,
            external_resource_id,
            tenant_id: input.tenant_id,
            processed_status: input.processed_status,
            received_at_ms: now_ms(),
        };
        g.receipt_keys.insert(dedup_key, dto.clone());
        g.receipts.push(dto.clone());
        Ok(WebhookRecordOutcome::Recorded(dto))
    }

    async fn list_webhook_receipts(
        &self,
        provider_id: Option<&str>,
        tenant_id: Option<&str>,
        limit: usize,
    ) -> GovernanceResult<Vec<WebhookReceiptDto>> {
        let g = self
            .state
            .read()
            .map_err(|_| GovernanceError::Storage("external store lock poisoned".into()))?;
        let mut out: Vec<WebhookReceiptDto> = g
            .receipts
            .iter()
            .filter(|r| {
                provider_id.is_none_or(|pid| r.provider_id == pid)
                    && tenant_id.is_none_or(|tid| r.tenant_id.as_deref() == Some(tid))
            })
            .cloned()
            .collect();
        out.sort_by_key(|a| std::cmp::Reverse(a.received_at_ms));
        out.truncate(limit.clamp(1, 500));
        Ok(out)
    }

    async fn count_active_sandboxes_all(&self) -> GovernanceResult<u64> {
        let g = self
            .state
            .read()
            .map_err(|_| GovernanceError::Storage("external store lock poisoned".into()))?;
        Ok(g.instances
            .values()
            .filter(|(i, _)| i.state == "running" || i.state == "paused" || i.state == "starting")
            .count() as u64)
    }
}
