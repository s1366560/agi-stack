//! Host authentication, API key (`as_sk_`), and revocable device token (`as_dev_`) routes.
//!
//! Extracted from `routes_host_admin.rs` to keep both modules compact and focused.

use std::net::SocketAddr;
use std::sync::Arc;

use agistack_runtime::{PrincipalContext, HOST_PERM_TENANTS_ADMIN};
use agistack_vault_auth::{sign_session_token, AuthClaims, LoginError, TenantRole};
use axum::extract::{ConnectInfo, Extension, Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::contracts_device_auth::RevokeKeyResponse;
use crate::contracts_host::{
    ApiKeySummaryDto, AuthLoginRequest, AuthLoginResponse, AuthOrganization,
    AuthOrganizationChoice, MintApiKeyRequest, MintApiKeyResponse, PrincipalDto,
};
use crate::login_rate_limit::LoginLimitError;
use crate::platform_audit::{
    outcome_and_reason_for_error, record_login_audit, resolve_trace_id, AuditWriteSpec,
    AuditedPrincipal, HostAuditOutcome, LoginAuditActor, LoginAuditContext, RequestTraceId,
};
use crate::routes_host_admin::{bad_req, ensure_role_assignable, require_perm};
use crate::state::{ApiState, AuthSessionId};

#[path = "routes_host_device_auth.rs"]
mod device_auth;

pub fn host_auth_routes() -> Router<ApiState> {
    Router::new()
        .route("/auth/login", post(auth_login))
        .route("/auth/logout", post(auth_logout))
        .route("/auth/me", get(auth_me))
        .route(
            "/auth/preferences",
            get(crate::routes_host_preferences::get_auth_preferences)
                .patch(crate::routes_host_preferences::update_auth_preferences),
        )
        .route(
            "/auth/me/notification-preferences",
            get(crate::notification_preferences::read).put(crate::notification_preferences::update),
        )
        .route("/auth/api-keys", get(list_api_keys).post(create_api_key))
        .route("/auth/api-keys/{id}", delete(revoke_api_key))
        .route(
            "/auth/device-tokens",
            post(device_auth::create_device_token),
        )
        .route(
            "/auth/device-tokens/{id}",
            delete(device_auth::revoke_device_token),
        )
        .route(
            "/auth/devices/{device_id}/tokens",
            delete(device_auth::revoke_tokens_for_device),
        )
}

async fn auth_login(
    State(state): State<ApiState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    trace: Option<Extension<RequestTraceId>>,
    headers: HeaderMap,
    Json(req): Json<AuthLoginRequest>,
) -> Response {
    let req_locale = crate::routes_host_preferences::resolve_request_locale(&headers);
    let no_store = || [(header::CACHE_CONTROL, "no-store")];
    let trace_id = resolve_trace_id(trace.as_ref().map(|Extension(t)| t.0.as_str()));
    let client_ip = connect_info
        .map(|Extension(ConnectInfo(addr))| addr.ip().to_string())
        .unwrap_or_else(|| "unknown".into());
    let email_norm = req.email.trim().to_ascii_lowercase();
    let req_tenant = req.tenant_id.clone();
    let pre_ctx = LoginAuditContext {
        trace_id: &trace_id,
        email_norm: &email_norm,
        client_ip: &client_ip,
        target_tenant_id: req_tenant.as_deref(),
    };

    if req.email.trim().is_empty() || req.password.is_empty() {
        state.metrics.record_auth_failure(
            crate::metrics::AuthMethodLabel::Login,
            crate::metrics::AuthFailureReason::Missing,
        );
        record_login_audit(
            &state,
            &pre_ctx,
            None,
            HostAuditOutcome::Denied,
            Some("email and password are required".into()),
        )
        .await;
        return (
            no_store(),
            bad_req("email and password are required".into()),
        )
            .into_response();
    }

    let unavailable = || {
        let msg = agistack_i18n::render_message(
            req_locale,
            agistack_i18n::ServerMessageKey::GovernanceServiceUnavailable,
            &[],
        );
        let mut resp = (
            StatusCode::SERVICE_UNAVAILABLE,
            no_store(),
            Json(json!({
                "error": "login unavailable",
                "code": "service_unavailable",
                "message": msg,
            })),
        )
            .into_response();
        crate::routes_host_preferences::attach_locale_headers(&mut resp, req_locale);
        resp
    };

    // Enforce sliding-window per-email & per-IP limits plus per-IP concurrency cap
    // in front of the global bcrypt semaphore so one attacker IP cannot starve tenants.
    let permit = match state.login_limiter.acquire(&client_ip, &email_norm) {
        Ok(permit) => permit,
        Err(LoginLimitError::RateLimited { retry_after_secs }) => {
            state.metrics.record_auth_failure(
                crate::metrics::AuthMethodLabel::Login,
                crate::metrics::AuthFailureReason::RateLimited,
            );
            record_login_audit(
                &state,
                &pre_ctx,
                None,
                HostAuditOutcome::Denied,
                Some("too many login attempts".into()),
            )
            .await;
            let retry_secs = retry_after_secs.max(1);
            let retry_val = retry_secs.to_string();
            let msg = agistack_i18n::render_message(
                req_locale,
                agistack_i18n::ServerMessageKey::AuthRateLimited,
                &[("retry_after_secs", &retry_val)],
            );
            let mut resp = (
                StatusCode::TOO_MANY_REQUESTS,
                no_store(),
                Json(json!({
                    "error": "too many login attempts",
                    "code": "rate_limited",
                    "params": { "retry_after_secs": retry_secs },
                    "message": msg,
                    "retry_after_secs": retry_secs,
                })),
            )
                .into_response();
            if let Ok(hdr) = HeaderValue::from_str(&retry_val) {
                resp.headers_mut().insert(header::RETRY_AFTER, hdr);
            }
            crate::routes_host_preferences::attach_locale_headers(&mut resp, req_locale);
            return resp;
        }
        Err(LoginLimitError::GlobalConcurrencyExhausted) => {
            record_login_audit(
                &state,
                &pre_ctx,
                None,
                HostAuditOutcome::Failed,
                Some("login concurrency exhausted".into()),
            )
            .await;
            return unavailable();
        }
    };

    let identity = Arc::clone(&state.identity);
    let result = match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        identity.authenticate_user(&req.email, &req.password, req.tenant_id.as_deref())
    })
    .await
    {
        Ok(res) => res,
        Err(_) => {
            record_login_audit(
                &state,
                &pre_ctx,
                None,
                HostAuditOutcome::Failed,
                Some("login worker unavailable".into()),
            )
            .await;
            return unavailable();
        }
    };

    let (user, tenant_id, role) = match result {
        Ok(selected) => {
            state.login_limiter.clear_email_failures(&email_norm);
            selected
        }
        Err(LoginError::Denied) => {
            state.login_limiter.record_email_failure(&email_norm);
            state.metrics.record_auth_failure(
                crate::metrics::AuthMethodLabel::Login,
                crate::metrics::AuthFailureReason::InvalidCredentials,
            );
            record_login_audit(
                &state,
                &pre_ctx,
                None,
                HostAuditOutcome::Denied,
                Some("invalid credentials".into()),
            )
            .await;
            let msg = agistack_i18n::render_message(
                req_locale,
                agistack_i18n::ServerMessageKey::AuthInvalidCredentials,
                &[],
            );
            let mut resp = (
                StatusCode::UNAUTHORIZED,
                no_store(),
                Json(json!({
                    "error": "invalid credentials",
                    "code": "invalid_credentials",
                    "message": msg,
                })),
            )
                .into_response();
            crate::routes_host_preferences::attach_locale_headers(&mut resp, req_locale);
            return resp;
        }
        Err(LoginError::Unavailable) => {
            record_login_audit(
                &state,
                &pre_ctx,
                None,
                HostAuditOutcome::Failed,
                Some("login unavailable".into()),
            )
            .await;
            return unavailable();
        }
        Err(LoginError::OrganizationRequired(options)) => {
            state.login_limiter.clear_email_failures(&email_norm);
            record_login_audit(
                &state,
                &pre_ctx,
                None,
                HostAuditOutcome::Denied,
                Some("organization selection required".into()),
            )
            .await;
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

    let tenant_ctx = LoginAuditContext {
        trace_id: &trace_id,
        email_norm: &email_norm,
        client_ip: &client_ip,
        target_tenant_id: Some(&tenant_id),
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
                    crate::governance::record_governance_denial_metric(
                        &state,
                        &denial,
                        Some("login"),
                    );
                    let (code, err_name, msg) = crate::governance::denial_parts(denial);
                    let body = json!({ "error": err_name, "message": msg });
                    let (outcome, reason) = outcome_and_reason_for_error(code, &body);
                    let actor = LoginAuditActor {
                        user_id: &user.id,
                        role: &effective_role,
                        tenant_id: &tenant_id,
                        resource_id: &user.id,
                    };
                    record_login_audit(&state, &tenant_ctx, Some(actor), outcome, reason).await;
                    return (code, no_store(), Json(body)).into_response();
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
    let actor = LoginAuditActor {
        user_id: &user.id,
        role: &effective_role,
        tenant_id: &tenant_id,
        resource_id: &claims.session_id,
    };
    let Ok(token) = sign_session_token(&claims, &state.jwt_secret) else {
        record_login_audit(
            &state,
            &tenant_ctx,
            Some(actor),
            HostAuditOutcome::Failed,
            Some("session token signing failed".into()),
        )
        .await;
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
            crate::governance::record_governance_denial_metric(&state, &denial, Some("login"));
            let (code, err_name, msg) = crate::governance::denial_parts(denial);
            let body = json!({ "error": err_name, "message": msg });
            let (outcome, reason) = outcome_and_reason_for_error(code, &body);
            record_login_audit(&state, &tenant_ctx, Some(actor), outcome, reason).await;
            return (code, no_store(), Json(body)).into_response();
        }
    }
    record_login_audit(
        &state,
        &tenant_ctx,
        Some(actor),
        HostAuditOutcome::Allowed,
        None,
    )
    .await;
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
    ctx: AuditedPrincipal,
    Extension(AuthSessionId(session_id)): Extension<AuthSessionId>,
    headers: HeaderMap,
) -> Result<axum::response::Response, (StatusCode, Json<Value>)> {
    let principal = &ctx.principal;
    let res = async {
        require_authenticated(principal)?;
        let revoked = match (session_id.as_deref(), state.governance_guard.as_ref()) {
            (Some(sid), Some(guard)) => {
                guard.revoke_login_session(sid).await.map_err(|denial| {
                    let (code, err_name, msg) = crate::governance::denial_parts(denial);
                    (code, Json(json!({ "error": err_name, "message": msg })))
                })?
            }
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
            if let Ok(cookies) = crate::client_tickets::revoke_lease(&state, &headers, None, true) {
                for cookie in cookies {
                    response.headers_mut().append(header::SET_COOKIE, cookie);
                }
            }
        }
        Ok(response)
    }
    .await;
    let rid = session_id.as_deref().unwrap_or(&principal.user_id);
    ctx.audit_write(
        &state,
        AuditWriteSpec {
            target_tenant_id: Some(&principal.tenant_id),
            action: "auth.logout",
            resource_type: "auth_session",
            resource_id: rid,
            summary: json!({
                "auth_method": principal.auth_method,
                "has_session_id": session_id.is_some(),
            }),
        },
        res,
    )
    .await
}

async fn auth_me(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
    headers: HeaderMap,
) -> Response {
    let accept_lang = crate::routes_host_preferences::extract_accept_language(&headers);
    let (prefs, effective_locale) = crate::routes_host_preferences::resolve_principal_preferences(
        &state,
        &principal,
        accept_lang,
    );
    let mut user = PrincipalDto::from(principal);
    user.project_id = Some(state.project_id);
    user.preferred_locale = prefs.preferred_locale;
    user.preferred_timezone = prefs.preferred_timezone;
    user.tenant_default_locale = prefs.tenant_default_locale;
    user.tenant_default_timezone = prefs.tenant_default_timezone;
    user.effective_locale = Some(prefs.effective_locale);
    user.effective_timezone = Some(prefs.effective_timezone);
    let mut resp = Json(user).into_response();
    crate::routes_host_preferences::attach_locale_headers(&mut resp, effective_locale);
    resp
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
    ctx: AuditedPrincipal,
    role_ext: Option<Extension<crate::state::CredentialRole>>,
    Json(req): Json<MintApiKeyRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<Value>)> {
    let principal = &ctx.principal;
    let label_audit = req.label.trim().to_string();
    let requested_role = req.role.clone();
    let res: Result<MintApiKeyResponse, (StatusCode, Json<Value>)> = async {
        require_perm(&state, principal, HOST_PERM_TENANTS_ADMIN)?;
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
        ensure_role_assignable(principal, role)?;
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
        Ok(MintApiKeyResponse {
            key_id: summary.id,
            prefix: minted.key_prefix,
            plaintext_key: minted.plaintext_once,
            label,
            role: role.as_str().to_string(),
        })
    }
    .await;
    match res {
        Ok(body) => {
            ctx.record_write(
                &state,
                AuditWriteSpec {
                    target_tenant_id: Some(&principal.tenant_id),
                    action: "auth.api_key.create",
                    resource_type: "api_key",
                    resource_id: &body.key_id,
                    summary: json!({
                        "label": body.label,
                        "role": body.role,
                        "key_prefix": body.prefix,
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
                    action: "auth.api_key.create",
                    resource_type: "api_key",
                    resource_id: if label_audit.is_empty() {
                        "invalid"
                    } else {
                        &label_audit
                    },
                    summary: json!({ "label": label_audit, "requested_role": requested_role }),
                },
                outcome,
                reason,
            )
            .await;
            Err((status, body))
        }
    }
}

async fn revoke_api_key(
    State(state): State<ApiState>,
    ctx: AuditedPrincipal,
    Path(key_id): Path<String>,
) -> Result<Json<RevokeKeyResponse>, (StatusCode, Json<Value>)> {
    let principal = &ctx.principal;
    let clean_id = key_id.trim().to_string();
    let res = (|| {
        require_perm(&state, principal, HOST_PERM_TENANTS_ADMIN)?;
        let revoked = state
            .identity
            .revoke_api_key(&principal.tenant_id, &clean_id, None)
            .map_err(bad_req)?;
        if !revoked {
            return Err((
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "api key not found" })),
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
            action: "auth.api_key.revoke",
            resource_type: "api_key",
            resource_id: &clean_id,
            summary: json!({ "key_id": clean_id }),
        },
        res,
    )
    .await
}

pub(super) fn require_authenticated(
    principal: &PrincipalContext,
) -> Result<(), (StatusCode, Json<Value>)> {
    if principal.auth_method == "none" || principal.user_id.trim().is_empty() {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "authentication required" })),
        ));
    }
    Ok(())
}
