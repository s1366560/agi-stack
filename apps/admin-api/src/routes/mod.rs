//! Main API Axum router assembly (`/admin/api/v1/*`, `/healthz`, `/readyz`, optional static SPA),
//! trace ID propagation, strict security headers, and fail-closed CORS policy.
//!
//! `/metrics` is intentionally NEVER mounted on this router; it lives exclusively on
//! `build_metrics_router` (`--metrics-bind`).

pub mod audit;
pub mod auth;
pub mod infra;
pub mod observability;
pub mod quotas;
pub mod resources;
pub mod tenants;
pub mod users;

use axum::extract::{Request, State};
use axum::http::{header, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, patch, post, put};
use axum::{Json, Router};
use serde_json::json;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::services::{ServeDir, ServeFile};
use uuid::Uuid;

use crate::auth::{auth_middleware, EffectiveResponseLocale, RequestLocale, RequestTraceId};
use crate::error::localize_error_response;
use crate::metrics::{healthz_handler, readyz_handler};
use crate::state::AppState;
use agistack_i18n::{render_message, resolve_effective_locale, ServerMessageKey, SupportedLocale};

const HEADER_X_REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");
const HEADER_X_CONTENT_TYPE_OPTIONS: HeaderName = HeaderName::from_static("x-content-type-options");
const HEADER_X_FRAME_OPTIONS: HeaderName = HeaderName::from_static("x-frame-options");
const HEADER_REFERRER_POLICY: HeaderName = HeaderName::from_static("referrer-policy");
const HEADER_CSP: HeaderName = HeaderName::from_static("content-security-policy");

async fn trace_and_security_headers(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Response {
    state.metrics.inc_http_request();
    let trace_id = req
        .headers()
        .get(&HEADER_X_REQUEST_ID)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .map(str::to_string)
        .unwrap_or_else(|| format!("adm_{}", Uuid::new_v4().simple()));

    let accept_language = req
        .headers()
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let req_locale = resolve_effective_locale(None, None, accept_language);

    let is_api_path = req.uri().path().starts_with("/admin/api/");
    req.extensions_mut()
        .insert(RequestTraceId(trace_id.clone()));
    req.extensions_mut().insert(RequestLocale(req_locale));

    let resp = next.run(req).await;
    let effective_locale = resp
        .extensions()
        .get::<EffectiveResponseLocale>()
        .map(|l| l.0)
        .unwrap_or(req_locale);
    let mut resp = if is_api_path {
        localize_error_response(resp, effective_locale)
    } else {
        resp
    };
    let headers = resp.headers_mut();
    if let Ok(val) = HeaderValue::from_str(&trace_id) {
        headers.insert(HEADER_X_REQUEST_ID, val);
    }
    headers.insert(
        HEADER_X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(HEADER_X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        HEADER_REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        HEADER_CSP,
        HeaderValue::from_static(
            "default-src 'self'; frame-ancestors 'none'; object-src 'none'; base-uri 'self'",
        ),
    );
    if is_api_path {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        headers.insert(
            header::CONTENT_LANGUAGE,
            HeaderValue::from_static(effective_locale.as_str()),
        );
        let has_accept_lang_vary = headers
            .get_all(header::VARY)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .any(|s| {
                s.split(',')
                    .any(|part| part.trim().eq_ignore_ascii_case("accept-language"))
            });
        if !has_accept_lang_vary {
            headers.append(header::VARY, HeaderValue::from_static("Accept-Language"));
        }
    }
    resp
}

async fn api_not_found(
    locale_ext: Option<axum::extract::Extension<RequestLocale>>,
) -> impl IntoResponse {
    let locale = locale_ext.map(|e| e.0 .0).unwrap_or(SupportedLocale::En);
    let msg = render_message(locale, ServerMessageKey::GovernanceUnknownEndpoint, &[]);
    (
        StatusCode::NOT_FOUND,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({
            "error": {
                "code": "not_found",
                "message": msg,
            }
        })),
    )
}

async fn metrics_not_exposed() -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({
            "error": {
                "code": "not_found",
                "message": "metrics are served exclusively on the internal metrics listener",
            }
        })),
    )
}

/// Build the main Admin Portal HTTP router mounted on `--bind` (`:8080`).
pub fn build_api_router(state: AppState) -> Router {
    let protected = Router::new()
        .route("/auth/logout", post(auth::logout))
        .route("/auth/me", get(auth::me))
        .route(
            "/auth/preferences",
            get(auth::get_preferences).patch(auth::update_preferences),
        )
        .route("/overview", get(tenants::overview))
        .route("/confirm-challenges", post(auth::issue_confirm_challenge))
        .route(
            "/tenants",
            get(tenants::list_tenants).post(tenants::create_tenant),
        )
        .route(
            "/tenants/{tenant_id}",
            get(tenants::get_tenant).patch(tenants::update_tenant),
        )
        .route(
            "/tenants/{tenant_id}/cluster-binding",
            put(tenants::upsert_cluster_binding),
        )
        .route(
            "/tenants/{tenant_id}/memberships/{user_id}",
            put(users::assign_membership).delete(users::remove_membership),
        )
        .route(
            "/tenants/{tenant_id}/quota",
            get(quotas::get_quota).put(quotas::update_quota),
        )
        .route("/tenants/{tenant_id}/usage", get(quotas::get_usage))
        .route(
            "/tenants/{tenant_id}/reservations",
            get(quotas::list_reservations),
        )
        .route("/tenants/{tenant_id}/ledger", get(quotas::list_ledger))
        .route("/users", get(users::list_users).post(users::create_user))
        .route("/users/{user_id}", patch(users::update_user))
        .route("/sessions", get(users::list_sessions))
        .route("/sessions/{session_id}/revoke", post(users::revoke_session))
        .route("/api-keys", get(users::list_api_keys))
        .route("/api-keys/{key_id}/revoke", post(users::revoke_api_key))
        .route(
            "/platform-roles/{user_id}",
            put(users::set_platform_role).delete(users::revoke_platform_role),
        )
        .route("/operator/status", get(infra::operator_status))
        .route("/clusters", get(infra::list_clusters))
        .route("/clusters/{ns}/{name}", get(infra::get_cluster))
        .route(
            "/clusters/{ns}/{name}/spec",
            patch(infra::patch_cluster_spec),
        )
        .route(
            "/clusters/{ns}/{name}/maintenance",
            post(infra::cluster_maintenance),
        )
        .route("/clusters/{ns}/{name}/backups", post(infra::trigger_backup))
        .route(
            "/clusters/{ns}/{name}/restores",
            post(infra::trigger_restore),
        )
        .route(
            "/clusters/{ns}/{name}/cubesandbox/{cs_name}",
            delete(infra::delete_cluster_cubesandbox),
        )
        .route(
            "/clusters/{ns}/{name}/plugins",
            get(observability::cluster_plugins),
        )
        .route(
            "/clusters/{ns}/{name}/workspaces",
            get(observability::cluster_workspaces),
        )
        .route(
            "/clusters/{ns}/{name}/plugins/forward",
            post(observability::forward_plugin_write),
        )
        .route(
            "/clusters/{ns}/{name}/workspaces/{workspace_id}/recover",
            post(observability::forward_workspace_recover),
        )
        .route(
            "/cubesandbox-deployments",
            get(infra::list_cubesandboxes).post(infra::create_cubesandbox),
        )
        .route(
            "/cubesandbox-deployments/{ns}/{name}",
            get(infra::get_cubesandbox)
                .patch(infra::patch_cubesandbox)
                .delete(infra::delete_cubesandbox),
        )
        .route(
            "/providers",
            get(resources::list_providers).post(resources::register_provider),
        )
        .route(
            "/providers/{id}/templates",
            get(resources::list_provider_templates),
        )
        .route(
            "/providers/{id}/sync-templates",
            post(resources::sync_provider_templates),
        )
        .route(
            "/providers/{id}/reconcile",
            post(resources::reconcile_provider),
        )
        .route("/sandboxes", get(resources::list_sandboxes))
        .route(
            "/sandboxes/{provider_id}/{sandbox_id}/terminate",
            post(resources::terminate_sandbox),
        )
        .route(
            "/sandboxes/{provider_id}/{sandbox_id}",
            delete(resources::terminate_sandbox),
        )
        .route("/audit", get(audit::query_audit))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ));

    let webhook_route = Router::new()
        .route(
            "/webhooks/cubesandbox",
            post(resources::cubesandbox_webhook),
        )
        .layer(axum::extract::DefaultBodyLimit::max(256 * 1024));

    let public_api = Router::new()
        .route("/auth/login", post(auth::login))
        .merge(webhook_route);

    let api_v1 = public_api.merge(protected).fallback(api_not_found);

    let mut router = Router::new()
        .route("/healthz", get(healthz_handler))
        .route("/readyz", get(readyz_handler))
        .route("/metrics", any(metrics_not_exposed))
        .route("/metrics/", any(metrics_not_exposed))
        .route("/metrics/{*rest}", any(metrics_not_exposed))
        .nest("/admin/api/v1", api_v1);

    if let Some(ref dist_dir) = state.web_dist {
        let index_html = dist_dir.join("index.html");
        let serve_spa = ServeDir::new(dist_dir).fallback(ServeFile::new(index_html));
        router = router.fallback_service(serve_spa);
    }

    let router = router
        .with_state(state.clone())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            trace_and_security_headers,
        ));

    let parsed_origins: Vec<HeaderValue> = state
        .cors_origins
        .iter()
        .filter_map(|o| HeaderValue::from_str(o).ok())
        .collect();
    if parsed_origins.is_empty() {
        router
    } else {
        let cors = CorsLayer::new()
            .allow_origin(AllowOrigin::list(parsed_origins))
            .allow_methods([
                Method::GET,
                Method::POST,
                Method::PUT,
                Method::PATCH,
                Method::DELETE,
                Method::OPTIONS,
            ])
            .allow_headers([
                header::AUTHORIZATION,
                header::CONTENT_TYPE,
                header::ACCEPT_LANGUAGE,
                HEADER_X_REQUEST_ID,
                HeaderName::from_static("idempotency-key"),
            ])
            .expose_headers([header::CONTENT_LANGUAGE])
            .allow_credentials(true);
        router.layer(cors)
    }
}
