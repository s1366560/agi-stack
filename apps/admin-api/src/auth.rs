//! Live 0-second-revocation authentication middleware, 3-tier Platform RBAC guards,
//! namespace scope enforcement, and trace-correlated audit helper.

use std::fmt;

use agistack_admin_contracts::{
    AdminPrincipalDto, PlatformAuditAccessKind, PlatformAuditOutcome, PlatformRoleDto,
};
use agistack_i18n::{resolve_effective_locale, resolve_effective_timezone, SupportedLocale};
use agistack_saas_governance::{now_ms, NewAuditEvent};
use agistack_vault_auth::verify_session_token;
use axum::extract::{Request, State};
use axum::http::header;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::error::{AdminError, AdminResult};
use crate::state::AppState;

/// Request trace ID attached by the outer trace middleware.
#[derive(Debug, Clone)]
pub struct RequestTraceId(pub String);

/// Negotiated request locale attached by the outer middleware (and upgraded by `auth_middleware`
/// once user/tenant preferences are loaded).
#[derive(Debug, Clone, Copy)]
pub struct RequestLocale(pub SupportedLocale);

/// Effective response locale attached to response extensions by `auth_middleware` or preference
/// handlers so the outer middleware sets `Content-Language` and localizes errors accurately.
#[derive(Debug, Clone, Copy)]
pub struct EffectiveResponseLocale(pub SupportedLocale);

/// Live-verified platform administrator identity attached to every authenticated request.
///
/// Custom `Debug` redacts `raw_bearer_token` so tokens can never leak into logs.
#[derive(Clone)]
pub struct AdminPrincipal {
    pub user_id: String,
    pub email: String,
    pub display_name: String,
    pub tenant_id: String,
    pub tenant_role: String,
    pub platform_role: PlatformRoleDto,
    pub allowed_namespaces: Vec<String>,
    pub session_id: String,
    pub raw_bearer_token: String,
    pub preferred_locale: Option<String>,
    pub preferred_timezone: Option<String>,
    pub tenant_default_locale: Option<String>,
    pub tenant_default_timezone: Option<String>,
}

impl fmt::Debug for AdminPrincipal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdminPrincipal")
            .field("user_id", &self.user_id)
            .field("email", &self.email)
            .field("tenant_id", &self.tenant_id)
            .field("platform_role", &self.platform_role)
            .field("allowed_namespaces", &self.allowed_namespaces)
            .field("session_id", &self.session_id)
            .field("raw_bearer_token", &"[REDACTED]")
            .finish()
    }
}

impl AdminPrincipal {
    pub fn to_dto(&self) -> AdminPrincipalDto {
        self.to_dto_for_accept_language(None)
    }

    pub fn to_dto_for_accept_language(&self, accept_language: Option<&str>) -> AdminPrincipalDto {
        let eff_locale = resolve_effective_locale(
            self.preferred_locale.as_deref(),
            self.tenant_default_locale.as_deref(),
            accept_language,
        );
        let eff_tz = resolve_effective_timezone(
            self.preferred_timezone.as_deref(),
            self.tenant_default_timezone.as_deref(),
        );
        AdminPrincipalDto {
            user_id: self.user_id.clone(),
            email: self.email.clone(),
            display_name: self.display_name.clone(),
            tenant_id: self.tenant_id.clone(),
            tenant_role: self.tenant_role.clone(),
            platform_role: Some(self.platform_role),
            session_id: self.session_id.clone(),
            permissions: permissions_for_role(self.platform_role),
            is_platform_scope: true,
            preferred_locale: self.preferred_locale.clone(),
            preferred_timezone: self.preferred_timezone.clone(),
            tenant_default_locale: self.tenant_default_locale.clone(),
            tenant_default_timezone: self.tenant_default_timezone.clone(),
            effective_locale: Some(eff_locale.as_str().to_string()),
            effective_timezone: Some(eff_tz),
        }
    }

    pub fn is_superadmin(&self) -> bool {
        self.platform_role == PlatformRoleDto::PlatformSuperadmin
    }

    pub fn can_operate_infra(&self) -> bool {
        matches!(
            self.platform_role,
            PlatformRoleDto::PlatformSuperadmin | PlatformRoleDto::PlatformOperator
        )
    }

    /// Effective namespace allowlist for listing resources (`None` = all namespaces).
    ///
    /// - `PlatformSuperadmin`: cluster-wide (or constrained by `watch_namespace`).
    /// - `PlatformOperator`: **fail-closed** when `allowed_namespaces` is empty (`Some(Vec::new())`).
    /// - `PlatformAuditor`: read-only global visibility within `watch_namespace` when
    ///   `allowed_namespaces` is empty, or strictly filtered to `allowed_namespaces` when non-empty.
    pub fn effective_namespace_filter<'a>(
        &'a self,
        watch_namespace: Option<&'a str>,
    ) -> Option<Vec<String>> {
        match self.platform_role {
            PlatformRoleDto::PlatformSuperadmin => watch_namespace.map(|ns| vec![ns.to_string()]),
            PlatformRoleDto::PlatformOperator => {
                if self.allowed_namespaces.is_empty() {
                    return Some(Vec::new());
                }
                match watch_namespace {
                    None => Some(self.allowed_namespaces.clone()),
                    Some(ns) => {
                        if self.allowed_namespaces.iter().any(|a| a == ns) {
                            Some(vec![ns.to_string()])
                        } else {
                            Some(Vec::new())
                        }
                    }
                }
            }
            PlatformRoleDto::PlatformAuditor => {
                match (self.allowed_namespaces.is_empty(), watch_namespace) {
                    (true, None) => None,
                    (true, Some(ns)) => Some(vec![ns.to_string()]),
                    (false, None) => Some(self.allowed_namespaces.clone()),
                    (false, Some(ns)) => {
                        if self.allowed_namespaces.iter().any(|a| a == ns) {
                            Some(vec![ns.to_string()])
                        } else {
                            Some(Vec::new())
                        }
                    }
                }
            }
        }
    }

    /// Check whether this principal is authorized to inspect or operate within `namespace`.
    ///
    /// `PlatformOperator` fails closed (`false`) whenever `allowed_namespaces` is empty.
    pub fn permits_namespace(&self, namespace: &str, watch_namespace: Option<&str>) -> bool {
        let ns = namespace.trim();
        if ns.is_empty() {
            return false;
        }
        if let Some(watched) = watch_namespace {
            if watched != ns {
                return false;
            }
        }
        match self.platform_role {
            PlatformRoleDto::PlatformSuperadmin => true,
            PlatformRoleDto::PlatformOperator => {
                !self.allowed_namespaces.is_empty()
                    && self.allowed_namespaces.iter().any(|a| a == ns)
            }
            PlatformRoleDto::PlatformAuditor => {
                self.allowed_namespaces.is_empty()
                    || self.allowed_namespaces.iter().any(|a| a == ns)
            }
        }
    }
}

/// Deterministic permission matrix for the 3 platform roles.
pub fn permissions_for_role(role: PlatformRoleDto) -> Vec<String> {
    let base: &[&str] = &[
        "admin.overview.read",
        "admin.tenants.read",
        "admin.users.read",
        "admin.quotas.read",
        "admin.clusters.read",
        "admin.providers.read",
        "admin.sandboxes.read",
        "admin.audit.read",
    ];
    let mut perms: Vec<String> = base.iter().map(|s| (*s).to_string()).collect();
    match role {
        PlatformRoleDto::PlatformAuditor => {}
        PlatformRoleDto::PlatformOperator => {
            perms.extend(
                [
                    "admin.clusters.operate",
                    "admin.cubesandbox.operate",
                    "admin.providers.operate",
                    "admin.sandboxes.operate",
                    "admin.confirm.issue",
                ]
                .iter()
                .map(|s| (*s).to_string()),
            );
        }
        PlatformRoleDto::PlatformSuperadmin => {
            perms.extend(
                [
                    "admin.tenants.write",
                    "admin.users.write",
                    "admin.roles.write",
                    "admin.quotas.write",
                    "admin.clusters.operate",
                    "admin.cubesandbox.operate",
                    "admin.providers.operate",
                    "admin.sandboxes.operate",
                    "admin.host.forward_write",
                    "admin.confirm.issue",
                ]
                .iter()
                .map(|s| (*s).to_string()),
            );
        }
    }
    perms
}

/// Extract raw bearer token from `Authorization: Bearer <token>`.
pub fn extract_bearer_token(req: &Request) -> Option<String> {
    let header_val = req.headers().get(header::AUTHORIZATION)?.to_str().ok()?;
    let mut parts = header_val.trim().splitn(2, ' ');
    let scheme = parts.next()?;
    let token = parts.next()?.trim();
    if scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() {
        Some(token.to_string())
    } else {
        None
    }
}

/// Axum middleware enforcing live `user_sessions`, `users.is_active`, and live
/// `platform_role_bindings` verification on EVERY authenticated `/admin/api/v1/*` request.
pub async fn auth_middleware(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Response {
    let trace_id = req
        .extensions()
        .get::<RequestTraceId>()
        .map(|t| t.0.clone())
        .unwrap_or_default();
    let path = req.uri().path().to_string();

    let Some(raw_token) = extract_bearer_token(&req) else {
        state.metrics.inc_auth_denied();
        return AdminError::Unauthorized("missing or malformed bearer token".into())
            .into_response();
    };

    let now_secs = (now_ms().max(0) / 1000) as u64;
    let claims = match verify_session_token(&raw_token, &state.secret_key, now_secs) {
        Ok(c) => c,
        Err(err) => {
            state.metrics.inc_auth_denied();
            return AdminError::Unauthorized(format!("invalid session token: {err}"))
                .into_response();
        }
    };

    let resolved = match state
        .auth_store
        .resolve_active_identity(&claims.user_id, &claims.tenant_id, &claims.session_id)
        .await
    {
        Ok(opt) => opt,
        Err(err) => {
            tracing::error!(error = %err, "failed to verify live admin session");
            return AdminError::from(err).into_response();
        }
    };

    let Some(identity) = resolved else {
        state.metrics.inc_auth_denied();
        return AdminError::Unauthorized(
            "session has been revoked, expired, or account is inactive".into(),
        )
        .into_response();
    };

    let Some(resolved_role) = identity.platform_role else {
        state.metrics.inc_auth_denied();
        let _ = state
            .audit_store
            .record(NewAuditEvent {
                trace_id,
                actor_user_id: identity.user_id.clone(),
                actor_role: identity.tenant_role.clone(),
                actor_tenant_id: identity.tenant_id.clone(),
                target_tenant_id: None,
                action: "admin.access".into(),
                resource_type: "route".into(),
                resource_id: path,
                access_kind: PlatformAuditAccessKind::Read,
                outcome: PlatformAuditOutcome::Denied,
                reason: Some("caller holds no platform governance role".into()),
                summary: json!({ "email": identity.email }),
            })
            .await;
        return AdminError::Forbidden(
            "platform governance role required for Admin Portal access".into(),
        )
        .into_response();
    };

    // `resolve_active_identity` already handles explicit `platform_role_bindings`, excludes
    // explicitly revoked bindings, and supports legacy bootstrap `superadmin` accounts without a
    // `platform_role_bindings` row. Fall back to `(resolved_role, Vec::new())` when no explicit
    // binding row exists so legacy bootstrap superadmins remain interoperable.
    let (platform_role, allowed_namespaces) =
        match state.auth_store.get_platform_role(&identity.user_id).await {
            Ok(Some(binding)) => (binding.role, binding.allowed_namespaces),
            Ok(None) => (resolved_role, Vec::new()),
            Err(err) => {
                tracing::error!(error = %err, "failed to resolve platform role namespace scope");
                return AdminError::from(err).into_response();
            }
        };

    let accept_language = req
        .headers()
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let effective_locale = resolve_effective_locale(
        identity.preferred_locale.as_deref(),
        identity.tenant_default_locale.as_deref(),
        accept_language.as_deref(),
    );
    req.extensions_mut().insert(RequestLocale(effective_locale));
    req.extensions_mut().insert(AdminPrincipal {
        user_id: identity.user_id,
        email: identity.email,
        display_name: identity.display_name,
        tenant_id: identity.tenant_id,
        tenant_role: identity.tenant_role,
        platform_role,
        allowed_namespaces,
        session_id: claims.session_id,
        raw_bearer_token: raw_token,
        preferred_locale: identity.preferred_locale,
        preferred_timezone: identity.preferred_timezone,
        tenant_default_locale: identity.tenant_default_locale,
        tenant_default_timezone: identity.tenant_default_timezone,
    });

    let mut resp = next.run(req).await;
    if resp.extensions().get::<EffectiveResponseLocale>().is_none() {
        resp.extensions_mut()
            .insert(EffectiveResponseLocale(effective_locale));
    }
    resp
}

/// Structured audit metadata describing the target of an access-control check.
#[derive(Debug, Clone, Copy)]
pub struct AuditTarget<'a> {
    pub action: &'a str,
    pub resource_type: &'a str,
    pub resource_id: &'a str,
    pub target_tenant_id: Option<&'a str>,
}

/// Enforce `PlatformSuperadmin` ONLY, persisting an audited `Denied` event on rejection.
pub async fn require_superadmin(
    state: &AppState,
    principal: &AdminPrincipal,
    trace_id: &str,
    target: AuditTarget<'_>,
) -> AdminResult<()> {
    if principal.is_superadmin() {
        return Ok(());
    }
    state.metrics.inc_rbac_denied();
    let reason = format!(
        "action '{}' requires platform_superadmin (caller has '{}')",
        target.action,
        principal.platform_role.as_str()
    );
    state
        .record_audit(
            principal,
            trace_id,
            target,
            crate::state::AuditDetails::denied(
                PlatformAuditAccessKind::Write,
                reason.clone(),
                json!({ "required_role": "platform_superadmin" }),
            ),
        )
        .await;
    Err(AdminError::Forbidden(reason))
}

/// Enforce `PlatformSuperadmin | PlatformOperator`, rejecting `PlatformAuditor` with audited 403.
pub async fn require_operator_or_superadmin(
    state: &AppState,
    principal: &AdminPrincipal,
    trace_id: &str,
    target: AuditTarget<'_>,
) -> AdminResult<()> {
    if principal.can_operate_infra() {
        return Ok(());
    }
    state.metrics.inc_rbac_denied();
    let reason = format!(
        "action '{}' requires platform_operator or platform_superadmin (caller has '{}')",
        target.action,
        principal.platform_role.as_str()
    );
    state
        .record_audit(
            principal,
            trace_id,
            target,
            crate::state::AuditDetails::denied(
                PlatformAuditAccessKind::Write,
                reason.clone(),
                json!({ "required_role": "platform_operator" }),
            ),
        )
        .await;
    Err(AdminError::Forbidden(reason))
}

/// Enforce namespace allowlist and watch_namespace scope, auditing any denial.
pub async fn require_namespace_scope(
    state: &AppState,
    principal: &AdminPrincipal,
    trace_id: &str,
    namespace: &str,
    target: AuditTarget<'_>,
    access_kind: PlatformAuditAccessKind,
) -> AdminResult<()> {
    if principal.permits_namespace(namespace, state.watch_namespace.as_deref()) {
        return Ok(());
    }
    state.metrics.inc_rbac_denied();
    let reason = format!(
        "caller '{}' is not permitted to access namespace '{namespace}'",
        principal.email
    );
    state
        .record_audit(
            principal,
            trace_id,
            target,
            crate::state::AuditDetails::denied(
                access_kind,
                reason.clone(),
                json!({
                    "namespace": namespace,
                    "allowed_namespaces": principal.allowed_namespaces,
                }),
            ),
        )
        .await;
    Err(AdminError::Forbidden(reason))
}
