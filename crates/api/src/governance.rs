//! Authoritative tenant suspension and platform superadmin gates in the Data Plane Host
//! (`crates/api` + `apps/host`) backed by shared PostgreSQL governance state.
//!
//! Turn concurrency quota admission (`concurrent_turns`) is enforced at the unified business
//! execution boundary inside `agistack_harness::runtime::TurnQuotaPort` rather than HTTP
//! transport lifetimes so HTTP unary/detached requests, WebSocket commands, resumes, and
//! subagent executions share one renewable, cancellation-fenced lease lifecycle.

use agistack_contracts::recovery::FailureDomain;
use agistack_runtime::PrincipalContext;
use async_trait::async_trait;

/// Structured data-plane governance rejection returned before dispatching plugin handlers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GovernanceDenial {
    /// Tenant is `suspended`, `deprovisioning`, or does not exist in the authoritative identity table.
    TenantSuspended(String),
    /// JWT session has been revoked, expired, or does not exist in `user_sessions`.
    SessionRevoked(String),
    /// User is inactive (`users.is_active = false`) or lacks active membership in the tenant.
    UserInactive(String),
    /// Tenant exceeded an authoritative quota limit (e.g. `concurrent_turns`).
    QuotaExceeded(String),
    /// Fail-closed backend storage error during governance check.
    Unavailable(String),
}

/// Authoritative principal access outcome returned by [`TenantGovernanceGuard::verify_principal_access`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifiedPrincipalAccess {
    pub is_platform_superadmin: bool,
}

/// Host-managed quota dimensions enforced directly in `crates/api` before creating resources.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiQuotaDimension {
    Members,
    ApiKeys,
    UiLeases,
}

/// Pluggable data-plane governance guard wired by `apps/host` in Cloud PostgreSQL mode.
#[async_trait]
pub trait TenantGovernanceGuard: Send + Sync {
    /// Ensure `tenant_id` exists and is currently `active` (not `suspended` or `deprovisioning`).
    async fn ensure_tenant_active(&self, tenant_id: &str) -> Result<(), GovernanceDenial>;

    /// Persist a minted login session in the authoritative `user_sessions` table.
    async fn record_login_session(
        &self,
        session_id: &str,
        user_id: &str,
        tenant_id: &str,
        token_hash: &str,
        expires_at_ms: i64,
    ) -> Result<(), GovernanceDenial>;

    /// Revoke an active login session by `session_id`, returning `true` if a row was revoked.
    async fn revoke_login_session(&self, session_id: &str) -> Result<bool, GovernanceDenial>;

    /// Authoritatively verify user active status, membership, tenant status, JWT session
    /// validity, and D-3 effective platform superadmin privilege.
    async fn verify_principal_access(
        &self,
        principal: &PrincipalContext,
        session_id: Option<&str>,
    ) -> Result<VerifiedPrincipalAccess, GovernanceDenial>;

    /// Reserve `amount` units of a host-managed quota dimension before creating a resource.
    /// Returns `Ok(Some(reservation_id))` when enforced (caller must commit on success or
    /// release on error), or `Ok(None)` when quota enforcement is inactive.
    async fn reserve_api_quota(
        &self,
        _tenant_id: &str,
        _dimension: ApiQuotaDimension,
        _amount: u64,
        _resource_ref: &str,
        _idempotency_key: &str,
    ) -> Result<Option<String>, GovernanceDenial> {
        Ok(None)
    }

    /// Commit a previously reserved API quota slot after the resource is durably created.
    async fn commit_api_quota(&self, _reservation_id: &str) -> Result<(), GovernanceDenial> {
        Ok(())
    }

    /// Release a previously reserved API quota slot on failure or rollback.
    async fn release_api_quota(&self, _reservation_id: &str) {}
}

/// Returns true when a Cloud multi-tenant route mutates or probes process-global sandbox
/// infrastructure that must strictly require a platform superadmin principal.
pub(crate) fn requires_cloud_platform_superadmin(
    require_auth: bool,
    plugin_id: &str,
    method: &str,
    relative_path: &str,
) -> bool {
    require_auth
        && plugin_id == "agistack.cloud-sandbox"
        && method == "POST"
        && matches!(relative_path.trim_matches('/'), "configure" | "test")
}

/// Enforce authoritative Data Plane governance and apply D-3 effective platform superadmin
/// promotion/downgrade onto `principal`, returning structured [`GovernanceDenial`] on failure.
pub(crate) async fn check_principal_governance(
    state: &crate::state::ApiState,
    principal: &mut PrincipalContext,
    session_id: Option<&str>,
) -> Result<(), GovernanceDenial> {
    if !state.require_auth
        || matches!(
            principal.auth_method.as_str(),
            "none" | "local_ipc" | "system" | "local_dev"
        )
    {
        return Ok(());
    }
    let Some(guard) = state.governance_guard.as_ref() else {
        return Ok(());
    };
    let access = match guard.verify_principal_access(principal, session_id).await {
        Ok(access) => access,
        Err(denial) => {
            record_governance_denial_metric(state, &denial, Some(principal.auth_method.as_str()));
            return Err(denial);
        }
    };
    let effective_superadmin = access.is_platform_superadmin
        && (principal.auth_method == "jwt"
            || (principal.auth_method != "device_token"
                && principal.role.eq_ignore_ascii_case("superadmin")));
    let member_perms = state
        .kernel
        .permissions()
        .default_permissions_for_role("member");
    let superadmin_perms = state
        .kernel
        .permissions()
        .default_permissions_for_role("superadmin");
    principal.apply_effective_platform_superadmin(
        effective_superadmin,
        member_perms,
        superadmin_perms,
    );
    Ok(())
}

/// Record governance denial metrics (and session-revoked auth failure when applicable).
pub(crate) fn record_governance_denial_metric(
    state: &crate::state::ApiState,
    denial: &GovernanceDenial,
    auth_method: Option<&str>,
) {
    state
        .metrics
        .record_governance_denial(crate::metrics::GovernanceDenialReason::from_denial(denial));
    if matches!(denial, GovernanceDenial::SessionRevoked(_)) {
        let method = auth_method
            .map(crate::metrics::AuthMethodLabel::from_auth_method)
            .unwrap_or(crate::metrics::AuthMethodLabel::Jwt);
        state
            .metrics
            .record_auth_failure(method, crate::metrics::AuthFailureReason::Revoked);
    }
}

/// Record both governance denial and dimension-specific quota denial metrics for API quota gates.
pub(crate) fn record_api_quota_denial(
    state: &crate::state::ApiState,
    dimension: ApiQuotaDimension,
    denial: &GovernanceDenial,
) {
    record_governance_denial_metric(state, denial, None);
    if matches!(denial, GovernanceDenial::QuotaExceeded(_)) {
        state
            .metrics
            .record_quota_denial(crate::metrics::QuotaDimensionLabel::from_api_dimension(
                dimension,
            ));
    }
}

/// Enforce authoritative Data Plane governance for an HTTP/upgrade principal, returning an
/// Axum HTTP error response on denial and updating `principal` in place on success.
pub(crate) async fn enforce_principal_governance(
    state: &crate::state::ApiState,
    principal: &mut PrincipalContext,
    session_id: Option<&str>,
) -> Option<axum::response::Response> {
    enforce_principal_governance_for_locale(
        state,
        principal,
        session_id,
        agistack_i18n::SupportedLocale::En,
    )
    .await
}

/// Locale-aware variant of [`enforce_principal_governance`].
pub(crate) async fn enforce_principal_governance_for_locale(
    state: &crate::state::ApiState,
    principal: &mut PrincipalContext,
    session_id: Option<&str>,
    locale: agistack_i18n::SupportedLocale,
) -> Option<axum::response::Response> {
    match check_principal_governance(state, principal, session_id).await {
        Ok(()) => None,
        Err(denial) => Some(denial_to_response_for_locale(denial, locale)),
    }
}

/// Convert a [`GovernanceDenial`] into a structured Axum `(StatusCode, Json)` error tuple.
pub(crate) fn denial_to_json_err(
    denial: GovernanceDenial,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    denial_to_json_err_for_locale(denial, agistack_i18n::SupportedLocale::En)
}

/// Locale-aware conversion of [`GovernanceDenial`] into `(StatusCode, Json)`.
pub(crate) fn denial_to_json_err_for_locale(
    denial: GovernanceDenial,
    locale: agistack_i18n::SupportedLocale,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    let key = denial_message_key(&denial);
    let (code, err_name, detail) = denial_parts(denial);
    let message = match locale {
        agistack_i18n::SupportedLocale::En => detail,
        other => agistack_i18n::render_message(other, key, &[]),
    };
    (
        code,
        axum::Json(serde_json::json!({
            "error": err_name,
            "code": err_name,
            "message": message,
        })),
    )
}

/// Convert a [`GovernanceDenial`] into a structured Axum HTTP response.
pub(crate) fn denial_to_response(denial: GovernanceDenial) -> axum::response::Response {
    denial_to_response_for_locale(denial, agistack_i18n::SupportedLocale::En)
}

/// Locale-aware conversion of [`GovernanceDenial`] into an HTTP response with
/// `Content-Language` and `Vary: Accept-Language`.
pub(crate) fn denial_to_response_for_locale(
    denial: GovernanceDenial,
    locale: agistack_i18n::SupportedLocale,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let mut resp = denial_to_json_err_for_locale(denial, locale).into_response();
    crate::routes_host_preferences::attach_locale_headers(&mut resp, locale);
    resp
}

fn denial_message_key(denial: &GovernanceDenial) -> agistack_i18n::ServerMessageKey {
    use agistack_i18n::ServerMessageKey;
    match denial {
        GovernanceDenial::TenantSuspended(_) => ServerMessageKey::GovernanceTenantSuspended,
        GovernanceDenial::SessionRevoked(_) => ServerMessageKey::AuthSessionRevoked,
        GovernanceDenial::UserInactive(_) => ServerMessageKey::AuthUserInactive,
        GovernanceDenial::QuotaExceeded(_) => ServerMessageKey::GovernanceQuotaExceeded,
        GovernanceDenial::Unavailable(_) => ServerMessageKey::GovernanceUnavailable,
    }
}

/// Decompose a [`GovernanceDenial`] into `(StatusCode, error_code, message)`.
pub(crate) fn denial_parts(
    denial: GovernanceDenial,
) -> (axum::http::StatusCode, &'static str, String) {
    use axum::http::StatusCode;
    match denial {
        GovernanceDenial::TenantSuspended(m) => (StatusCode::FORBIDDEN, "tenant_suspended", m),
        GovernanceDenial::SessionRevoked(m) => (StatusCode::UNAUTHORIZED, "session_revoked", m),
        GovernanceDenial::UserInactive(m) => (StatusCode::FORBIDDEN, "user_inactive", m),
        GovernanceDenial::QuotaExceeded(m) => (StatusCode::TOO_MANY_REQUESTS, "quota_exceeded", m),
        GovernanceDenial::Unavailable(m) => {
            (StatusCode::SERVICE_UNAVAILABLE, "governance_unavailable", m)
        }
    }
}

/// Decompose a [`GovernanceDenial`] into canonical WebSocket wire `(FailureDomain, code, message)`.
pub(crate) fn ws_denial_parts(denial: GovernanceDenial) -> (FailureDomain, &'static str, String) {
    match denial {
        GovernanceDenial::TenantSuspended(m) => (FailureDomain::Permission, "TENANT_SUSPENDED", m),
        GovernanceDenial::SessionRevoked(m) => (FailureDomain::Permission, "SESSION_REVOKED", m),
        GovernanceDenial::UserInactive(m) => (FailureDomain::Permission, "USER_INACTIVE", m),
        GovernanceDenial::QuotaExceeded(m) => (FailureDomain::Permission, "QUOTA_EXCEEDED", m),
        GovernanceDenial::Unavailable(m) => {
            (FailureDomain::Coordination, "GOVERNANCE_UNAVAILABLE", m)
        }
    }
}

#[cfg(test)]
#[path = "governance_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "governance_pr1a_auth_tests.rs"]
pub(crate) mod governance_pr1a_auth_tests;

#[cfg(test)]
#[path = "governance_pr1a_streams_tests.rs"]
mod governance_pr1a_streams_tests;

#[cfg(test)]
#[path = "governance_pr1a_hardening_tests.rs"]
mod governance_pr1a_hardening_tests;

#[cfg(test)]
#[path = "governance_pr2a_quota_tests.rs"]
mod governance_pr2a_quota_tests;
