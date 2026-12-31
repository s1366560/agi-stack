//! Authentication (`/auth/login`, `/auth/logout`, `/auth/me`) and
//! double-confirmation challenge issuance (`/confirm-challenges`) routes.

use std::net::{IpAddr, SocketAddr};

use agistack_admin_contracts::{
    AdminLoginRequest, AdminLoginResponse, AdminLogoutResponse, AdminPrincipalDto,
    ConfirmChallengeDto, ConfirmChallengeRequest, PlatformAuditAccessKind, PlatformAuditOutcome,
};
use agistack_saas_governance::{now_ms, ConfirmChallengeInput, NewAuditEvent};
use agistack_vault_auth::{sha256_hex, sign_session_token, AuthClaims, TenantRole};
use axum::extract::{ConnectInfo, Extension, State};
use axum::http::HeaderMap;
use axum::Json;
use serde_json::json;
use uuid::Uuid;

use crate::auth::{
    permissions_for_role, require_namespace_scope, require_operator_or_superadmin,
    require_superadmin, AdminPrincipal, AuditTarget, RequestTraceId,
};
use crate::error::{AdminError, AdminResult};
use crate::operator_port::{validate_k8s_name, validate_safe_path_segment};
use crate::rate_limit::LoginLimitError;
use crate::state::{AppState, AuditDetails};

fn resolve_client_ip(
    headers: &HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    trust_proxy_headers: bool,
) -> String {
    let peer_ip = connect_info
        .map(|Extension(ConnectInfo(addr))| addr.ip().to_string())
        .unwrap_or_else(|| "direct".into());
    if !trust_proxy_headers {
        return peer_ip;
    }
    headers
        .get_all("x-forwarded-for")
        .iter()
        .rev()
        .filter_map(|v| v.to_str().ok())
        .find_map(|s| {
            s.rsplit(',')
                .map(str::trim)
                .find_map(|part| part.parse::<IpAddr>().ok().map(|ip| ip.to_string()))
        })
        .unwrap_or(peer_ip)
}

/// `POST /admin/api/v1/auth/login`
pub async fn login(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    Json(req): Json<AdminLoginRequest>,
) -> AdminResult<Json<AdminLoginResponse>> {
    let normalized_email = req.email.trim().to_ascii_lowercase();
    let client_ip = resolve_client_ip(&headers, connect_info, state.trust_proxy_headers);
    let _permit = state
        .login_limiter
        .acquire(&client_ip, &normalized_email)
        .map_err(|err| match err {
            LoginLimitError::RateLimited { retry_after_secs } => {
                AdminError::RateLimited { retry_after_secs }
            }
            LoginLimitError::GlobalConcurrencyExhausted => AdminError::ServiceUnavailable(
                "login concurrency budget exhausted; retry shortly".into(),
            ),
        })?;

    let identity = match state
        .auth_store
        .authenticate(&normalized_email, &req.password, req.tenant_id.as_deref())
        .await
    {
        Ok(id) => id,
        Err(_) => {
            state.login_limiter.record_email_failure(&normalized_email);
            state.metrics.inc_login_failed();
            state
                .record_audit_event(NewAuditEvent {
                    trace_id: trace_id.0,
                    actor_user_id: "anonymous".into(),
                    actor_role: "unauthenticated".into(),
                    actor_tenant_id: req.tenant_id.unwrap_or_else(|| "unknown".into()),
                    target_tenant_id: None,
                    action: "admin.auth.login".into(),
                    resource_type: "session".into(),
                    resource_id: normalized_email.clone(),
                    access_kind: PlatformAuditAccessKind::Write,
                    outcome: PlatformAuditOutcome::Denied,
                    reason: Some("invalid credentials or inactive account".into()),
                    summary: json!({ "email": normalized_email }),
                })
                .await;
            return Err(AdminError::Unauthorized("invalid email or password".into()));
        }
    };

    let Some(platform_role) = identity.platform_role else {
        state.login_limiter.record_email_failure(&normalized_email);
        state.metrics.inc_auth_denied();
        state
            .record_audit_event(NewAuditEvent {
                trace_id: trace_id.0,
                actor_user_id: identity.user_id.clone(),
                actor_role: identity.tenant_role.clone(),
                actor_tenant_id: identity.tenant_id.clone(),
                target_tenant_id: None,
                action: "admin.auth.login".into(),
                resource_type: "session".into(),
                resource_id: identity.user_id.clone(),
                access_kind: PlatformAuditAccessKind::Write,
                outcome: PlatformAuditOutcome::Denied,
                reason: Some("non-platform user attempted Admin Portal login".into()),
                summary: json!({ "email": identity.email }),
            })
            .await;
        return Err(AdminError::Forbidden(
            "platform governance role required for Admin Portal login".into(),
        ));
    };

    state.login_limiter.clear_email_failures(&normalized_email);
    let issued_at_ms = now_ms();
    let expires_at_ms = issued_at_ms.saturating_add((state.session_ttl_secs as i64) * 1000);
    let session_seed = format!("{}:{}", identity.user_id, Uuid::new_v4());
    let session = state
        .auth_store
        .create_session(
            &identity.user_id,
            &identity.tenant_id,
            &sha256_hex(session_seed.as_bytes()),
            expires_at_ms,
        )
        .await?;

    let issued_at_secs = (issued_at_ms.max(0) / 1000) as u64;
    let expires_at_secs = issued_at_secs.saturating_add(state.session_ttl_secs);
    // Always embed the user's actual tenant membership role into AuthClaims.role (matching
    // crates/api/src/routes_host_auth.rs) so `agistack-host` verifies `has_current_membership`
    // cleanly for D-3 promoted PlatformSuperadmins and elevates live via `platform_role_bindings`.
    let role_for_claim = TenantRole::parse(&identity.tenant_role).unwrap_or(TenantRole::Viewer);
    let claims = AuthClaims {
        user_id: identity.user_id.clone(),
        tenant_id: identity.tenant_id.clone(),
        email: identity.email.clone(),
        role: role_for_claim,
        session_id: session.session_id.clone(),
        issued_at_secs,
        expires_at_secs,
    };
    let access_token = sign_session_token(&claims, &state.secret_key)
        .map_err(|e| AdminError::Internal(format!("sign admin session token: {e}")))?;

    let accept_lang = headers
        .get(axum::http::header::ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let eff_locale = agistack_i18n::resolve_effective_locale(
        identity.preferred_locale.as_deref(),
        identity.tenant_default_locale.as_deref(),
        accept_lang,
    );
    let eff_tz = agistack_i18n::resolve_effective_timezone(
        identity.preferred_timezone.as_deref(),
        identity.tenant_default_timezone.as_deref(),
    );
    let principal_dto = AdminPrincipalDto {
        user_id: identity.user_id.clone(),
        email: identity.email.clone(),
        display_name: identity.display_name.clone(),
        tenant_id: identity.tenant_id.clone(),
        tenant_role: identity.tenant_role.clone(),
        platform_role: Some(platform_role),
        session_id: session.session_id.clone(),
        permissions: permissions_for_role(platform_role),
        is_platform_scope: true,
        preferred_locale: identity.preferred_locale.clone(),
        preferred_timezone: identity.preferred_timezone.clone(),
        tenant_default_locale: identity.tenant_default_locale.clone(),
        tenant_default_timezone: identity.tenant_default_timezone.clone(),
        effective_locale: Some(eff_locale.as_str().to_string()),
        effective_timezone: Some(eff_tz),
    };

    state.metrics.inc_login_success();
    state
        .record_audit_event(NewAuditEvent {
            trace_id: trace_id.0,
            actor_user_id: identity.user_id,
            actor_role: platform_role.as_str().to_string(),
            actor_tenant_id: identity.tenant_id,
            target_tenant_id: None,
            action: "admin.auth.login".into(),
            resource_type: "session".into(),
            resource_id: session.session_id,
            access_kind: PlatformAuditAccessKind::Write,
            outcome: PlatformAuditOutcome::Allowed,
            reason: None,
            summary: json!({ "email": identity.email }),
        })
        .await;

    Ok(Json(AdminLoginResponse {
        access_token,
        token_type: "Bearer".into(),
        expires_in_secs: state.session_ttl_secs,
        principal: principal_dto,
    }))
}

/// `POST /admin/api/v1/auth/logout`
pub async fn logout(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
) -> AdminResult<Json<AdminLogoutResponse>> {
    let revoked = state
        .auth_store
        .revoke_session(&principal.session_id)
        .await?;
    state
        .record_audit(
            &principal,
            &trace_id.0,
            AuditTarget {
                action: "admin.auth.logout",
                resource_type: "session",
                resource_id: &principal.session_id,
                target_tenant_id: None,
            },
            AuditDetails::allowed_write(json!({ "revoked": revoked })),
        )
        .await;
    Ok(Json(AdminLogoutResponse {
        revoked,
        session_id: principal.session_id,
    }))
}

/// `GET /admin/api/v1/auth/me`
pub async fn me(
    Extension(principal): Extension<AdminPrincipal>,
    headers: HeaderMap,
) -> AdminResult<Json<AdminPrincipalDto>> {
    let accept_lang = headers
        .get(axum::http::header::ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    Ok(Json(principal.to_dto_for_accept_language(accept_lang)))
}

/// `GET /admin/api/v1/auth/preferences`
pub async fn get_preferences(
    Extension(principal): Extension<AdminPrincipal>,
    headers: HeaderMap,
) -> AdminResult<Json<agistack_admin_contracts::AdminPreferencesDto>> {
    let accept_lang = headers
        .get(axum::http::header::ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let eff_locale = agistack_i18n::resolve_effective_locale(
        principal.preferred_locale.as_deref(),
        principal.tenant_default_locale.as_deref(),
        accept_lang,
    );
    let eff_tz = agistack_i18n::resolve_effective_timezone(
        principal.preferred_timezone.as_deref(),
        principal.tenant_default_timezone.as_deref(),
    );
    Ok(Json(agistack_admin_contracts::AdminPreferencesDto {
        preferred_locale: principal.preferred_locale,
        preferred_timezone: principal.preferred_timezone,
        tenant_default_locale: principal.tenant_default_locale,
        tenant_default_timezone: principal.tenant_default_timezone,
        effective_locale: eff_locale.as_str().to_string(),
        effective_timezone: eff_tz,
    }))
}

/// `PATCH /admin/api/v1/auth/preferences`
pub async fn update_preferences(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    headers: HeaderMap,
    Json(req): Json<agistack_admin_contracts::UpdateAdminPreferencesRequest>,
) -> AdminResult<axum::response::Response> {
    use axum::response::IntoResponse;

    let (preferred_locale, preferred_timezone) = state
        .auth_store
        .update_user_preferences(
            &principal.user_id,
            req.preferred_locale.as_ref().map(|o| o.as_deref()),
            req.preferred_timezone.as_ref().map(|o| o.as_deref()),
        )
        .await?;

    let accept_lang = headers
        .get(axum::http::header::ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let eff_locale = agistack_i18n::resolve_effective_locale(
        preferred_locale.as_deref(),
        principal.tenant_default_locale.as_deref(),
        accept_lang,
    );
    let eff_tz = agistack_i18n::resolve_effective_timezone(
        preferred_timezone.as_deref(),
        principal.tenant_default_timezone.as_deref(),
    );

    state
        .record_audit(
            &principal,
            &trace_id.0,
            AuditTarget {
                action: "admin.preferences.update",
                resource_type: "user_preferences",
                resource_id: &principal.user_id,
                target_tenant_id: Some(&principal.tenant_id),
            },
            AuditDetails::allowed_write(json!({
                "preferred_locale": preferred_locale,
                "preferred_timezone": preferred_timezone,
            })),
        )
        .await;

    let dto = agistack_admin_contracts::AdminPreferencesDto {
        preferred_locale,
        preferred_timezone,
        tenant_default_locale: principal.tenant_default_locale,
        tenant_default_timezone: principal.tenant_default_timezone,
        effective_locale: eff_locale.as_str().to_string(),
        effective_timezone: eff_tz,
    };
    let mut resp = Json(dto).into_response();
    resp.extensions_mut()
        .insert(crate::auth::EffectiveResponseLocale(eff_locale));
    Ok(resp)
}

/// `POST /admin/api/v1/confirm-challenges`
///
/// Enforces exact role & namespace scope matching the target mutation BEFORE computing blast
/// radius (`impact_summary`, `affected_tenants`, `rollback_guidance`) or signing a short-lived
/// HMAC token bound to `(actor_user_id, session_id, platform_role, action, target_ref,
/// canonical_payload_sha256)`.
pub async fn issue_confirm_challenge(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Json(req): Json<ConfirmChallengeRequest>,
) -> AdminResult<Json<ConfirmChallengeDto>> {
    let action = req.action.trim();
    let target_ref = req.target_ref.trim();
    if action.is_empty() || target_ref.is_empty() {
        return Err(AdminError::BadRequest(
            "action and target_ref must be non-empty".into(),
        ));
    }

    let audit_target = AuditTarget {
        action: "admin.confirm.issue",
        resource_type: "confirm_challenge",
        resource_id: target_ref,
        target_tenant_id: matches!(action, "tenant.suspend" | "tenant.deprovision")
            .then_some(target_ref),
    };

    match action {
        "tenant.suspend" | "tenant.deprovision" => {
            require_superadmin(&state, &principal, &trace_id.0, audit_target).await?;
        }
        "cluster.maintenance"
        | "cluster.restore"
        | "cluster.spec_update"
        | "cubesandbox.delete" => {
            require_operator_or_superadmin(&state, &principal, &trace_id.0, audit_target).await?;
            let Some((ns, name)) = target_ref.split_once('/') else {
                return Err(AdminError::BadRequest(
                    "target_ref for cluster/cubesandbox actions must be '<namespace>/<name>'"
                        .into(),
                ));
            };
            let ns = validate_k8s_name(ns, "namespace")?;
            validate_k8s_name(name, "name")?;
            require_namespace_scope(
                &state,
                &principal,
                &trace_id.0,
                &ns,
                audit_target,
                PlatformAuditAccessKind::Write,
            )
            .await?;
        }
        "sandbox.terminate" => {
            require_operator_or_superadmin(&state, &principal, &trace_id.0, audit_target).await?;
            let Some((provider_id, sandbox_id)) = target_ref.split_once('/') else {
                return Err(AdminError::BadRequest(
                    "target_ref for sandbox.terminate must be '<provider_id>/<sandbox_id>'".into(),
                ));
            };
            if provider_id.trim().is_empty() {
                return Err(AdminError::BadRequest(
                    "provider_id must be non-empty".into(),
                ));
            }
            validate_safe_path_segment(sandbox_id, "sandbox_id")?;
        }
        other => {
            return Err(AdminError::BadRequest(format!(
                "unsupported confirmation action '{other}'"
            )));
        }
    }

    let (impact_summary, affected_tenants, rollback_guidance) =
        compute_blast_radius(&state, action, target_ref).await?;

    let challenge = state
        .confirm_service
        .issue_challenge(ConfirmChallengeInput {
            actor_user_id: &principal.user_id,
            actor_session_id: Some(&principal.session_id),
            actor_platform_role: principal.platform_role.as_str(),
            action,
            target_ref,
            payload: &req.payload,
            impact_summary,
            affected_tenants: affected_tenants.clone(),
            rollback_guidance,
        })?;

    state.metrics.inc_confirm_issued();
    state
        .record_audit(
            &principal,
            &trace_id.0,
            AuditTarget {
                action: "admin.confirm.issue",
                resource_type: "confirm_challenge",
                resource_id: target_ref,
                target_tenant_id: affected_tenants.first().map(String::as_str),
            },
            AuditDetails::allowed_write(json!({
                "requested_action": action,
                "affected_tenant_count": affected_tenants.len(),
                "expires_at_ms": challenge.expires_at_ms,
            })),
        )
        .await;

    Ok(Json(challenge))
}

async fn compute_blast_radius(
    state: &AppState,
    action: &str,
    target_ref: &str,
) -> AdminResult<(String, Vec<String>, String)> {
    match action {
        "tenant.suspend" | "tenant.deprovision" => {
            let tenant = state.auth_store.get_tenant(target_ref).await?;
            let members = tenant.as_ref().map(|t| t.member_count).unwrap_or(0);
            let sessions = tenant.as_ref().map(|t| t.session_count).unwrap_or(0);
            Ok((
                format!(
                    "Will transition tenant '{target_ref}' ({members} members, {sessions} sessions) via {action} and immediately block data-plane traffic"
                ),
                vec![target_ref.to_string()],
                format!("PATCH /admin/api/v1/tenants/{target_ref} with status='active' to restore access"),
            ))
        }
        "cluster.maintenance" | "cluster.restore" | "cluster.spec_update" => {
            let affected = bound_tenants_for_cluster(state, target_ref).await?;
            let summary = format!(
                "Will execute '{action}' on AgiStackCluster '{target_ref}', affecting {} bound tenant(s)",
                affected.len()
            );
            let rollback = match action {
                "cluster.maintenance" => {
                    "Submit cluster.maintenance with paused=false to resume serving replicas"
                }
                "cluster.restore" => {
                    "Trigger a fresh AgiStackRestore referencing a pre-incident AgiStackBackup CR"
                }
                _ => "Re-apply the prior image tag/digest or replica count via PATCH /spec",
            };
            Ok((summary, affected, rollback.into()))
        }
        "sandbox.terminate" => {
            let mut affected = Vec::new();
            if let Some((provider_id, sandbox_id)) = target_ref.split_once('/') {
                if let Ok(Some((inst, _))) =
                    state.external_store.get_instance(provider_id, sandbox_id).await
                {
                    if let Some(tid) = inst.tenant_id {
                        affected.push(tid);
                    }
                }
            }
            Ok((
                format!(
                    "Will force-terminate external sandbox '{target_ref}'; unsaved ephemeral state will be lost"
                ),
                affected,
                "Provision a new sandbox instance from the template catalog; termination cannot be undone".into(),
            ))
        }
        "cubesandbox.delete" => Ok((
            format!("Will delete AgiStackCubeSandbox CR '{target_ref}' and owned stateless control-plane workloads"),
            Vec::new(),
            "Recreate the AgiStackCubeSandbox CR via POST /admin/api/v1/cubesandbox-deployments".into(),
        )),
        _ => Err(AdminError::BadRequest(format!(
            "unsupported confirmation action '{action}'"
        ))),
    }
}

async fn bound_tenants_for_cluster(state: &AppState, target_ref: &str) -> AdminResult<Vec<String>> {
    let Some((ns, name)) = target_ref.split_once('/') else {
        return Ok(Vec::new());
    };
    let bindings = state.auth_store.list_cluster_bindings().await?;
    Ok(bindings
        .into_iter()
        .filter(|b| b.cluster_namespace == ns && b.cluster_name == name)
        .map(|b| b.tenant_id)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn resolve_client_ip_handles_multi_header_and_comma_separated_xff() {
        let peer: SocketAddr = "10.0.0.5:43210".parse().unwrap();

        let mut headers = HeaderMap::new();
        headers.append(
            "x-forwarded-for",
            HeaderValue::from_static("198.51.100.1, 198.51.100.2"),
        );
        headers.append(
            "x-forwarded-for",
            HeaderValue::from_static("203.0.113.7, not-an-ip"),
        );

        // Untrusted proxy mode ignores all X-Forwarded-For headers and uses peer IP.
        assert_eq!(
            resolve_client_ip(&headers, Some(Extension(ConnectInfo(peer))), false),
            "10.0.0.5"
        );

        // Trusted proxy mode walks X-Forwarded-For headers in reverse and picks the rightmost valid IP.
        assert_eq!(
            resolve_client_ip(&headers, Some(Extension(ConnectInfo(peer))), true),
            "203.0.113.7"
        );

        // Comma-separated single header picks the rightmost valid IP (immune to client-prepended spoof).
        let mut single = HeaderMap::new();
        single.insert(
            "x-forwarded-for",
            HeaderValue::from_static("198.51.100.99, 203.0.113.42"),
        );
        assert_eq!(
            resolve_client_ip(&single, Some(Extension(ConnectInfo(peer))), true),
            "203.0.113.42"
        );

        // If the last header line contains only invalid tokens, falls back to the earlier valid IP.
        let mut fallback = HeaderMap::new();
        fallback.append(
            "x-forwarded-for",
            HeaderValue::from_static("198.51.100.8, 203.0.113.19"),
        );
        fallback.append("x-forwarded-for", HeaderValue::from_static("garbage"));
        assert_eq!(
            resolve_client_ip(&fallback, Some(Extension(ConnectInfo(peer))), true),
            "203.0.113.19"
        );
    }
}
