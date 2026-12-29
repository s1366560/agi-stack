//! Sandboxed plugin UI asset serving and short-lived asset ticket issuance
//! extracted from `routes_plugins.rs` to keep both modules compact (`<= 800 LoC`).

use agistack_runtime::PrincipalContext;
use axum::body::Body;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use crate::state::ApiState;

#[derive(Deserialize)]
pub(super) struct PluginAssetQuery {
    #[serde(default)]
    rev: Option<String>,
}

pub(super) async fn mint_plugin_asset_ticket(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if principal.auth_method == "none" {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "missing or invalid credentials" })),
        )
            .into_response();
    }
    if !agistack_runtime::is_valid_plugin_id(&id) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid plugin id" })),
        )
            .into_response();
    }
    let mut active = state
        .kernel
        .active_manifests()
        .iter()
        .any(|manifest| manifest.id == id);
    if !active && state.plugin_manager.is_cluster_mode() {
        match crate::plugin_sync_catchup::try_data_plane_catchup(&state).await {
            agistack_plugins::CatchUpOutcome::Converged => {
                active = state
                    .kernel
                    .active_manifests()
                    .iter()
                    .any(|manifest| manifest.id == id);
            }
            agistack_plugins::CatchUpOutcome::TimedOut
            | agistack_plugins::CatchUpOutcome::Degraded => {
                return crate::plugin_sync_catchup::plugin_syncing_503_response();
            }
            agistack_plugins::CatchUpOutcome::AlreadyCurrent => {}
        }
    }
    if !active {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("plugin '{id}' is not active") })),
        )
            .into_response();
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if principal.auth_method == "jwt" {
        match crate::client_tickets::issue_sandbox_asset(&state, &headers, &id) {
            Ok(cookie) => {
                response.headers_mut().insert(header::SET_COOKIE, cookie);
            }
            Err(status) => {
                return (
                    status,
                    Json(json!({ "error": "missing or invalid credentials" })),
                )
                    .into_response();
            }
        }
    }
    response
}

/// Serve self-contained static UI assets for a plugin.
///
/// External `client_module` `.js`/`.mjs` entrypoints whose plugin is explicitly
/// granted `ui:client_module` are served as ES modules with immutable caching
/// when `?rev=<sha256>` matches the actual content digest. All other plugin
/// assets (including every `sandbox_iframe` asset) strictly receive fail-closed
/// CSP `sandbox allow-scripts`, `nosniff`, and `Cache-Control: no-store`.
pub(super) async fn serve_plugin_asset(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Path((id, path)): Path<(String, String)>,
    Query(query): Query<PluginAssetQuery>,
) -> Response {
    if let Err(resp) = crate::client_tickets::resolve_sandbox_asset(&state, &headers, &id).await {
        return resp;
    }
    let mut asset_res = state.plugin_manager.read_plugin_asset_with_meta(&id, &path);
    let rev_owned = query.rev.clone();
    let needs_catchup = match (&asset_res, rev_owned.as_deref()) {
        (Err(_), _) => true,
        (Ok(a), Some(rev)) => {
            rev != a.sha256_hex
                && !state
                    .plugin_manager
                    .client_modules(&id)
                    .is_some_and(|m| m.revision == rev)
        }
        (Ok(_), None) => false,
    };
    if needs_catchup && state.plugin_manager.is_cluster_mode() {
        match crate::plugin_sync_catchup::try_data_plane_catchup(&state).await {
            agistack_plugins::CatchUpOutcome::Converged => {
                asset_res = state.plugin_manager.read_plugin_asset_with_meta(&id, &path);
            }
            agistack_plugins::CatchUpOutcome::TimedOut
            | agistack_plugins::CatchUpOutcome::Degraded => {
                return crate::plugin_sync_catchup::plugin_syncing_503_response();
            }
            agistack_plugins::CatchUpOutcome::AlreadyCurrent => {}
        }
    }
    match asset_res {
        Ok(asset) if asset.is_granted_client_module_entry => {
            let rev_matches = match rev_owned.as_deref() {
                Some(rev) => {
                    rev == asset.sha256_hex
                        || state
                            .plugin_manager
                            .client_modules(&id)
                            .is_some_and(|modules| modules.revision == rev)
                }
                None => false,
            };
            let cache_ctrl = if rev_matches {
                HeaderValue::from_static("private, max-age=31536000, immutable")
            } else {
                HeaderValue::from_static("no-store")
            };
            Response::builder()
                .status(StatusCode::OK)
                .header(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/javascript; charset=utf-8"),
                )
                .header(
                    header::X_CONTENT_TYPE_OPTIONS,
                    HeaderValue::from_static("nosniff"),
                )
                .header(header::CACHE_CONTROL, cache_ctrl)
                .body(Body::from(asset.bytes))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Ok(asset) => Response::builder()
            .status(StatusCode::OK)
            .header(
                header::CONTENT_TYPE,
                HeaderValue::from_str(&asset.mime)
                    .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
            )
            .header(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            )
            .header(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(
                    "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline' 'self'; style-src 'unsafe-inline' 'self'; img-src 'self' data: blob:; frame-ancestors 'self';",
                ),
            )
            .header(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))
            .body(Body::from(asset.bytes))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        Err(err) => (StatusCode::NOT_FOUND, Json(json!({ "error": err }))).into_response(),
    }
}
