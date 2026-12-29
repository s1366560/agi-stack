//! Global network security policy HTTP handlers extracted from
//! `routes_host_admin.rs` to keep both modules compact (`<= 800 LoC`).

use agistack_runtime::{PrincipalContext, HOST_PERM_PERMISSIONS_MANAGE};
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::Json;
use serde_json::{json, Value};

use crate::contracts_host::{
    GlobalNetworkPolicyDto, TestGlobalNetworkPolicyRequest, TestGlobalNetworkPolicyResponse,
    UpdateGlobalNetworkPolicyRequest,
};
use crate::platform_audit::{sanitize_audit_url, AuditWriteSpec, AuditedPrincipal};
use crate::routes_host_admin::require_perm;
use crate::state::ApiState;

pub(super) fn can_manage_network_policy(state: &ApiState, principal: &PrincipalContext) -> bool {
    principal.is_platform_superadmin()
        && require_perm(state, principal, HOST_PERM_PERMISSIONS_MANAGE).is_ok()
}

pub(super) fn can_access_network_policy(state: &ApiState, principal: &PrincipalContext) -> bool {
    if !state.require_auth
        && matches!(
            principal.auth_method.as_str(),
            "none" | "local_dev" | "local_ipc" | "system"
        )
    {
        return true;
    }
    can_manage_network_policy(state, principal)
}

pub(super) async fn get_global_network_policy(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
) -> Result<Json<GlobalNetworkPolicyDto>, (StatusCode, Json<Value>)> {
    if !can_access_network_policy(&state, &principal) {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": "forbidden",
                "detail": "inspecting global network security policy requires platform superadmin privilege"
            })),
        ));
    }
    let can_manage = can_manage_network_policy(&state, &principal);
    Ok(Json(
        state.network_policy.get(&state.profile, can_manage).await,
    ))
}

pub(super) async fn update_global_network_policy(
    State(state): State<ApiState>,
    ctx: AuditedPrincipal,
    Json(req): Json<UpdateGlobalNetworkPolicyRequest>,
) -> Result<Json<GlobalNetworkPolicyDto>, (StatusCode, Json<Value>)> {
    let principal = &ctx.principal;
    let summary = json!({
        "profile": state.profile,
        "revision": req.revision,
        "mode": req.policy.mode,
        "allow_loopback": req.policy.allow_loopback,
        "allow_private_ips": req.policy.allow_private_ips,
    });
    let res = async {
        if !can_manage_network_policy(&state, principal) {
            return Err((
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": "forbidden",
                    "detail": "updating global network security policy requires host administrator privilege"
                })),
            ));
        }
        let updated = state
            .network_policy
            .update(&state.kernel, principal, &state.profile, req)
            .await?;
        Ok(Json(updated))
    }
    .await;
    ctx.audit_write(
        &state,
        AuditWriteSpec {
            target_tenant_id: None,
            action: "admin.network_policy.update",
            resource_type: "network_policy",
            resource_id: &state.profile,
            summary,
        },
        res,
    )
    .await
}

pub(super) async fn test_global_network_policy(
    State(state): State<ApiState>,
    ctx: AuditedPrincipal,
    Json(mut req): Json<TestGlobalNetworkPolicyRequest>,
) -> Result<Json<TestGlobalNetworkPolicyResponse>, (StatusCode, Json<Value>)> {
    let principal = &ctx.principal;
    let safe_url = sanitize_audit_url(&req.url);
    let summary = json!({
        "url": safe_url,
        "purpose": req.purpose,
        "has_draft_policy": req.policy.is_some(),
    });
    let res = async {
        if !can_access_network_policy(&state, principal) {
            return Err((
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": "forbidden",
                    "detail": "testing global network security policy requires platform superadmin privilege"
                })),
            ));
        }
        if req.policy.is_some() && !can_manage_network_policy(&state, principal) {
            // Non-administrators may only test against the active policy, not arbitrary drafts.
            req.policy = None;
        }
        let outcome = state.network_policy.test_url(req).await?;
        Ok(Json(outcome))
    }
    .await;
    ctx.audit_write(
        &state,
        AuditWriteSpec {
            target_tenant_id: None,
            action: "admin.network_policy.test",
            resource_type: "network_policy",
            resource_id: &state.profile,
            summary,
        },
        res,
    )
    .await
}
