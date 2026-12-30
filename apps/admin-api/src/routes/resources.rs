//! External sandbox provider registry, template sync, attribution reconciliation,
//! double-confirmed force-terminate, and HMAC-verified idempotent webhook ingestion routes.

use std::collections::HashSet;

use agistack_admin_contracts::{
    ExternalProviderDto, ExternalSandboxInstanceDto, ExternalTemplateDto, PlatformAuditAccessKind,
    PlatformAuditOutcome, ReconcileInstancesResponseDto, RegisterExternalProviderRequest,
    SandboxAttributionStatus, WebhookReceiptDto,
};
use agistack_saas_governance::{
    default_capabilities_for_kind, default_limitations_note, now_ms, NewAuditEvent,
    RecordWebhookInput, UpsertProviderInput, UpsertSandboxInstanceInput, WebhookRecordOutcome,
};
use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::HeaderMap;
use axum::Json;
use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::Sha256;

use crate::auth::{
    require_operator_or_superadmin, require_superadmin, AdminPrincipal, AuditTarget, RequestTraceId,
};
use crate::error::{AdminError, AdminResult};
use crate::routes::infra::ConfirmBody;
use crate::state::{AppState, AuditDetails, ConfirmRedeemRequest};

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Deserialize, Default)]
pub struct SandboxListQuery {
    pub provider_id: Option<String>,
    pub tenant_id: Option<String>,
}

/// `GET /admin/api/v1/providers`
pub async fn list_providers(
    State(state): State<AppState>,
) -> AdminResult<Json<Vec<ExternalProviderDto>>> {
    let providers = state.external_store.list_providers().await?;
    Ok(Json(providers))
}

/// `POST /admin/api/v1/providers` (PlatformSuperadmin only; encrypts API key in vault)
pub async fn register_provider(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Json(req): Json<RegisterExternalProviderRequest>,
) -> AdminResult<Json<ExternalProviderDto>> {
    let target = AuditTarget {
        action: "admin.providers.register",
        resource_type: "external_provider",
        resource_id: &req.provider_id,
        target_tenant_id: None,
    };
    require_superadmin(&state, &principal, &trace_id.0, target).await?;

    let secret_record_key = if let Some(ref api_key) = req.api_key {
        let trimmed = api_key.trim();
        if !trimmed.is_empty() {
            Some(
                state
                    .secret_store
                    .put_provider_api_key(&req.provider_id, trimmed)
                    .await?,
            )
        } else {
            None
        }
    } else {
        None
    };

    let dto = state
        .external_store
        .upsert_provider(UpsertProviderInput {
            provider_id: req.provider_id.clone(),
            kind: req.kind,
            display_name: req.display_name.clone(),
            endpoint_url: req.endpoint_url.clone(),
            domain: req.domain.clone(),
            secret_record_key,
            operator_cr_ref: req.operator_cr_ref.clone(),
            enabled: req.enabled,
            capabilities: default_capabilities_for_kind(req.kind),
            limitations_note: default_limitations_note(req.kind).to_string(),
        })
        .await?;

    state
        .record_audit(
            &principal,
            &trace_id.0,
            target,
            AuditDetails::allowed_write(json!({
                "kind": dto.kind.as_str(),
                "endpoint_url": dto.endpoint_url,
                "has_credentials": dto.has_credentials,
            })),
        )
        .await;

    Ok(Json(dto))
}

/// `GET /admin/api/v1/providers/{id}/templates`
pub async fn list_provider_templates(
    State(state): State<AppState>,
    Path(provider_id): Path<String>,
) -> AdminResult<Json<Vec<ExternalTemplateDto>>> {
    let _ = state
        .external_store
        .get_provider(&provider_id)
        .await?
        .ok_or_else(|| AdminError::NotFound(format!("provider '{provider_id}' not found")))?;
    let templates = state
        .external_store
        .list_templates(Some(&provider_id))
        .await?;
    Ok(Json(templates))
}

/// `POST /admin/api/v1/providers/{id}/sync-templates` (Operator or Superadmin)
pub async fn sync_provider_templates(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path(provider_id): Path<String>,
) -> AdminResult<Json<Vec<ExternalTemplateDto>>> {
    let target = AuditTarget {
        action: "admin.providers.sync_templates",
        resource_type: "external_provider",
        resource_id: &provider_id,
        target_tenant_id: None,
    };
    require_operator_or_superadmin(&state, &principal, &trace_id.0, target).await?;

    let provider = state
        .external_store
        .get_provider(&provider_id)
        .await?
        .ok_or_else(|| AdminError::NotFound(format!("provider '{provider_id}' not found")))?;
    let api_key = state
        .secret_store
        .get_provider_api_key(&provider_id)
        .await?;

    let remote = state
        .cubesandbox_client
        .list_templates(&provider, api_key.as_deref())
        .await?;
    let existing = state
        .external_store
        .list_templates(Some(&provider_id))
        .await?;
    let synced_at_ms = now_ms();
    let dtos: Vec<ExternalTemplateDto> = remote
        .into_iter()
        .map(|r| {
            let allowed_tenants = existing
                .iter()
                .find(|e| e.template_id == r.template_id)
                .map(|e| e.allowed_tenants.clone())
                .unwrap_or_default();
            ExternalTemplateDto {
                provider_id: provider_id.clone(),
                template_id: r.template_id,
                alias: r.alias,
                status: r.status,
                vcpu_millis: r.vcpu_millis,
                memory_mb: r.memory_mb,
                disk_mb: r.disk_mb,
                allowed_tenants,
                synced_at_ms,
            }
        })
        .collect();

    let saved = state
        .external_store
        .upsert_templates(&provider_id, dtos)
        .await?;
    let health = state
        .cubesandbox_client
        .health_check(&provider, api_key.as_deref())
        .await
        .unwrap_or_else(|_| "healthy".into());
    let _ = state
        .external_store
        .update_provider_health(&provider_id, &health, synced_at_ms)
        .await;

    state
        .record_audit(
            &principal,
            &trace_id.0,
            target,
            AuditDetails::allowed_write(json!({ "synced_count": saved.len() })),
        )
        .await;

    Ok(Json(saved))
}

/// `GET /admin/api/v1/sandboxes`
pub async fn list_sandboxes(
    State(state): State<AppState>,
    Query(query): Query<SandboxListQuery>,
) -> AdminResult<Json<Vec<ExternalSandboxInstanceDto>>> {
    let items = state
        .external_store
        .list_instances(query.provider_id.as_deref(), query.tenant_id.as_deref())
        .await?;
    Ok(Json(items))
}

/// `POST /admin/api/v1/providers/{id}/reconcile` (Operator or Superadmin)
pub async fn reconcile_provider(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path(provider_id): Path<String>,
) -> AdminResult<Json<ReconcileInstancesResponseDto>> {
    let target = AuditTarget {
        action: "admin.providers.reconcile",
        resource_type: "external_provider",
        resource_id: &provider_id,
        target_tenant_id: None,
    };
    require_operator_or_superadmin(&state, &principal, &trace_id.0, target).await?;

    let provider = state
        .external_store
        .get_provider(&provider_id)
        .await?
        .ok_or_else(|| AdminError::NotFound(format!("provider '{provider_id}' not found")))?;
    let api_key = state
        .secret_store
        .get_provider_api_key(&provider_id)
        .await?;

    let remote_instances = state
        .cubesandbox_client
        .list_sandboxes(&provider, api_key.as_deref())
        .await?;
    let local_instances = state
        .external_store
        .list_instances(Some(&provider_id), None)
        .await?;

    let mut remote_ids = HashSet::with_capacity(remote_instances.len());
    let mut attributed_count = 0_u64;
    let mut orphan_count = 0_u64;
    let remote_count = remote_instances.len() as u64;

    for remote in remote_instances {
        remote_ids.insert(remote.external_sandbox_id.clone());
        let existing = state
            .external_store
            .get_instance(&provider_id, &remote.external_sandbox_id)
            .await?;
        let (tenant_id, user_id, session_id, encrypted_envd_token, attribution) = match existing {
            Some((inst, enc_tok)) if inst.tenant_id.is_some() => {
                attributed_count += 1;
                (
                    inst.tenant_id,
                    inst.user_id,
                    inst.session_id,
                    enc_tok,
                    SandboxAttributionStatus::Attributed,
                )
            }
            Some((inst, enc_tok)) => {
                orphan_count += 1;
                (
                    inst.tenant_id,
                    inst.user_id,
                    inst.session_id,
                    enc_tok,
                    SandboxAttributionStatus::Orphan,
                )
            }
            None => {
                orphan_count += 1;
                (None, None, None, None, SandboxAttributionStatus::Orphan)
            }
        };
        let _ = state
            .external_store
            .upsert_instance(UpsertSandboxInstanceInput {
                provider_id: provider_id.clone(),
                external_sandbox_id: remote.external_sandbox_id,
                tenant_id,
                user_id,
                session_id,
                template_id: remote.template_id,
                state: remote.state,
                attribution,
                vcpu_millis: remote.vcpu_millis,
                memory_mb: remote.memory_mb,
                encrypted_envd_token,
                expires_at_ms: remote.expires_at_ms,
            })
            .await?;
    }

    let mut drift_marked_count = 0_u64;
    for local in local_instances {
        let active_local = !matches!(
            local.state.as_str(),
            "terminated" | "stopped" | "deleted" | "drift"
        );
        if active_local && !remote_ids.contains(&local.external_sandbox_id) {
            let _ = state
                .external_store
                .update_instance_state(
                    &provider_id,
                    &local.external_sandbox_id,
                    "terminated",
                    Some(SandboxAttributionStatus::Drift),
                )
                .await?;
            drift_marked_count += 1;
        }
    }

    let reconciled_at_ms = now_ms();
    let _ = state
        .external_store
        .update_provider_health(&provider_id, "healthy", reconciled_at_ms)
        .await;

    let summary = ReconcileInstancesResponseDto {
        provider_id: provider_id.clone(),
        remote_count,
        attributed_count,
        orphan_count,
        drift_marked_count,
        reconciled_at_ms,
    };

    state
        .record_audit(
            &principal,
            &trace_id.0,
            target,
            AuditDetails::allowed_write(json!({
                "remote_count": summary.remote_count,
                "attributed_count": summary.attributed_count,
                "orphan_count": summary.orphan_count,
                "drift_marked_count": summary.drift_marked_count,
            })),
        )
        .await;

    Ok(Json(summary))
}

/// `POST /admin/api/v1/sandboxes/{provider_id}/{sandbox_id}/terminate` and
/// `DELETE /admin/api/v1/sandboxes/{provider_id}/{sandbox_id}` (Operator or Superadmin, double-confirmed)
pub async fn terminate_sandbox(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path((provider_id, sandbox_id)): Path<(String, String)>,
    Json(confirm_body): Json<ConfirmBody>,
) -> AdminResult<Json<Value>> {
    let target_ref = format!("{provider_id}/{sandbox_id}");
    let existing = state
        .external_store
        .get_instance(&provider_id, &sandbox_id)
        .await?;
    let target_tenant = existing
        .as_ref()
        .and_then(|(inst, _)| inst.tenant_id.clone());

    let target = AuditTarget {
        action: "sandbox.terminate",
        resource_type: "external_sandbox",
        resource_id: &target_ref,
        target_tenant_id: target_tenant.as_deref(),
    };
    require_operator_or_superadmin(&state, &principal, &trace_id.0, target).await?;

    let clean_sandbox_id =
        crate::operator_port::validate_safe_path_segment(&sandbox_id, "sandbox_id")?;
    let provider = state
        .external_store
        .get_provider(&provider_id)
        .await?
        .ok_or_else(|| AdminError::NotFound(format!("provider '{provider_id}' not found")))?;

    let submission = confirm_body.into_submission();
    let payload = json!({
        "provider_id": provider_id,
        "sandbox_id": clean_sandbox_id,
    });
    state
        .redeem_confirmation(
            &principal,
            ConfirmRedeemRequest {
                trace_id: &trace_id.0,
                action: "sandbox.terminate",
                resource_type: "external_sandbox",
                target_ref: &target_ref,
                target_tenant_id: target_tenant.as_deref(),
                payload: &payload,
            },
            &submission,
        )
        .await?;

    let api_key = state
        .secret_store
        .get_provider_api_key(&provider_id)
        .await?;

    state
        .cubesandbox_client
        .terminate_sandbox(&provider, api_key.as_deref(), &clean_sandbox_id)
        .await?;
    let _ = state
        .external_store
        .update_instance_state(&provider_id, &clean_sandbox_id, "terminated", None)
        .await?;

    state
        .record_audit(
            &principal,
            &trace_id.0,
            target,
            AuditDetails::allowed_write(json!({ "terminated": true })),
        )
        .await;

    Ok(Json(json!({
        "terminated": true,
        "provider_id": provider_id,
        "sandbox_id": clean_sandbox_id,
    })))
}

fn verify_hmac_signature(secret: &str, body: &[u8], provided: &str) -> bool {
    let provided_hex = provided
        .trim()
        .strip_prefix("sha256=")
        .unwrap_or(provided.trim());
    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    let expected = mac.finalize().into_bytes();
    let expected_hex: String = expected.iter().map(|b| format!("{b:02x}")).collect();
    if provided_hex.len() != expected_hex.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&a, &b) in provided_hex.as_bytes().iter().zip(expected_hex.as_bytes()) {
        diff |= a.to_ascii_lowercase() ^ b;
    }
    diff == 0
}

#[derive(Debug, Deserialize)]
struct CubeSandboxWebhookBody {
    #[serde(default)]
    pub delivery_id: Option<String>,
    #[serde(default)]
    pub provider_id: Option<String>,
    pub event_type: String,
    #[serde(alias = "sandbox_id", alias = "sandboxId", alias = "resource_id")]
    pub external_resource_id: String,
    #[serde(default)]
    pub tenant_id: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub payload: Option<Value>,
}

/// `POST /admin/api/v1/webhooks/cubesandbox`
///
/// Fail-closed HMAC-SHA256 authenticated webhook ingestion (`AGISTACK_CUBESANDBOX_WEBHOOK_SECRET`),
/// persisting idempotent receipts in `external_webhook_receipts` and reflecting lifecycle changes.
pub async fn cubesandbox_webhook(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    headers: HeaderMap,
    body: Bytes,
) -> AdminResult<Json<Value>> {
    let Some(ref secret) = state.webhook_secret else {
        state.metrics.inc_auth_denied();
        state
            .record_audit_event(NewAuditEvent {
                trace_id: trace_id.0,
                actor_user_id: "webhook:cubesandbox".into(),
                actor_role: "webhook".into(),
                actor_tenant_id: "platform".into(),
                target_tenant_id: None,
                action: "webhook.cubesandbox".into(),
                resource_type: "webhook".into(),
                resource_id: "configuration".into(),
                access_kind: PlatformAuditAccessKind::Write,
                outcome: PlatformAuditOutcome::Denied,
                reason: Some("webhook_secret_not_configured".into()),
                summary: json!({ "body_bytes": body.len() }),
            })
            .await;
        return Err(AdminError::ServiceUnavailable(
            "webhook_secret_not_configured: configure AGISTACK_CUBESANDBOX_WEBHOOK_SECRET to accept CubeSandbox webhooks".into(),
        ));
    };

    let sig = headers
        .get("x-cubesandbox-signature")
        .or_else(|| headers.get("x-webhook-signature"))
        .or_else(|| headers.get("x-signature-256"))
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if sig.is_empty() || !verify_hmac_signature(secret, &body, sig) {
        state.metrics.inc_auth_denied();
        state
            .record_audit_event(NewAuditEvent {
                trace_id: trace_id.0,
                actor_user_id: "webhook:cubesandbox".into(),
                actor_role: "webhook".into(),
                actor_tenant_id: "platform".into(),
                target_tenant_id: None,
                action: "webhook.cubesandbox".into(),
                resource_type: "webhook".into(),
                resource_id: "signature_verification".into(),
                access_kind: PlatformAuditAccessKind::Write,
                outcome: PlatformAuditOutcome::Denied,
                reason: Some("missing or invalid webhook HMAC signature".into()),
                summary: json!({ "body_bytes": body.len() }),
            })
            .await;
        return Err(AdminError::Unauthorized(
            "invalid or missing webhook signature".into(),
        ));
    }

    let parsed: CubeSandboxWebhookBody = serde_json::from_slice(&body)
        .map_err(|e| AdminError::BadRequest(format!("invalid webhook JSON payload: {e}")))?;

    let delivery_id = parsed
        .delivery_id
        .or_else(|| {
            headers
                .get("x-delivery-id")
                .or_else(|| headers.get("x-webhook-id"))
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        })
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            AdminError::BadRequest(
                "delivery_id (body field or X-Delivery-Id header) is required".into(),
            )
        })?;

    let provider_id = parsed
        .provider_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("cubesandbox")
        .to_string();

    let payload_val = parsed
        .payload
        .unwrap_or_else(|| serde_json::from_slice(&body).unwrap_or_else(|_| json!({})));

    let outcome = state
        .external_store
        .record_webhook_receipt(RecordWebhookInput {
            provider_id: provider_id.clone(),
            delivery_id,
            event_type: parsed.event_type.clone(),
            external_resource_id: parsed.external_resource_id.clone(),
            tenant_id: parsed.tenant_id.clone(),
            payload: payload_val,
            processed_status: "processed".into(),
        })
        .await?;

    let (duplicate, receipt): (bool, WebhookReceiptDto) = match outcome {
        WebhookRecordOutcome::Recorded(r) => {
            state.metrics.inc_webhook_received();
            let next_state = parsed.state.as_deref().or_else(|| {
                let ev = parsed.event_type.to_ascii_lowercase();
                if ev.contains("terminate") || ev.contains("kill") || ev.contains("delete") {
                    Some("terminated")
                } else if ev.contains("pause") {
                    Some("paused")
                } else if ev.contains("resume") || ev.contains("start") {
                    Some("running")
                } else {
                    None
                }
            });
            if let Some(st) = next_state {
                let _ = state
                    .external_store
                    .update_instance_state(&provider_id, &parsed.external_resource_id, st, None)
                    .await;
            }
            (false, r)
        }
        WebhookRecordOutcome::Duplicate(r) => {
            state.metrics.inc_webhook_duplicate();
            (true, r)
        }
    };

    Ok(Json(json!({
        "duplicate": duplicate,
        "receipt": receipt,
    })))
}
