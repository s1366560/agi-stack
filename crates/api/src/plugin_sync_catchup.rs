//! Shared HTTP helpers for Cloud multi-replica plugin sync:
//! - Single-flight bounded data-plane catch-up (`<= 3s`) + `503 PLUGIN_SYNCING` (`Retry-After: 2`)
//! - `Idempotency-Key` header extraction
//! - Error mapping for `403 PLUGIN_MANAGEMENT_DECLARATIVE_ONLY` and `409` active-task conflicts.

use std::time::Duration;

use agistack_plugins::{
    CatchUpOutcome, ERR_ACTIVE_TASK_CONFLICT, ERR_DECLARATIVE_ONLY, ERR_PLUGIN_SYNCING,
};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use crate::state::ApiState;

const MIN_DATA_PLANE_CATCHUP: Duration = Duration::from_millis(200);
const MAX_DATA_PLANE_CATCHUP: Duration = Duration::from_secs(3);
const RETRY_AFTER_SECS: u64 = 2;

/// Canonical `503 Service Unavailable` response emitted when a replica's plugin state is
/// still converging (`TimedOut` or `Degraded`) during a data-plane route/asset lookup.
pub(crate) fn plugin_syncing_503_response() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [
            (header::RETRY_AFTER, HeaderValue::from_static("2")),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        Json(json!({
            "error": ERR_PLUGIN_SYNCING,
            "code": ERR_PLUGIN_SYNCING,
            "retry_after_secs": RETRY_AFTER_SECS,
            "failure": {
                "code": ERR_PLUGIN_SYNCING,
                "message": "Replica plugin state is converging; retry shortly",
                "retryable": true,
            }
        })),
    )
        .into_response()
}

/// Run single-flight bounded data-plane catch-up when cluster plugin sync is attached.
/// Returns `AlreadyCurrent` immediately when not in cluster mode.
pub(crate) async fn try_data_plane_catchup(state: &ApiState) -> CatchUpOutcome {
    let Some(backend) = state.plugin_manager.cluster_backend() else {
        return CatchUpOutcome::AlreadyCurrent;
    };
    let timeout = backend
        .config
        .data_plane_catchup_timeout
        .clamp(MIN_DATA_PLANE_CATCHUP, MAX_DATA_PLANE_CATCHUP);
    match state.plugin_manager.catch_up_for_data_plane(timeout).await {
        Ok(outcome) => outcome,
        Err(_) => CatchUpOutcome::Degraded,
    }
}

/// Extract optional `Idempotency-Key` header for cluster async plugin lifecycle requests.
pub(crate) fn extract_idempotency_key(headers: &HeaderMap) -> Option<String> {
    headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 256)
        .map(str::to_owned)
}

/// Map cluster-specific fail-closed write errors (`DeclarativeOnly` -> 403, active task conflict -> 409)
/// if matched; returns `None` so callers fall through to existing error mapping.
pub(crate) fn map_cluster_write_error(msg: &str) -> Option<(StatusCode, Json<Value>)> {
    if msg == ERR_DECLARATIVE_ONLY {
        return Some((
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": ERR_DECLARATIVE_ONLY,
                "code": ERR_DECLARATIVE_ONLY,
                "message": "Runtime plugin mutations are disabled in declarative_only management mode",
            })),
        ));
    }
    if msg == ERR_ACTIVE_TASK_CONFLICT {
        return Some((
            StatusCode::CONFLICT,
            Json(json!({
                "error": ERR_ACTIVE_TASK_CONFLICT,
                "code": "ACTIVE_TASK_CONFLICT",
                "message": "Another lifecycle task is already active for this plugin",
            })),
        ));
    }
    None
}
