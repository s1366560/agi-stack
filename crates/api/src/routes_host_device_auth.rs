//! Revocable least-privilege device token (`as_dev_`) routes extracted from
//! `routes_host_auth.rs` to keep both modules compact (`<= 800 LoC`).

use agistack_runtime::HOST_PERM_TENANTS_ADMIN;
use agistack_vault_auth::TenantRole;
use axum::extract::{Extension, Path, State};
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::contracts_device_auth::{
    MintDeviceTokenRequest, MintDeviceTokenResponse, RevokeDeviceTokensResponse, RevokeKeyResponse,
};
use crate::platform_audit::{
    outcome_and_reason_for_error, AuditWriteSpec, AuditedPrincipal, HostAuditOutcome,
};
use crate::routes_host_admin::{bad_req, require_perm};
use crate::routes_host_auth::require_authenticated;
use crate::state::ApiState;

/// Mint a revocable, least-privilege `as_dev_` token bound to `(tenant_id, user_id, device_id)`.
/// Regular `member` (and above) can mint for their own device; `viewer` is rejected (403);
/// minted role is ALWAYS capped at `TenantRole::Member` (never `admin`/`owner`/`superadmin`).
pub(super) async fn create_device_token(
    State(state): State<ApiState>,
    ctx: AuditedPrincipal,
    role_ext: Option<Extension<crate::state::CredentialRole>>,
    Json(req): Json<MintDeviceTokenRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<Value>)> {
    let principal = &ctx.principal;
    let device_id_audit = req.device_id.trim().to_string();
    let res: Result<MintDeviceTokenResponse, (StatusCode, Json<Value>)> = async {
        require_authenticated(principal)?;
        if principal.auth_method == "device_token" {
            return Err((
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": "forbidden",
                    "detail": "device tokens cannot mint additional device tokens"
                })),
            ));
        }
        let caller_role = if matches!(principal.auth_method.as_str(), "jwt" | "api_key") {
            role_ext
                .as_ref()
                .and_then(|Extension(crate::state::CredentialRole(raw))| TenantRole::parse(raw))
                .or_else(|| {
                    state
                        .identity
                        .get_membership_role(&principal.tenant_id, &principal.user_id)
                        .ok()
                        .flatten()
                })
                .ok_or_else(|| {
                    (
                        StatusCode::FORBIDDEN,
                        Json(json!({
                            "error": "forbidden",
                            "detail": "unable to verify caller tenant membership role"
                        })),
                    )
                })?
        } else {
            TenantRole::parse(&principal.role).ok_or_else(|| {
                (
                    StatusCode::FORBIDDEN,
                    Json(json!({ "error": "forbidden", "detail": "unknown principal role" })),
                )
            })?
        };
        if caller_role < TenantRole::Member {
            return Err((
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": "forbidden",
                    "detail": "viewer role cannot mint device tokens"
                })),
            ));
        }

        let device_id = req.device_id.trim().to_string();
        let label = req
            .device_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(device_id.as_str())
            .to_string();
        // Least-privilege cap: device tokens never carry tenant-admin/owner/superadmin privileges.
        let device_role = TenantRole::Member;
        let quota_res_id = if let Some(ref guard) = state.governance_guard {
            let idem = format!(
                "device_token:{}:{}",
                principal.tenant_id,
                Uuid::new_v4().simple()
            );
            guard
                .reserve_api_quota(
                    &principal.tenant_id,
                    crate::governance::ApiQuotaDimension::ApiKeys,
                    1,
                    &format!("device_token:{device_id}"),
                    &idem,
                )
                .await
                .map_err(|denial| {
                    crate::governance::record_api_quota_denial(
                        &state,
                        crate::governance::ApiQuotaDimension::ApiKeys,
                        &denial,
                    );
                    crate::governance::denial_to_json_err(denial)
                })?
        } else {
            None
        };
        let (summary, minted) = match state.identity.mint_device_token(
            &principal.tenant_id,
            &principal.user_id,
            &device_id,
            &label,
            device_role,
        ) {
            Ok(res) => {
                if let (Some(guard), Some(res_id)) = (&state.governance_guard, quota_res_id) {
                    let _ = guard.commit_api_quota(&res_id).await;
                }
                res
            }
            Err(err) => {
                if let (Some(guard), Some(res_id)) = (&state.governance_guard, quota_res_id) {
                    guard.release_api_quota(&res_id).await;
                }
                return Err(bad_req(err));
            }
        };

        Ok(MintDeviceTokenResponse {
            key_id: summary.id,
            device_id,
            prefix: minted.key_prefix,
            token: minted.plaintext_once,
            role: device_role.as_str().to_string(),
        })
    }
    .await;
    match res {
        Ok(body) => {
            ctx.record_write(
                &state,
                AuditWriteSpec {
                    target_tenant_id: Some(&principal.tenant_id),
                    action: "auth.device_token.create",
                    resource_type: "device_token",
                    resource_id: &body.key_id,
                    summary: json!({
                        "device_id": body.device_id,
                        "key_prefix": body.prefix,
                        "role": body.role,
                    }),
                },
                HostAuditOutcome::Allowed,
                None,
            )
            .await;
            Ok(([(header::CACHE_CONTROL, "no-store")], Json(body)))
        }
        Err((status, body)) => {
            let (outcome, reason) = outcome_and_reason_for_error(status, &body.0);
            ctx.record_write(
                &state,
                AuditWriteSpec {
                    target_tenant_id: Some(&principal.tenant_id),
                    action: "auth.device_token.create",
                    resource_type: "device_token",
                    resource_id: &device_id_audit,
                    summary: json!({ "device_id": device_id_audit }),
                },
                outcome,
                reason,
            )
            .await;
            Err((status, body))
        }
    }
}

pub(super) async fn revoke_device_token(
    State(state): State<ApiState>,
    ctx: AuditedPrincipal,
    Path(key_id): Path<String>,
) -> Result<Json<RevokeKeyResponse>, (StatusCode, Json<Value>)> {
    let principal = &ctx.principal;
    let clean_id = key_id.trim().to_string();
    let res = (|| {
        require_authenticated(principal)?;
        let is_tenant_admin = require_perm(&state, principal, HOST_PERM_TENANTS_ADMIN).is_ok();
        let caller_user_filter = (!is_tenant_admin).then_some(principal.user_id.as_str());
        let revoked = state
            .identity
            .revoke_device_token(&principal.tenant_id, &clean_id, caller_user_filter)
            .map_err(bad_req)?;
        if !revoked {
            return Err((
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "device token not found" })),
            ));
        }
        Ok(Json(RevokeKeyResponse {
            key_id: clean_id.clone(),
            revoked: true,
        }))
    })();
    ctx.audit_write(
        &state,
        AuditWriteSpec {
            target_tenant_id: Some(&principal.tenant_id),
            action: "auth.device_token.revoke",
            resource_type: "device_token",
            resource_id: &clean_id,
            summary: json!({ "key_id": clean_id }),
        },
        res,
    )
    .await
}

pub(super) async fn revoke_tokens_for_device(
    State(state): State<ApiState>,
    ctx: AuditedPrincipal,
    Path(device_id): Path<String>,
) -> Result<Json<RevokeDeviceTokensResponse>, (StatusCode, Json<Value>)> {
    let principal = &ctx.principal;
    let clean_device = device_id.trim().to_string();
    let res = (|| {
        require_authenticated(principal)?;
        if clean_device.is_empty() {
            return Err(bad_req("device_id must not be empty".into()));
        }
        let revoked_count = state
            .identity
            .revoke_device_tokens(&principal.tenant_id, &principal.user_id, &clean_device)
            .map_err(bad_req)?;
        Ok(Json(RevokeDeviceTokensResponse {
            device_id: clean_device.clone(),
            revoked_count,
        }))
    })();
    ctx.audit_write(
        &state,
        AuditWriteSpec {
            target_tenant_id: Some(&principal.tenant_id),
            action: "auth.device_token.revoke",
            resource_type: "device",
            resource_id: &clean_device,
            summary: json!({ "device_id": clean_device, "scope": "all_for_device" }),
        },
        res,
    )
    .await
}
