//! Portal overview (`/overview`) and tenant lifecycle / cluster-binding routes (`/tenants*`).

use agistack_admin_contracts::{
    AdminOverviewDto, AdminTenantDto, AdminTenantStatus, ConfirmSubmissionDto,
    CreateAdminTenantRequest, FreshnessState, PlatformAuditAccessKind, TenantClusterBindingDto,
    UpdateAdminTenantRequest, UpsertTenantClusterBindingRequest,
};
use agistack_i18n::{normalize_locale_tag, validate_iana_timezone};
use agistack_saas_governance::{now_ms, AuditQueryFilter};
use axum::extract::{Extension, Path, State};
use axum::Json;
use serde_json::json;

use crate::auth::{require_superadmin, AdminPrincipal, AuditTarget, RequestLocale, RequestTraceId};
use crate::error::{AdminError, AdminResult};
use crate::routes::audit::localize_audit_events;
use crate::state::{AppState, AuditDetails, ConfirmRedeemRequest};

fn validate_optional_tenant_preferences(
    default_locale: Option<Option<&str>>,
    default_timezone: Option<Option<&str>>,
) -> AdminResult<()> {
    if let Some(Some(raw)) = default_locale {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && normalize_locale_tag(trimmed).is_none() {
            return Err(AdminError::BadRequest(format!(
                "invalid_locale: invalid BCP-47 locale '{trimmed}'"
            )));
        }
    }
    if let Some(Some(raw)) = default_timezone {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            validate_iana_timezone(trimmed)
                .map_err(|e| AdminError::BadRequest(format!("invalid_timezone: {e}")))?;
        }
    }
    Ok(())
}

/// `GET /admin/api/v1/overview`
pub async fn overview(
    State(state): State<AppState>,
    Extension(principal): Extension<AdminPrincipal>,
    Extension(locale): Extension<RequestLocale>,
) -> AdminResult<Json<AdminOverviewDto>> {
    let tenants = state.auth_store.list_tenants().await?;
    let users = state.auth_store.list_users(None).await?;
    let active_reservations = state.quota_ledger.count_active_reservations_all().await?;
    let active_sandboxes = state.external_store.count_active_sandboxes_all().await?;
    let providers = state.external_store.list_providers().await?;
    let (mut recent_audit, _) = state
        .audit_store
        .query(&AuditQueryFilter {
            limit: 20,
            ..Default::default()
        })
        .await?;
    localize_audit_events(&mut recent_audit, locale.0);

    let operator_status = state.operator_port.operator_status().await.ok();
    let ns_filter = principal.effective_namespace_filter(state.watch_namespace.as_deref());
    let mut clusters = state
        .operator_port
        .list_clusters(ns_filter.as_deref())
        .await
        .unwrap_or_default();

    let bindings = state.auth_store.list_cluster_bindings().await?;
    for c in &mut clusters {
        c.bound_tenant_count = bindings
            .iter()
            .filter(|b| b.cluster_namespace == c.namespace && b.cluster_name == c.name)
            .count() as u64;
    }

    let active_tenants = tenants
        .iter()
        .filter(|t| t.status == AdminTenantStatus::Active)
        .count() as u64;
    let suspended_tenants = tenants
        .iter()
        .filter(|t| t.status == AdminTenantStatus::Suspended)
        .count() as u64;

    let freshness = match operator_status.as_ref().map(|s| s.freshness) {
        Some(FreshnessState::Fresh) => FreshnessState::Fresh,
        Some(FreshnessState::Stale) => FreshnessState::Stale,
        _ => FreshnessState::Unknown,
    };

    Ok(Json(AdminOverviewDto {
        scope: "platform".into(),
        freshness,
        observed_at_ms: now_ms(),
        total_tenants: tenants.len() as u64,
        active_tenants,
        suspended_tenants,
        total_users: users.len() as u64,
        active_reservations,
        active_sandboxes,
        operator_status,
        clusters,
        providers,
        recent_audit,
    }))
}

/// `GET /admin/api/v1/tenants`
pub async fn list_tenants(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
) -> AdminResult<Json<Vec<AdminTenantDto>>> {
    let tenants = state.auth_store.list_tenants().await?;
    state
        .record_audit(
            &principal,
            &trace_id.0,
            AuditTarget {
                action: "admin.tenants.list",
                resource_type: "tenant",
                resource_id: "*",
                target_tenant_id: None,
            },
            AuditDetails::allowed_read(json!({ "count": tenants.len() })),
        )
        .await;
    Ok(Json(tenants))
}

/// `POST /admin/api/v1/tenants` (PlatformSuperadmin only)
pub async fn create_tenant(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Json(req): Json<CreateAdminTenantRequest>,
) -> AdminResult<Json<AdminTenantDto>> {
    require_superadmin(
        &state,
        &principal,
        &trace_id.0,
        AuditTarget {
            action: "admin.tenants.create",
            resource_type: "tenant",
            resource_id: &req.id,
            target_tenant_id: Some(&req.id),
        },
    )
    .await?;

    if let Some(ref binding_req) = req.cluster_binding {
        crate::operator_port::validate_k8s_name(
            &binding_req.cluster_namespace,
            "cluster_namespace",
        )?;
        crate::operator_port::validate_k8s_name(&binding_req.cluster_name, "cluster_name")?;
        if !principal.permits_namespace(
            &binding_req.cluster_namespace,
            state.watch_namespace.as_deref(),
        ) {
            state.metrics.inc_rbac_denied();
            let reason = format!(
                "namespace '{}' is outside watch scope",
                binding_req.cluster_namespace
            );
            state
                .record_audit(
                    &principal,
                    &trace_id.0,
                    AuditTarget {
                        action: "admin.tenants.create",
                        resource_type: "tenant_cluster_binding",
                        resource_id: &req.id,
                        target_tenant_id: Some(&req.id),
                    },
                    AuditDetails::denied(
                        PlatformAuditAccessKind::Write,
                        reason.clone(),
                        json!({ "cluster_namespace": binding_req.cluster_namespace }),
                    ),
                )
                .await;
            return Err(AdminError::Forbidden(reason));
        }
    }

    validate_optional_tenant_preferences(
        req.default_locale.as_deref().map(Some),
        req.default_timezone.as_deref().map(Some),
    )?;

    let tier = req
        .tier
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("standard");
    let mut tenant = state
        .auth_store
        .create_tenant_with_preferences(
            &req.id,
            &req.name,
            tier,
            req.default_locale.as_deref(),
            req.default_timezone.as_deref(),
        )
        .await?;

    if let Some(binding_req) = req.cluster_binding {
        let binding = state
            .auth_store
            .upsert_cluster_binding(
                &tenant.id,
                &binding_req.cluster_namespace,
                &binding_req.cluster_name,
                binding_req.isolation_mode,
            )
            .await?;
        tenant.cluster_binding = Some(binding);
    }

    state
        .record_audit(
            &principal,
            &trace_id.0,
            AuditTarget {
                action: "admin.tenants.create",
                resource_type: "tenant",
                resource_id: &tenant.id,
                target_tenant_id: Some(&tenant.id),
            },
            AuditDetails::allowed_write(json!({
                "name": tenant.name,
                "tier": tenant.tier,
                "default_locale": tenant.default_locale,
                "default_timezone": tenant.default_timezone,
            })),
        )
        .await;

    Ok(Json(tenant))
}

/// `GET /admin/api/v1/tenants/{tenant_id}`
pub async fn get_tenant(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path(tenant_id): Path<String>,
) -> AdminResult<Json<AdminTenantDto>> {
    let tenant = state
        .auth_store
        .get_tenant(&tenant_id)
        .await?
        .ok_or_else(|| AdminError::NotFound(format!("tenant '{tenant_id}' not found")))?;
    state
        .record_audit(
            &principal,
            &trace_id.0,
            AuditTarget {
                action: "admin.tenants.get",
                resource_type: "tenant",
                resource_id: &tenant_id,
                target_tenant_id: Some(&tenant_id),
            },
            AuditDetails::allowed_read(json!({ "status": tenant.status.as_str() })),
        )
        .await;
    Ok(Json(tenant))
}

/// `PATCH /admin/api/v1/tenants/{tenant_id}` (PlatformSuperadmin only; suspend/deprovision requires double-confirm)
pub async fn update_tenant(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path(tenant_id): Path<String>,
    Json(req): Json<UpdateAdminTenantRequest>,
) -> AdminResult<Json<AdminTenantDto>> {
    let audit_action = match req.status {
        Some(AdminTenantStatus::Suspended) => "tenant.suspend",
        Some(AdminTenantStatus::Deprovisioning) => "tenant.deprovision",
        _ => "admin.tenants.update",
    };

    require_superadmin(
        &state,
        &principal,
        &trace_id.0,
        AuditTarget {
            action: audit_action,
            resource_type: "tenant",
            resource_id: &tenant_id,
            target_tenant_id: Some(&tenant_id),
        },
    )
    .await?;

    state
        .auth_store
        .get_tenant(&tenant_id)
        .await?
        .ok_or_else(|| AdminError::NotFound(format!("tenant '{tenant_id}' not found")))?;

    validate_optional_tenant_preferences(
        req.default_locale.as_ref().map(|o| o.as_deref()),
        req.default_timezone.as_ref().map(|o| o.as_deref()),
    )?;

    if let Some(status @ (AdminTenantStatus::Suspended | AdminTenantStatus::Deprovisioning)) =
        req.status
    {
        let submission = ConfirmSubmissionDto {
            confirm_token: req.confirm_token.clone().ok_or_else(|| {
                AdminError::BadRequest(format!(
                    "confirm_token is required to transition tenant '{tenant_id}' to '{}'",
                    status.as_str()
                ))
            })?,
            confirm_phrase: req.confirm_phrase.clone().ok_or_else(|| {
                AdminError::BadRequest("confirm_phrase is required for tenant suspension".into())
            })?,
            idempotency_key: req.idempotency_key.clone().ok_or_else(|| {
                AdminError::BadRequest("idempotency_key is required for tenant suspension".into())
            })?,
        };
        let payload = json!({ "status": status.as_str() });
        state
            .redeem_confirmation(
                &principal,
                ConfirmRedeemRequest {
                    trace_id: &trace_id.0,
                    action: audit_action,
                    resource_type: "tenant",
                    target_ref: &tenant_id,
                    target_tenant_id: Some(&tenant_id),
                    payload: &payload,
                },
                &submission,
            )
            .await?;
    }

    let updated = state
        .auth_store
        .update_tenant_with_preferences(
            &tenant_id,
            req.name.as_deref(),
            req.tier.as_deref(),
            req.status,
            req.default_locale.as_ref().map(|o| o.as_deref()),
            req.default_timezone.as_ref().map(|o| o.as_deref()),
        )
        .await?;

    state
        .record_audit(
            &principal,
            &trace_id.0,
            AuditTarget {
                action: audit_action,
                resource_type: "tenant",
                resource_id: &tenant_id,
                target_tenant_id: Some(&tenant_id),
            },
            AuditDetails::allowed_write(json!({
                "name": updated.name,
                "tier": updated.tier,
                "status": updated.status.as_str(),
                "default_locale": updated.default_locale,
                "default_timezone": updated.default_timezone,
            })),
        )
        .await;

    Ok(Json(updated))
}

/// `PUT /admin/api/v1/tenants/{tenant_id}/cluster-binding` (PlatformSuperadmin only)
pub async fn upsert_cluster_binding(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path(tenant_id): Path<String>,
    Json(req): Json<UpsertTenantClusterBindingRequest>,
) -> AdminResult<Json<TenantClusterBindingDto>> {
    require_superadmin(
        &state,
        &principal,
        &trace_id.0,
        AuditTarget {
            action: "admin.tenants.cluster_binding",
            resource_type: "tenant_cluster_binding",
            resource_id: &tenant_id,
            target_tenant_id: Some(&tenant_id),
        },
    )
    .await?;

    crate::operator_port::validate_k8s_name(&req.cluster_namespace, "cluster_namespace")?;
    crate::operator_port::validate_k8s_name(&req.cluster_name, "cluster_name")?;

    if !principal.permits_namespace(&req.cluster_namespace, state.watch_namespace.as_deref()) {
        state.metrics.inc_rbac_denied();
        let reason = format!(
            "namespace '{}' is outside watch scope",
            req.cluster_namespace
        );
        state
            .record_audit(
                &principal,
                &trace_id.0,
                AuditTarget {
                    action: "admin.tenants.cluster_binding",
                    resource_type: "tenant_cluster_binding",
                    resource_id: &tenant_id,
                    target_tenant_id: Some(&tenant_id),
                },
                AuditDetails::denied(
                    PlatformAuditAccessKind::Write,
                    reason.clone(),
                    json!({ "cluster_namespace": req.cluster_namespace }),
                ),
            )
            .await;
        return Err(AdminError::Forbidden(reason));
    }

    let binding = state
        .auth_store
        .upsert_cluster_binding(
            &tenant_id,
            &req.cluster_namespace,
            &req.cluster_name,
            req.isolation_mode,
        )
        .await?;

    state
        .record_audit(
            &principal,
            &trace_id.0,
            AuditTarget {
                action: "admin.tenants.cluster_binding",
                resource_type: "tenant_cluster_binding",
                resource_id: &tenant_id,
                target_tenant_id: Some(&tenant_id),
            },
            AuditDetails::allowed_write(json!({
                "cluster_namespace": binding.cluster_namespace,
                "cluster_name": binding.cluster_name,
                "isolation_mode": binding.isolation_mode.as_str(),
            })),
        )
        .await;

    Ok(Json(binding))
}
