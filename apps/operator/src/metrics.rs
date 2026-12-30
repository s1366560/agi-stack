//! Operator telemetry counters, Prometheus `/metrics` exposition, and `/healthz` + `/readyz` +
//! `/leaderz` HTTP probe router served on `:8081` (`--metrics-bind`).

use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;

use crate::crd::AgiStackClusterStatus;
use crate::metrics_domain::DomainMetrics;

pub const PROMETHEUS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// Controller label values emitted in Prometheus reconcile/error counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ControllerKind {
    Cluster,
    Backup,
    Restore,
    AdminPortal,
    CubeSandbox,
}

impl ControllerKind {
    pub const ALL: [Self; 5] = [
        Self::Cluster,
        Self::Backup,
        Self::Restore,
        Self::AdminPortal,
        Self::CubeSandbox,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cluster => "cluster",
            Self::Backup => "backup",
            Self::Restore => "restore",
            Self::AdminPortal => "admin_portal",
            Self::CubeSandbox => "cubesandbox",
        }
    }
}

/// Lock-free telemetry counters, domain metrics, and readiness/leadership gauges for `agistack-operator`.
#[derive(Debug)]
pub struct OperatorMetrics {
    started_at: Instant,
    cluster_reconciles: AtomicU64,
    backup_reconciles: AtomicU64,
    restore_reconciles: AtomicU64,
    admin_portal_reconciles: AtomicU64,
    cubesandbox_reconciles: AtomicU64,
    cluster_errors: AtomicU64,
    backup_errors: AtomicU64,
    restore_errors: AtomicU64,
    admin_portal_errors: AtomicU64,
    cubesandbox_errors: AtomicU64,
    leader: AtomicBool,
    shutting_down: AtomicBool,
    unhealthy_reason: Mutex<Option<String>>,
    domain: DomainMetrics,
}

impl Default for OperatorMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl OperatorMetrics {
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            cluster_reconciles: AtomicU64::new(0),
            backup_reconciles: AtomicU64::new(0),
            restore_reconciles: AtomicU64::new(0),
            admin_portal_reconciles: AtomicU64::new(0),
            cubesandbox_reconciles: AtomicU64::new(0),
            cluster_errors: AtomicU64::new(0),
            backup_errors: AtomicU64::new(0),
            restore_errors: AtomicU64::new(0),
            admin_portal_errors: AtomicU64::new(0),
            cubesandbox_errors: AtomicU64::new(0),
            leader: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            unhealthy_reason: Mutex::new(None),
            domain: DomainMetrics::new(),
        }
    }

    fn reconcile_counter(&self, controller: ControllerKind) -> &AtomicU64 {
        match controller {
            ControllerKind::Cluster => &self.cluster_reconciles,
            ControllerKind::Backup => &self.backup_reconciles,
            ControllerKind::Restore => &self.restore_reconciles,
            ControllerKind::AdminPortal => &self.admin_portal_reconciles,
            ControllerKind::CubeSandbox => &self.cubesandbox_reconciles,
        }
    }

    fn error_counter(&self, controller: ControllerKind) -> &AtomicU64 {
        match controller {
            ControllerKind::Cluster => &self.cluster_errors,
            ControllerKind::Backup => &self.backup_errors,
            ControllerKind::Restore => &self.restore_errors,
            ControllerKind::AdminPortal => &self.admin_portal_errors,
            ControllerKind::CubeSandbox => &self.cubesandbox_errors,
        }
    }

    pub fn record_reconcile(&self, controller: ControllerKind) {
        self.reconcile_counter(controller)
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_error(&self, controller: ControllerKind) {
        self.error_counter(controller)
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_reconcile_duration(&self, controller: ControllerKind, elapsed: Duration) {
        self.domain.record_reconcile_duration(controller, elapsed);
    }

    pub fn record_lease_renew_error(&self) {
        self.domain.record_lease_renew_error();
    }

    pub fn lease_renew_errors(&self) -> u64 {
        self.domain.lease_renew_errors()
    }

    pub fn record_watch_ok(&self, controller: ControllerKind) {
        self.domain.record_watch_ok(controller);
    }

    pub fn record_watch_error(&self, controller: ControllerKind) {
        self.domain.record_watch_error(controller);
    }

    pub fn is_watch_healthy(&self) -> bool {
        self.domain.is_watch_healthy()
    }

    pub fn observe_cluster_status(
        &self,
        namespace: &str,
        cluster: &str,
        status: &AgiStackClusterStatus,
    ) {
        self.domain
            .observe_cluster_status(namespace, cluster, status);
    }

    pub fn remove_cluster(&self, namespace: &str, cluster: &str) {
        self.domain.remove_cluster(namespace, cluster);
    }

    pub fn prune_clusters(&self, live: &std::collections::HashSet<(String, String)>) {
        self.domain.prune_clusters(live);
    }

    pub fn hydrate_backup_terminal(
        &self,
        namespace: &str,
        cluster: &str,
        dedup_key: &str,
        succeeded: bool,
        completed_unix_secs: Option<i64>,
        postgres_dump_bytes: Option<u64>,
    ) {
        self.domain.hydrate_backup_terminal(
            namespace,
            cluster,
            dedup_key,
            succeeded,
            completed_unix_secs,
            postgres_dump_bytes,
        );
    }

    pub fn record_backup_terminal(
        &self,
        namespace: &str,
        cluster: &str,
        dedup_key: &str,
        succeeded: bool,
        completed_unix_secs: Option<i64>,
        postgres_dump_bytes: Option<u64>,
    ) -> bool {
        self.domain.record_backup_terminal(
            namespace,
            cluster,
            dedup_key,
            succeeded,
            completed_unix_secs,
            postgres_dump_bytes,
        )
    }

    pub fn hydrate_restore_terminal(
        &self,
        namespace: &str,
        cluster: &str,
        dedup_key: &str,
        succeeded: bool,
    ) {
        self.domain
            .hydrate_restore_terminal(namespace, cluster, dedup_key, succeeded);
    }

    pub fn record_restore_terminal(
        &self,
        namespace: &str,
        cluster: &str,
        dedup_key: &str,
        succeeded: bool,
    ) -> bool {
        self.domain
            .record_restore_terminal(namespace, cluster, dedup_key, succeeded)
    }

    pub fn reconciles(&self, controller: ControllerKind) -> u64 {
        self.reconcile_counter(controller).load(Ordering::Relaxed)
    }

    pub fn errors(&self, controller: ControllerKind) -> u64 {
        self.error_counter(controller).load(Ordering::Relaxed)
    }

    pub fn set_leader(&self, is_leader: bool) {
        self.leader.store(is_leader, Ordering::Release);
    }

    pub fn is_leader(&self) -> bool {
        self.leader.load(Ordering::Acquire)
    }

    pub fn mark_shutting_down(&self) {
        self.shutting_down.store(true, Ordering::Release);
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    /// Mark `/healthz` permanently unhealthy (HTTP 503) with a machine-readable reason.
    pub fn mark_unhealthy(&self, reason: impl Into<String>) {
        let mut guard = self
            .unhealthy_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some(reason.into());
    }

    /// Whether `/healthz` reports healthy (HTTP 200).
    pub fn is_healthy(&self) -> bool {
        self.unhealthy_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none()
    }

    /// Machine-readable reason recorded when `/healthz` was flipped unhealthy.
    pub fn unhealthy_reason(&self) -> Option<String> {
        self.unhealthy_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Whether this replica is healthy and ready to serve probes/metrics (true for both leader
    /// and standby replicas until graceful shutdown, fatal lease loss, or repeated kube watch failure).
    pub fn is_ready(&self) -> bool {
        !self.is_shutting_down() && self.is_healthy() && self.is_watch_healthy()
    }

    /// Whether this replica currently holds leadership and is not shutting down.
    pub fn is_leader_ready(&self) -> bool {
        self.is_leader() && self.is_ready()
    }

    pub fn uptime_seconds(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }

    /// Render operator metrics in Prometheus text exposition format 0.0.4.
    pub fn render_prometheus(&self) -> String {
        let leader = u8::from(self.is_leader());
        let uptime = self.uptime_seconds();

        let mut body = String::with_capacity(2048);
        let _ = writeln!(
            body,
            "# HELP agistack_operator_reconciles_total Total reconciliations invoked per controller."
        );
        let _ = writeln!(body, "# TYPE agistack_operator_reconciles_total counter");
        for kind in ControllerKind::ALL {
            let count = self.reconciles(kind);
            let _ = writeln!(
                body,
                r#"agistack_operator_reconciles_total{{controller="{}"}} {count}"#,
                kind.as_str()
            );
        }

        let _ = writeln!(
            body,
            "# HELP agistack_operator_reconcile_errors_total Total reconciliation errors per controller."
        );
        let _ = writeln!(
            body,
            "# TYPE agistack_operator_reconcile_errors_total counter"
        );
        for kind in ControllerKind::ALL {
            let count = self.errors(kind);
            let _ = writeln!(
                body,
                r#"agistack_operator_reconcile_errors_total{{controller="{}"}} {count}"#,
                kind.as_str()
            );
        }

        let _ = writeln!(
            body,
            "# HELP agistack_operator_leader Whether this operator replica currently holds leadership (1 = leader, 0 = standby)."
        );
        let _ = writeln!(body, "# TYPE agistack_operator_leader gauge");
        let _ = writeln!(body, "agistack_operator_leader {leader}");

        let _ = writeln!(
            body,
            "# HELP agistack_operator_uptime_seconds Operator process uptime in seconds."
        );
        let _ = writeln!(body, "# TYPE agistack_operator_uptime_seconds gauge");
        let _ = writeln!(body, "agistack_operator_uptime_seconds {uptime}");

        self.domain.render_prometheus(&mut body);
        body
    }
}

async fn healthz_handler(State(metrics): State<Arc<OperatorMetrics>>) -> Response {
    if let Some(reason) = metrics.unhealthy_reason() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(json!({ "status": "unhealthy", "reason": reason })),
        )
            .into_response();
    }
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({ "status": "ok" })),
    )
        .into_response()
}

async fn readyz_handler(State(metrics): State<Arc<OperatorMetrics>>) -> Response {
    let leader = metrics.is_leader();
    let shutting_down = metrics.is_shutting_down();
    let watch_healthy = metrics.is_watch_healthy();
    let ready = metrics.is_ready();
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({
            "ready": ready,
            "leader": leader,
            "shutting_down": shutting_down,
            "watch_healthy": watch_healthy,
        })),
    )
        .into_response()
}

async fn leaderz_handler(State(metrics): State<Arc<OperatorMetrics>>) -> Response {
    let leader = metrics.is_leader();
    let shutting_down = metrics.is_shutting_down();
    let ready = metrics.is_leader_ready();
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({
            "ready": ready,
            "leader": leader,
            "shutting_down": shutting_down,
        })),
    )
        .into_response()
}

async fn metrics_handler(State(metrics): State<Arc<OperatorMetrics>>) -> Response {
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static(PROMETHEUS_CONTENT_TYPE),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        metrics.render_prometheus(),
    )
        .into_response()
}

/// Build the operator HTTP router serving strictly `/healthz`, `/readyz`, `/leaderz`, and `/metrics`.
pub fn build_operator_http_router(metrics: Arc<OperatorMetrics>) -> Router {
    Router::new()
        .route("/healthz", get(healthz_handler))
        .route("/readyz", get(readyz_handler))
        .route("/leaderz", get(leaderz_handler))
        .route("/metrics", get(metrics_handler))
        .with_state(metrics)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use serde_json::Value;
    use tower::ServiceExt;

    use super::*;

    async fn read_body_string(resp: axum::response::Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .expect("read body bytes");
        String::from_utf8(bytes.to_vec()).expect("utf-8 body")
    }

    #[tokio::test]
    async fn operator_metrics_renders_reconcile_and_leader_counters() {
        let metrics = Arc::new(OperatorMetrics::new());
        let app = build_operator_http_router(Arc::clone(&metrics));

        // 1. /healthz is always 200 OK JSON {"status":"ok"} even while standby.
        let healthz = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(healthz.status(), StatusCode::OK);
        let healthz_json: Value = serde_json::from_str(&read_body_string(healthz).await).unwrap();
        assert_eq!(healthz_json["status"], "ok");

        // 2. While standby (leader=false, shutting_down=false):
        //    /readyz returns 200 OK so HA Deployments, PDBs, rolling updates, and ServiceMonitor
        //    scrape both leader and standby pods cleanly; /leaderz returns 503.
        assert!(metrics.is_ready());
        assert!(!metrics.is_leader_ready());
        let ready_standby = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/readyz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ready_standby.status(), StatusCode::OK);
        let ready_standby_json: Value =
            serde_json::from_str(&read_body_string(ready_standby).await).unwrap();
        assert_eq!(ready_standby_json["ready"], true);
        assert_eq!(ready_standby_json["leader"], false);
        assert_eq!(ready_standby_json["shutting_down"], false);

        let leaderz_standby = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/leaderz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(leaderz_standby.status(), StatusCode::SERVICE_UNAVAILABLE);
        let leaderz_standby_json: Value =
            serde_json::from_str(&read_body_string(leaderz_standby).await).unwrap();
        assert_eq!(leaderz_standby_json["ready"], false);
        assert_eq!(leaderz_standby_json["leader"], false);
        assert_eq!(leaderz_standby_json["shutting_down"], false);

        // 3. /metrics shows leader=0 before leadership acquisition.
        let metrics_before = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(metrics_before.status(), StatusCode::OK);
        let ct = metrics_before
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(ct, PROMETHEUS_CONTENT_TYPE);
        let text_before = read_body_string(metrics_before).await;
        assert!(text_before.contains("agistack_operator_leader 0\n"));

        // 4. Acquiring leadership flips /leaderz -> 200, keeps /readyz -> 200 with leader=true,
        //    and increments reconcile/error counters.
        metrics.set_leader(true);
        assert!(metrics.is_ready());
        assert!(metrics.is_leader_ready());
        metrics.record_reconcile(ControllerKind::Cluster);
        metrics.record_reconcile(ControllerKind::Cluster);
        metrics.record_error(ControllerKind::Cluster);
        metrics.record_reconcile(ControllerKind::Backup);
        metrics.record_reconcile(ControllerKind::Restore);
        metrics.record_error(ControllerKind::Restore);
        metrics.record_error(ControllerKind::Restore);
        metrics.record_reconcile(ControllerKind::AdminPortal);
        metrics.record_reconcile(ControllerKind::CubeSandbox);
        metrics.record_error(ControllerKind::CubeSandbox);

        let ready_leader = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/readyz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ready_leader.status(), StatusCode::OK);
        let ready_leader_json: Value =
            serde_json::from_str(&read_body_string(ready_leader).await).unwrap();
        assert_eq!(ready_leader_json["ready"], true);
        assert_eq!(ready_leader_json["leader"], true);
        assert_eq!(ready_leader_json["shutting_down"], false);

        let leaderz_leader = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/leaderz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(leaderz_leader.status(), StatusCode::OK);
        let leaderz_leader_json: Value =
            serde_json::from_str(&read_body_string(leaderz_leader).await).unwrap();
        assert_eq!(leaderz_leader_json["ready"], true);
        assert_eq!(leaderz_leader_json["leader"], true);
        assert_eq!(leaderz_leader_json["shutting_down"], false);

        let metrics_after = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(metrics_after.status(), StatusCode::OK);
        let text_after = read_body_string(metrics_after).await;
        assert!(
            text_after.contains(r#"agistack_operator_reconciles_total{controller="cluster"} 2"#)
        );
        assert!(text_after.contains(r#"agistack_operator_reconciles_total{controller="backup"} 1"#));
        assert!(
            text_after.contains(r#"agistack_operator_reconciles_total{controller="restore"} 1"#)
        );
        assert!(text_after
            .contains(r#"agistack_operator_reconcile_errors_total{controller="cluster"} 1"#));
        assert!(text_after
            .contains(r#"agistack_operator_reconcile_errors_total{controller="backup"} 0"#));
        assert!(text_after
            .contains(r#"agistack_operator_reconcile_errors_total{controller="restore"} 2"#));
        assert!(text_after
            .contains(r#"agistack_operator_reconciles_total{controller="admin_portal"} 1"#));
        assert!(text_after
            .contains(r#"agistack_operator_reconciles_total{controller="cubesandbox"} 1"#));
        assert!(text_after
            .contains(r#"agistack_operator_reconcile_errors_total{controller="admin_portal"} 0"#));
        assert!(text_after
            .contains(r#"agistack_operator_reconcile_errors_total{controller="cubesandbox"} 1"#));
        assert!(text_after.contains("agistack_operator_leader 1\n"));
        assert!(text_after.contains("agistack_operator_uptime_seconds "));

        // 5. Marking shutting_down flips both /readyz and /leaderz to 503 even before leader clears.
        metrics.mark_shutting_down();
        assert!(!metrics.is_ready());
        assert!(!metrics.is_leader_ready());
        let ready_shutdown = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/readyz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ready_shutdown.status(), StatusCode::SERVICE_UNAVAILABLE);
        let ready_shutdown_json: Value =
            serde_json::from_str(&read_body_string(ready_shutdown).await).unwrap();
        assert_eq!(ready_shutdown_json["ready"], false);
        assert_eq!(ready_shutdown_json["shutting_down"], true);

        let leaderz_shutdown = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/leaderz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(leaderz_shutdown.status(), StatusCode::SERVICE_UNAVAILABLE);
        let leaderz_shutdown_json: Value =
            serde_json::from_str(&read_body_string(leaderz_shutdown).await).unwrap();
        assert_eq!(leaderz_shutdown_json["ready"], false);
        assert_eq!(leaderz_shutdown_json["shutting_down"], true);

        // 6. Unknown routes strictly return 404.
        let not_found = app
            .oneshot(
                Request::builder()
                    .uri("/unknown")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(not_found.status(), StatusCode::NOT_FOUND);
    }
}

#[cfg(test)]
#[path = "metrics_domain_tests.rs"]
mod domain_tests;

#[cfg(test)]
#[path = "metrics_domain_hardening_tests.rs"]
mod domain_hardening_tests;
