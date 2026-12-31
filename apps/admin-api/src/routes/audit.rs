//! Durable platform audit query route (`/admin/api/v1/audit`).

use agistack_admin_contracts::{
    PlatformAuditAccessKind, PlatformAuditEventDto, PlatformAuditOutcome,
    PlatformAuditQueryResponse,
};
use agistack_i18n::{render_audit_summary, SupportedLocale};
use agistack_saas_governance::AuditQueryFilter;
use axum::extract::{Extension, Query, State};
use axum::Json;
use serde::Deserialize;

use crate::auth::RequestLocale;
use crate::error::AdminResult;
use crate::state::AppState;

/// Populate presentation-only `localized_summary` on audit events for `locale` without
/// mutating stored canonical English audit records.
pub(crate) fn localize_audit_events(events: &mut [PlatformAuditEventDto], locale: SupportedLocale) {
    for ev in events {
        let outcome = match ev.outcome {
            PlatformAuditOutcome::Allowed => "allowed",
            PlatformAuditOutcome::Denied => "denied",
            PlatformAuditOutcome::Failed => "failed",
        };
        ev.localized_summary = Some(render_audit_summary(
            locale,
            &ev.action,
            &ev.resource_type,
            &ev.resource_id,
            outcome,
        ));
    }
}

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
    Extension(locale): Extension<RequestLocale>,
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
    let (mut events, total) = state.audit_store.query(&filter).await?;
    localize_audit_events(&mut events, locale.0);
    Ok(Json(PlatformAuditQueryResponse { events, total }))
}
