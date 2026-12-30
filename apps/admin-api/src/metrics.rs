//! Isolated internal Prometheus metrics and health/readiness probe router (`--metrics-bind`).
//!
//! NEVER mounted on the public `--bind` listener.

use std::fmt::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use axum::extract::State;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;

use crate::state::AppState;

/// Process-local Prometheus counters for `agistack-admin-api`.
pub struct AdminMetrics {
    started_at: Instant,
    http_requests_total: AtomicU64,
    auth_login_success_total: AtomicU64,
    auth_login_failed_total: AtomicU64,
    auth_denied_total: AtomicU64,
    rbac_denied_total: AtomicU64,
    confirm_challenges_issued_total: AtomicU64,
    confirm_redemptions_total: AtomicU64,
    confirm_replays_total: AtomicU64,
    host_forwards_total: AtomicU64,
    webhooks_received_total: AtomicU64,
    webhooks_duplicate_total: AtomicU64,
}

impl Default for AdminMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl AdminMetrics {
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            http_requests_total: AtomicU64::new(0),
            auth_login_success_total: AtomicU64::new(0),
            auth_login_failed_total: AtomicU64::new(0),
            auth_denied_total: AtomicU64::new(0),
            rbac_denied_total: AtomicU64::new(0),
            confirm_challenges_issued_total: AtomicU64::new(0),
            confirm_redemptions_total: AtomicU64::new(0),
            confirm_replays_total: AtomicU64::new(0),
            host_forwards_total: AtomicU64::new(0),
            webhooks_received_total: AtomicU64::new(0),
            webhooks_duplicate_total: AtomicU64::new(0),
        }
    }

    pub fn inc_http_request(&self) {
        self.http_requests_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_login_success(&self) {
        self.auth_login_success_total
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_login_failed(&self) {
        self.auth_login_failed_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_auth_denied(&self) {
        self.auth_denied_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_rbac_denied(&self) {
        self.rbac_denied_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_confirm_issued(&self) {
        self.confirm_challenges_issued_total
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_confirm_redeemed(&self) {
        self.confirm_redemptions_total
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_confirm_replay(&self) {
        self.confirm_replays_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_host_forward(&self) {
        self.host_forwards_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_webhook_received(&self) {
        self.webhooks_received_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_webhook_duplicate(&self) {
        self.webhooks_duplicate_total
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn render_prometheus(&self) -> String {
        let mut out = String::with_capacity(1024);
        let _ = writeln!(
            out,
            "# HELP agistack_admin_uptime_seconds Process uptime of agistack-admin-api in seconds."
        );
        let _ = writeln!(out, "# TYPE agistack_admin_uptime_seconds gauge");
        let _ = writeln!(
            out,
            "agistack_admin_uptime_seconds {}",
            self.started_at.elapsed().as_secs()
        );
        write_counter(
            &mut out,
            "agistack_admin_http_requests_total",
            "Total HTTP requests served by agistack-admin-api.",
            self.http_requests_total.load(Ordering::Relaxed),
        );
        write_counter(
            &mut out,
            "agistack_admin_auth_login_success_total",
            "Total successful platform admin logins.",
            self.auth_login_success_total.load(Ordering::Relaxed),
        );
        write_counter(
            &mut out,
            "agistack_admin_auth_login_failed_total",
            "Total failed platform admin logins.",
            self.auth_login_failed_total.load(Ordering::Relaxed),
        );
        write_counter(
            &mut out,
            "agistack_admin_auth_denied_total",
            "Total requests rejected by authentication or non-platform checks.",
            self.auth_denied_total.load(Ordering::Relaxed),
        );
        write_counter(
            &mut out,
            "agistack_admin_rbac_denied_total",
            "Total requests rejected by 3-tier platform RBAC or namespace scope.",
            self.rbac_denied_total.load(Ordering::Relaxed),
        );
        write_counter(
            &mut out,
            "agistack_admin_confirm_challenges_issued_total",
            "Total double-confirmation challenges issued.",
            self.confirm_challenges_issued_total.load(Ordering::Relaxed),
        );
        write_counter(
            &mut out,
            "agistack_admin_confirm_redemptions_total",
            "Total double-confirmation tokens redeemed.",
            self.confirm_redemptions_total.load(Ordering::Relaxed),
        );
        write_counter(
            &mut out,
            "agistack_admin_confirm_replays_total",
            "Total replayed double-confirmation attempts rejected with 409 Conflict.",
            self.confirm_replays_total.load(Ordering::Relaxed),
        );
        write_counter(
            &mut out,
            "agistack_admin_host_forwards_total",
            "Total PlatformSuperadmin write operations forwarded to cluster Hosts.",
            self.host_forwards_total.load(Ordering::Relaxed),
        );
        write_counter(
            &mut out,
            "agistack_admin_webhooks_received_total",
            "Total external provider webhooks received.",
            self.webhooks_received_total.load(Ordering::Relaxed),
        );
        write_counter(
            &mut out,
            "agistack_admin_webhooks_duplicate_total",
            "Total duplicate external provider webhooks deduplicated.",
            self.webhooks_duplicate_total.load(Ordering::Relaxed),
        );
        out
    }
}

fn write_counter(out: &mut String, name: &str, help: &str, value: u64) {
    let _ = writeln!(out, "# HELP {name} {help}");
    let _ = writeln!(out, "# TYPE {name} counter");
    let _ = writeln!(out, "{name} {value}");
}

/// Shared `/healthz` handler (liveness probe).
pub async fn healthz_handler() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({ "status": "ok", "service": "agistack-admin-api" })),
    )
}

/// Shared `/readyz` handler verifying PostgreSQL connectivity when configured.
pub async fn readyz_handler(State(state): State<AppState>) -> Response {
    if let Some(ref pool) = state.pg_pool {
        if let Err(err) = sqlx::query_scalar::<_, i32>("SELECT 1")
            .fetch_one(pool)
            .await
        {
            tracing::warn!(error = %err, "admin-api readiness check failed");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
                Json(json!({ "status": "not_ready", "reason": "database unreachable" })),
            )
                .into_response();
        }
    }
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({ "status": "ready", "service": "agistack-admin-api" })),
    )
        .into_response()
}

async fn metrics_handler(State(state): State<AppState>) -> impl IntoResponse {
    let body = state.metrics.render_prometheus();
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        body,
    )
}

/// Build the isolated internal metrics and Kubernetes probe router (`--metrics-bind`).
pub fn build_metrics_router(state: AppState) -> Router {
    Router::new()
        .route("/metrics", get(metrics_handler))
        .route("/healthz", get(healthz_handler))
        .route("/readyz", get(readyz_handler))
        .with_state(state)
}
