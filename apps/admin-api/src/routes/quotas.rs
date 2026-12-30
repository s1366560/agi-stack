//! Tenant quota policy, authoritative usage breakdown, reservation, and usage ledger routes.

use agistack_admin_contracts::{
    QuotaReservationDto, TenantQuotaPolicyDto, TenantUsageSummaryDto, UpdateTenantQuotaRequest,
    UsageLedgerEventDto,
};
use axum::extract::{Extension, Path, Query, State};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use crate::auth::{require_superadmin, AdminPrincipal, AuditTarget, RequestTraceId};
use crate::error::AdminResult;
use crate::state::{AppState, AuditDetails};

#[derive(Debug, Deserialize, Default)]
pub struct ReservationsQuery {
    #[serde(default)]
    pub active_only: bool,
}

#[derive(Debug, Deserialize, Default)]
pub struct LedgerQuery {
    pub limit: Option<usize>,
}

/// `GET /admin/api/v1/tenants/{tenant_id}/quota`
pub async fn get_quota(
    State(state): State<AppState>,
    Path(tenant_id): Path<String>,
) -> AdminResult<Json<TenantQuotaPolicyDto>> {
    let policy = state.quota_ledger.get_policy(&tenant_id).await?;
    Ok(Json(policy))
}

/// `PUT /admin/api/v1/tenants/{tenant_id}/quota` (PlatformSuperadmin only, optimistic concurrency)
pub async fn update_quota(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path(tenant_id): Path<String>,
    Json(req): Json<UpdateTenantQuotaRequest>,
) -> AdminResult<Json<TenantQuotaPolicyDto>> {
    require_superadmin(
        &state,
        &principal,
        &trace_id.0,
        AuditTarget {
            action: "admin.quotas.update",
            resource_type: "quota_policy",
            resource_id: &tenant_id,
            target_tenant_id: Some(&tenant_id),
        },
    )
    .await?;

    let mode = req
        .enforcement_mode
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("enforce");
    let updated = state
        .quota_ledger
        .upsert_policy(
            &tenant_id,
            req.expected_revision,
            mode,
            req.limits,
            &principal.user_id,
        )
        .await?;

    state
        .record_audit(
            &principal,
            &trace_id.0,
            AuditTarget {
                action: "admin.quotas.update",
                resource_type: "quota_policy",
                resource_id: &tenant_id,
                target_tenant_id: Some(&tenant_id),
            },
            AuditDetails::allowed_write(json!({
                "revision": updated.revision,
                "enforcement_mode": updated.enforcement_mode,
            })),
        )
        .await;

    Ok(Json(updated))
}

/// `GET /admin/api/v1/tenants/{tenant_id}/usage`
pub async fn get_usage(
    State(state): State<AppState>,
    Path(tenant_id): Path<String>,
) -> AdminResult<Json<TenantUsageSummaryDto>> {
    let summary = state.quota_ledger.summarize_usage(&tenant_id).await?;
    Ok(Json(summary))
}

/// `GET /admin/api/v1/tenants/{tenant_id}/reservations`
pub async fn list_reservations(
    State(state): State<AppState>,
    Path(tenant_id): Path<String>,
    Query(query): Query<ReservationsQuery>,
) -> AdminResult<Json<Vec<QuotaReservationDto>>> {
    let items = state
        .quota_ledger
        .list_reservations(&tenant_id, query.active_only)
        .await?;
    Ok(Json(items))
}

/// `GET /admin/api/v1/tenants/{tenant_id}/ledger`
pub async fn list_ledger(
    State(state): State<AppState>,
    Path(tenant_id): Path<String>,
    Query(query): Query<LedgerQuery>,
) -> AdminResult<Json<Vec<UsageLedgerEventDto>>> {
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    let events = state
        .quota_ledger
        .list_usage_ledger(&tenant_id, limit)
        .await?;
    Ok(Json(events))
}
