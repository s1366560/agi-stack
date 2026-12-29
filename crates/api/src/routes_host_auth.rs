//! Host authentication, API key (`as_sk_`), and revocable device token (`as_dev_`) routes.
//!
//! Extracted from `routes_host_admin.rs` to keep both modules compact and focused.

use std::net::SocketAddr;

use agistack_runtime::{PrincipalContext, HOST_PERM_TENANTS_ADMIN};
use agistack_vault_auth::{sign_session_token, AuthClaims, LoginError, TenantRole};
use axum::extract::{ConnectInfo, Extension, Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::contracts_device_auth::{
    MintDeviceTokenRequest, MintDeviceTokenResponse, RevokeDeviceTokensResponse, RevokeKeyResponse,
};
use crate::contracts_host::{
    ApiKeySummaryDto, AuthLoginRequest, AuthLoginResponse, AuthOrganization,
    AuthOrganizationChoice, MintApiKeyRequest, MintApiKeyResponse, PrincipalDto,
};
use crate::login_rate_limit::LoginLimitError;
use crate::routes_host_admin::{bad_req, ensure_role_assignable, require_perm};
use crate::state::{ApiState, AuthSessionId};

pub fn host_auth_routes() -> Router<ApiState> {
    Router::new()
        .route("/auth/login", post(auth_login))
        .route("/auth/logout", post(auth_logout))
        .route("/auth/me", get(auth_me))
        .route(
            "/auth/me/notification-preferences",
            get(crate::notification_preferences::read).put(crate::notification_preferences::update),
        )
        .route("/auth/api-keys", get(list_api_keys).post(create_api_key))
        .route("/auth/api-keys/{id}", delete(revoke_api_key))
        .route("/auth/device-tokens", post(create_device_token))
        .route("/auth/device-tokens/{id}", delete(revoke_device_token))
        .route(
            "/auth/devices/{device_id}/tokens",
            delete(revoke_tokens_for_device),
        )
}

async fn auth_login(
    State(state): State<ApiState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    Json(req): Json<AuthLoginRequest>,
) -> Response {
    let no_store = || [(header::CACHE_CONTROL, "no-store")];
    if req.email.trim().is_empty() || req.password.is_empty() {
        return (
            no_store(),
            bad_req("email and password are required".into()),
        )
            .into_response();
    }
    let client_ip = connect_info
        .map(|Extension(ConnectInfo(addr))| addr.ip().to_string())
        .unwrap_or_else(|| "unknown".into());
    let email_norm = req.email.trim().to_ascii_lowercase();

    let unavailable = || {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            no_store(),
            Json(json!({"error":"login unavailable"})),
        )
            .into_response()
    };

    // Enforce sliding-window per-email & per-IP limits plus per-IP concurrency cap
    // in front of the global bcrypt semaphore so one attacker IP cannot starve tenants.
    let permit = match state.login_limiter.acquire(&client_ip, &email_norm) {
        Ok(permit) => permit,
        Err(LoginLimitError::RateLimited { retry_after_secs }) => {
            let retry_val = retry_after_secs.max(1).to_string();
            let mut resp = (
                StatusCode::TOO_MANY_REQUESTS,
                no_store(),
                Json(json!({
                    "error": "too many login attempts",
                    "retry_after_secs": retry_after_secs.max(1),
                })),
            )
                .into_response();
            if let Ok(hdr) = HeaderValue::from_str(&retry_val) {
                resp.headers_mut().insert(header::RETRY_AFTER, hdr);
            }
            return resp;
        }
        Err(LoginLimitError::GlobalConcurrencyExhausted) => return unavailable(),
    };

    let identity = state.identity;
    let result = match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        identity.authenticate_user(&req.email, &req.password, req.tenant_id.as_deref())
    })
    .await
    {
        Ok(res) => res,
        Err(_) => return unavailable(),
    };

    let (user, tenant_id, role) = match result {
        Ok(selected) => {
            state.login_limiter.clear_email_failures(&email_norm);
            selected
        }
        Err(LoginError::Denied) => {
            state.login_limiter.record_email_failure(&email_norm);
            return (
                StatusCode::UNAUTHORIZED,
                no_store(),
                Json(json!({"error":"invalid credentials"})),
            )
                .into_response();
        }
        Err(LoginError::Unavailable) => return unavailable(),
        Err(LoginError::OrganizationRequired(options)) => {
            state.login_limiter.clear_email_failures(&email_norm);
            let organizations = options
                .into_iter()
                .map(|(id, name)| AuthOrganization { id, name })
                .collect();
            return (
                StatusCode::CONFLICT,
                no_store(),
                Json(AuthOrganizationChoice { organizations }),
            )
                .into_response();
        }
    };

    let mut effective_role = role.as_str().to_string();
    if state.require_auth {
        if let Some(ref guard) = state.governance_guard {
            let probe = PrincipalContext {
                tenant_id: tenant_id.clone(),
                user_id: user.id.clone(),
                email: user.email.clone(),
                role: role.as_str().to_string(),
                permissions: Default::default(),
                auth_method: "login".into(),
            };
            match guard.verify_principal_access(&probe, None).await {
                Ok(access) => {
                    if role == TenantRole::Superadmin && !access.is_platform_superadmin {
                        effective_role = TenantRole::Member.as_str().to_string();
                    } else if access.is_platform_superadmin {
                        effective_role = TenantRole::Superadmin.as_str().to_string();
                    }
                }
                Err(denial) => {
                    let (code, err_name, msg) = crate::governance::denial_parts(denial);
                    return (
                        code,
                        no_store(),
                        Json(json!({ "error": err_name, "message": msg })),
                    )
                        .into_response();
                }
            }
        }
    }

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let claims = AuthClaims {
        user_id: user.id.clone(),
        tenant_id: tenant_id.clone(),
        email: user.email.clone(),
        role,
        session_id: format!("auth-{}", Uuid::new_v4()),
        issued_at_secs: now_secs,
        expires_at_secs: now_secs + 86_400,
    };
    let Ok(token) = sign_session_token(&claims, &state.jwt_secret) else {
        return unavailable();
    };
    if let Some(ref guard) = state.governance_guard {
        let token_hash = agistack_vault_auth::sha256_hex(token.as_bytes());
        let expires_at_ms = i64::try_from(claims.expires_at_secs)
            .unwrap_or(i64::MAX / 1000)
            .saturating_mul(1000);
        if let Err(denial) = guard
            .record_login_session(
                &claims.session_id,
                &user.id,
                &tenant_id,
                &token_hash,
                expires_at_ms,
            )
            .await
        {
            let (code, err_name, msg) = crate::governance::denial_parts(denial);
            return (
                code,
                no_store(),
                Json(json!({ "error": err_name, "message": msg })),
            )
                .into_response();
        }
    }
    (
        no_store(),
        Json(AuthLoginResponse {
            token,
            user_id: user.id,
            email: user.email,
            tenant_id,
            role: effective_role,
        }),
    )
        .into_response()
}

async fn auth_logout(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
    Extension(AuthSessionId(session_id)): Extension<AuthSessionId>,
    headers: HeaderMap,
) -> Result<axum::response::Response, (StatusCode, Json<Value>)> {
    require_authenticated(&principal)?;
    let revoked = match (session_id.as_deref(), state.governance_guard.as_ref()) {
        (Some(sid), Some(guard)) => guard.revoke_login_session(sid).await.map_err(|denial| {
            let (code, err_name, msg) = crate::governance::denial_parts(denial);
            (code, Json(json!({ "error": err_name, "message": msg })))
        })?,
        _ => false,
    };
    let mut response = Json(json!({
        "revoked": revoked,
        "session_id": session_id,
    }))
    .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if principal.auth_method == "jwt" {
        if let Ok(cookies) = crate::client_tickets::revoke(&state, &headers, None) {
            for cookie in cookies {
                response.headers_mut().append(header::SET_COOKIE, cookie);
            }
        }
    }
    Ok(response)
}

async fn auth_me(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
) -> Json<PrincipalDto> {
    let mut user = PrincipalDto::from(principal);
    user.project_id = Some(state.project_id);
    Json(user)
}

async fn list_api_keys(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
) -> Result<Json<Vec<ApiKeySummaryDto>>, (StatusCode, Json<Value>)> {
    require_perm(&state, &principal, HOST_PERM_TENANTS_ADMIN)?;
    let items = state
        .identity
        .list_api_keys(&principal.tenant_id)
        .map_err(bad_req)?;
    Ok(Json(items.into_iter().map(Into::into).collect()))
}

async fn create_api_key(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
    role_ext: Option<Extension<crate::state::CredentialRole>>,
    Json(req): Json<MintApiKeyRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<Value>)> {
    require_perm(&state, &principal, HOST_PERM_TENANTS_ADMIN)?;
    let label = req.label.trim().to_string();
    if label.is_empty() {
        return Err(bad_req("api key label is required".into()));
    }
    let role = match req.role.as_deref() {
        Some(raw) => {
            TenantRole::parse(raw).ok_or_else(|| bad_req(format!("invalid role '{raw}'")))?
        }
        None => TenantRole::Member,
    };
    ensure_role_assignable(&principal, role)?;
    if matches!(
        principal.auth_method.as_str(),
        "jwt" | "api_key" | "device_token"
    ) {
        let Some(max_role) = role_ext
            .as_ref()
            .and_then(|Extension(crate::state::CredentialRole(raw))| TenantRole::parse(raw))
            .or_else(|| {
                state
                    .identity
                    .get_membership_role(&principal.tenant_id, &principal.user_id)
                    .ok()
                    .flatten()
            })
        else {
            return Err((
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": "forbidden",
                    "detail": "unable to verify caller tenant membership role"
                })),
            ));
        };
        if role > max_role {
            return Err((
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": "forbidden",
                    "detail": format!(
                        "cannot mint '{}' api key above caller's tenant membership role '{}'",
                        role.as_str(),
                        max_role.as_str()
                    )
                })),
            ));
        }
    }
    let quota_res_id = if let Some(ref guard) = state.governance_guard {
        let idem = format!(
            "api_key:{}:{}",
            principal.tenant_id,
            Uuid::new_v4().simple()
        );
        guard
            .reserve_api_quota(
                &principal.tenant_id,
                crate::governance::ApiQuotaDimension::ApiKeys,
                1,
                &format!("api_key:{label}"),
                &idem,
            )
            .await
            .map_err(crate::governance::denial_to_json_err)?
    } else {
        None
    };
    let (summary, minted) = match state.identity.mint_tenant_api_key(
        &principal.tenant_id,
        &principal.user_id,
        &label,
        role,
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
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(MintApiKeyResponse {
            key_id: summary.id,
            prefix: minted.key_prefix,
            plaintext_key: minted.plaintext_once,
            label,
            role: role.as_str().to_string(),
        }),
    ))
}

async fn revoke_api_key(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
    Path(key_id): Path<String>,
) -> Result<Json<RevokeKeyResponse>, (StatusCode, Json<Value>)> {
    require_perm(&state, &principal, HOST_PERM_TENANTS_ADMIN)?;
    let revoked = state
        .identity
        .revoke_api_key(&principal.tenant_id, key_id.trim(), None)
        .map_err(bad_req)?;
    if !revoked {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "api key not found" })),
        ));
    }
    Ok(Json(RevokeKeyResponse {
        key_id: key_id.trim().to_string(),
        revoked: true,
    }))
}

fn require_authenticated(principal: &PrincipalContext) -> Result<(), (StatusCode, Json<Value>)> {
    if principal.auth_method == "none" || principal.user_id.trim().is_empty() {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "authentication required" })),
        ));
    }
    Ok(())
}

/// Mint a revocable, least-privilege `as_dev_` token bound to `(tenant_id, user_id, device_id)`.
/// Regular `member` (and above) can mint for their own device; `viewer` is rejected (403);
/// minted role is ALWAYS capped at `TenantRole::Member` (never `admin`/`owner`/`superadmin`).
async fn create_device_token(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
    role_ext: Option<Extension<crate::state::CredentialRole>>,
    Json(req): Json<MintDeviceTokenRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<Value>)> {
    require_authenticated(&principal)?;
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
            .map_err(crate::governance::denial_to_json_err)?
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

    let body = MintDeviceTokenResponse {
        key_id: summary.id,
        device_id,
        prefix: minted.key_prefix,
        token: minted.plaintext_once,
        role: device_role.as_str().to_string(),
    };
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(body)))
}

async fn revoke_device_token(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
    Path(key_id): Path<String>,
) -> Result<Json<RevokeKeyResponse>, (StatusCode, Json<Value>)> {
    require_authenticated(&principal)?;
    let is_tenant_admin = require_perm(&state, &principal, HOST_PERM_TENANTS_ADMIN).is_ok();
    let caller_user_filter = (!is_tenant_admin).then_some(principal.user_id.as_str());
    let revoked = state
        .identity
        .revoke_device_token(&principal.tenant_id, key_id.trim(), caller_user_filter)
        .map_err(bad_req)?;
    if !revoked {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "device token not found" })),
        ));
    }
    Ok(Json(RevokeKeyResponse {
        key_id: key_id.trim().to_string(),
        revoked: true,
    }))
}

async fn revoke_tokens_for_device(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
    Path(device_id): Path<String>,
) -> Result<Json<RevokeDeviceTokensResponse>, (StatusCode, Json<Value>)> {
    require_authenticated(&principal)?;
    let clean_device = device_id.trim().to_string();
    if clean_device.is_empty() {
        return Err(bad_req("device_id must not be empty".into()));
    }
    let revoked_count = state
        .identity
        .revoke_device_tokens(&principal.tenant_id, &principal.user_id, &clean_device)
        .map_err(bad_req)?;
    Ok(Json(RevokeDeviceTokensResponse {
        device_id: clean_device,
        revoked_count,
    }))
}
