//! Durable platform audit query route (`/admin/api/v1/audit`).

use agistack_admin_contracts::{
    PlatformAuditAccessKind, PlatformAuditOutcome, PlatformAuditQueryResponse,
};
use agistack_saas_governance::AuditQueryFilter;
use axum::extract::{Query, State};
use axum::Json;
use serde::Deserialize;

use crate::error::AdminResult;
use crate::state::AppState;

#[derive(Debug, Deserialize, Default)]
pub struct AuditQueryParams {
    pub target_tenant_id: Option<String>,
    pub actor_user_id: Option<String>,
    pub action: Option<String>,
    pub access_kind: Option<PlatformAuditAccessKind>,
    pub outcome: Option<PlatformAuditOutcome>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

/// `GET /admin/api/v1/audit`
pub async fn query_audit(
    State(state): State<AppState>,
    Query(params): Query<AuditQueryParams>,
) -> AdminResult<Json<PlatformAuditQueryResponse>> {
    let filter = AuditQueryFilter {
        target_tenant_id: params.target_tenant_id,
        actor_user_id: params.actor_user_id,
        action: params.action,
        access_kind: params.access_kind,
        outcome: params.outcome,
        limit: params.limit.unwrap_or(50).clamp(1, 500),
        offset: params.offset.unwrap_or(0),
    };
    let (events, total) = state.audit_store.query(&filter).await?;
    Ok(Json(PlatformAuditQueryResponse { events, total }))
}
