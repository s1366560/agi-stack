//! Host Data Plane locale & timezone preference routes (`/api/v1/auth/preferences` and
//! `/api/v1/tenants/{id}/preferences`) plus `Accept-Language` / `Content-Language` helpers.

use agistack_i18n::{
    render_message, resolve_effective_locale, resolve_effective_timezone, ServerMessageKey,
    SupportedLocale,
};
use agistack_runtime::{PrincipalContext, HOST_PERM_TENANTS_ADMIN};
use axum::extract::{Extension, Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use crate::contracts_preferences::{
    LocalePreferencesDto, UpdateLocalePreferencesRequest, UpdateTenantLocalePreferencesRequest,
};
use crate::platform_audit::{AuditWriteSpec, AuditedPrincipal};
use crate::routes_host_admin::{ensure_tenant_access, require_perm};
use crate::state::ApiState;

/// Extract raw `Accept-Language` header value, if present and valid UTF-8.
pub(crate) fn extract_accept_language(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Resolve request-only locale from `Accept-Language` (fallback: `en`).
pub(crate) fn resolve_request_locale(headers: &HeaderMap) -> SupportedLocale {
    resolve_effective_locale(None, None, extract_accept_language(headers))
}

/// Attach `Content-Language` and `Vary: Accept-Language` headers to an HTTP response.
pub(crate) fn attach_locale_headers(resp: &mut Response, locale: SupportedLocale) {
    resp.headers_mut().insert(
        header::CONTENT_LANGUAGE,
        HeaderValue::from_static(locale.as_str()),
    );
    let has_accept_lang = resp
        .headers()
        .get_all(header::VARY)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|s| {
            s.split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("accept-language"))
        });
    if !has_accept_lang {
        resp.headers_mut()
            .append(header::VARY, HeaderValue::from_static("Accept-Language"));
    }
}

/// Resolve the 4-level effective locale (`user > tenant > Accept-Language > en`) and
/// 3-level effective timezone (`user > tenant > UTC`) for a principal.
pub(crate) fn resolve_principal_preferences(
    state: &ApiState,
    principal: &PrincipalContext,
    accept_language: Option<&str>,
) -> (LocalePreferencesDto, SupportedLocale) {
    let user_prefs = state
        .identity
        .get_user_locale_preferences(&principal.user_id)
        .unwrap_or_default();
    let tenant_prefs = state
        .identity
        .get_tenant_locale_preferences(&principal.tenant_id)
        .unwrap_or_default();

    let effective_locale = resolve_effective_locale(
        user_prefs.locale.as_deref(),
        tenant_prefs.locale.as_deref(),
        accept_language,
    );
    let effective_timezone = resolve_effective_timezone(
        user_prefs.timezone.as_deref(),
        tenant_prefs.timezone.as_deref(),
    );

    (
        LocalePreferencesDto {
            preferred_locale: user_prefs.locale,
            preferred_timezone: user_prefs.timezone,
            tenant_default_locale: tenant_prefs.locale,
            tenant_default_timezone: tenant_prefs.timezone,
            effective_locale: effective_locale.as_str().to_string(),
            effective_timezone,
        },
        effective_locale,
    )
}

fn extract_invalid_value(detail: &str) -> &str {
    let trimmed = detail.trim();
    if let Some(start) = trimmed.find('\'') {
        if let Some(end) = trimmed[start + 1..].find('\'') {
            return &trimmed[start + 1..start + 1 + end];
        }
    }
    trimmed
}

fn preference_validation_err(err: String, locale: SupportedLocale) -> (StatusCode, Json<Value>) {
    let normalized = err.strip_prefix("plan error: ").unwrap_or(&err);
    if let Some(detail) = normalized.strip_prefix("invalid_locale:") {
        let value = extract_invalid_value(detail);
        let msg = render_message(
            locale,
            ServerMessageKey::PreferenceInvalidLocale,
            &[("value", value)],
        );
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "invalid_locale",
                "code": "invalid_locale",
                "message": msg,
                "params": { "value": value },
                "detail": detail.trim(),
            })),
        );
    }
    if let Some(detail) = normalized.strip_prefix("invalid_timezone:") {
        let value = extract_invalid_value(detail);
        let msg = render_message(
            locale,
            ServerMessageKey::PreferenceInvalidTimezone,
            &[("value", value)],
        );
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "invalid_timezone",
                "code": "invalid_timezone",
                "message": msg,
                "params": { "value": value },
                "detail": detail.trim(),
            })),
        );
    }
    let status = if err.contains("not found") {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::BAD_REQUEST
    };
    let code = if status == StatusCode::NOT_FOUND {
        "not_found"
    } else {
        "bad_request"
    };
    (
        status,
        Json(json!({ "error": err, "code": code, "message": err })),
    )
}

/// `GET /api/v1/auth/preferences`
pub(crate) async fn get_auth_preferences(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
    headers: HeaderMap,
) -> Response {
    let (dto, effective_locale) =
        resolve_principal_preferences(&state, &principal, extract_accept_language(&headers));
    let mut resp = Json(dto).into_response();
    attach_locale_headers(&mut resp, effective_locale);
    resp
}

/// `PATCH /api/v1/auth/preferences`
pub(crate) async fn update_auth_preferences(
    State(state): State<ApiState>,
    ctx: AuditedPrincipal,
    headers: HeaderMap,
    Json(req): Json<UpdateLocalePreferencesRequest>,
) -> Result<Response, (StatusCode, Json<Value>)> {
    let principal = &ctx.principal;
    let accept_lang = extract_accept_language(&headers);
    let (_, req_locale) = resolve_principal_preferences(&state, principal, accept_lang);

    let res: Result<Response, (StatusCode, Json<Value>)> = (|| {
        if principal.auth_method == "none" || principal.user_id.trim().is_empty() {
            let msg = render_message(req_locale, ServerMessageKey::AuthUnauthorized, &[]);
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "unauthorized", "code": "unauthorized", "message": msg })),
            ));
        }
        state
            .identity
            .set_user_locale_preferences(
                &principal.user_id,
                req.preferred_locale.as_ref().map(|o| o.as_deref()),
                req.preferred_timezone.as_ref().map(|o| o.as_deref()),
            )
            .map_err(|e| preference_validation_err(e, req_locale))?;

        let (dto, next_locale) = resolve_principal_preferences(&state, principal, accept_lang);
        let mut resp = Json(dto).into_response();
        attach_locale_headers(&mut resp, next_locale);
        Ok(resp)
    })();

    ctx.audit_write(
        &state,
        AuditWriteSpec {
            target_tenant_id: Some(&principal.tenant_id),
            action: "preferences.update",
            resource_type: "user_preferences",
            resource_id: &principal.user_id,
            summary: json!({
                "preferred_locale": req.preferred_locale,
                "preferred_timezone": req.preferred_timezone,
            }),
        },
        res,
    )
    .await
}

/// `PATCH /api/v1/tenants/{id}/preferences`
pub(crate) async fn update_tenant_preferences(
    State(state): State<ApiState>,
    ctx: AuditedPrincipal,
    Path(tenant_id): Path<String>,
    headers: HeaderMap,
    Json(req): Json<UpdateTenantLocalePreferencesRequest>,
) -> Result<Response, (StatusCode, Json<Value>)> {
    let principal = &ctx.principal;
    let accept_lang = extract_accept_language(&headers);
    let (_, req_locale) = resolve_principal_preferences(&state, principal, accept_lang);

    let res: Result<Response, (StatusCode, Json<Value>)> = (|| {
        require_perm(&state, principal, HOST_PERM_TENANTS_ADMIN)?;
        ensure_tenant_access(principal, &tenant_id)?;
        let updated = state
            .identity
            .set_tenant_locale_preferences(
                &tenant_id,
                req.default_locale.as_ref().map(|o| o.as_deref()),
                req.default_timezone.as_ref().map(|o| o.as_deref()),
            )
            .map_err(|e| preference_validation_err(e, req_locale))?;
        let mut resp = Json(json!({
            "tenant_id": tenant_id,
            "default_locale": updated.locale,
            "default_timezone": updated.timezone,
        }))
        .into_response();
        attach_locale_headers(&mut resp, req_locale);
        Ok(resp)
    })();

    ctx.audit_write(
        &state,
        AuditWriteSpec {
            target_tenant_id: Some(&tenant_id),
            action: "tenant.preferences.update",
            resource_type: "tenant",
            resource_id: &tenant_id,
            summary: json!({
                "default_locale": req.default_locale,
                "default_timezone": req.default_timezone,
            }),
        },
        res,
    )
    .await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use agistack_plugins::PluginManager;
    use agistack_runtime::HostKernel;
    use agistack_vault_auth::{TenantRole, TenantUserStore};
    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use serde_json::Value;
    use tower::ServiceExt;

    use crate::tests::NoopWasmJsExecutor;
    use crate::{build_router, ApiState};

    #[tokio::test]
    async fn auth_preferences_four_level_fallback_and_validation() {
        let dir = std::env::temp_dir().join(format!("agistack-api-i18n-{}", uuid::Uuid::new_v4()));
        let kernel = HostKernel::new("cloud");
        let pm = PluginManager::new("cloud", &dir, kernel.clone(), Arc::new(NoopWasmJsExecutor));
        let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());
        identity.ensure_tenant("acme", "Acme").unwrap();
        let (_, _) = identity
            .create_user(
                "owner@acme.io",
                "Owner",
                "pass1234",
                "acme",
                TenantRole::Owner,
            )
            .unwrap();

        let state = ApiState::new("cloud", kernel, pm, identity)
            .with_require_auth(true)
            .with_jwt_secret(b"i18n-secret".to_vec());
        let app = build_router(state, None);

        let login = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/login")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"email":"owner@acme.io","password":"pass1234","tenant_id":"acme"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let login_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(login.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let token = login_json["token"].as_str().unwrap().to_string();

        // 1. Neither user nor tenant set -> falls back to Accept-Language (zh-CN) & UTC.
        let me_zh = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/auth/me")
                    .header("authorization", format!("Bearer {token}"))
                    .header("accept-language", "zh-CN,zh;q=0.9,en;q=0.8")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(me_zh.status(), StatusCode::OK);
        assert_eq!(
            me_zh.headers().get(header::CONTENT_LANGUAGE).unwrap(),
            "zh-CN"
        );
        let me_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(me_zh.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(me_json["effective_locale"], "zh-CN");
        assert_eq!(me_json["effective_timezone"], "UTC");

        // 2. Set tenant default to zh-CN / Asia/Shanghai -> overrides English Accept-Language.
        let set_tenant = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/v1/tenants/acme/preferences")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"default_locale":"zh-CN","default_timezone":"Asia/Shanghai"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(set_tenant.status(), StatusCode::OK);

        let prefs_from_tenant = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/auth/preferences")
                    .header("authorization", format!("Bearer {token}"))
                    .header("accept-language", "en-US")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(prefs_from_tenant.status(), StatusCode::OK);
        let p_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(prefs_from_tenant.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(p_json["tenant_default_locale"], "zh-CN");
        assert_eq!(p_json["effective_locale"], "zh-CN");
        assert_eq!(p_json["effective_timezone"], "Asia/Shanghai");

        // 3. User preference overrides tenant default.
        let set_user = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/v1/auth/preferences")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"preferred_locale":"en","preferred_timezone":"America/Los_Angeles"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(set_user.status(), StatusCode::OK);
        let u_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(set_user.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(u_json["effective_locale"], "en");
        assert_eq!(u_json["effective_timezone"], "America/Los_Angeles");

        // 4. Clearing user locale with null falls back to tenant default (zh-CN) while keeping user tz.
        let clear_user_locale = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/v1/auth/preferences")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"preferred_locale":null}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(clear_user_locale.status(), StatusCode::OK);
        let cleared: Value = serde_json::from_slice(
            &axum::body::to_bytes(clear_user_locale.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(cleared["preferred_locale"], Value::Null);
        assert_eq!(cleared["effective_locale"], "zh-CN");
        assert_eq!(cleared["effective_timezone"], "America/Los_Angeles");

        // 5. Invalid timezone returns localized structured error code.
        let bad_tz = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/v1/auth/preferences")
                    .header("authorization", format!("Bearer {token}"))
                    .header("accept-language", "zh-CN")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"preferred_timezone":"Mars/Phobos"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_tz.status(), StatusCode::BAD_REQUEST);
        let err_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(bad_tz.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(err_json["code"], "invalid_timezone");
        assert!(err_json["message"].as_str().unwrap().contains("时区"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
