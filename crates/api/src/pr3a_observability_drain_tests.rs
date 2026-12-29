//! PR-3A TDD tests for `crates/api`:
//! - P1-C2: main `/api/v1/ws` clean `Close(1001)` on shutdown, plugin WS bridge `Close(1001)` +
//!   plugin disconnect notification on shutdown, and plugin SSE prompt termination on shutdown.
//! - P1-C3 / P2-1: O(1) cached readiness on `GET /metrics` (zero live `ReadinessCheck::check()`
//!   calls per scrape) and rich low-cardinality Host Prometheus metrics.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use agistack_plugins::PluginManager;
use agistack_runtime::{
    route_handler, DeclaredPermission, HostKernel, PluginBodyStream, PluginFactory,
    PluginHttpResponse, PluginManifestV2, PluginRouteSpec, PluginRuntimeKind, RouteAuthMode,
    RouteResponseMode, RuntimeResult, ScopedHostApi, WsFrame, ZeroPrivilegePlugin,
};
use agistack_vault_auth::{TenantRole, TenantUserStore};
use async_trait::async_trait;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use futures::StreamExt;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::Message as WsMsg;
use tower::ServiceExt;

use crate::governance::{
    ApiQuotaDimension, GovernanceDenial, TenantGovernanceGuard, VerifiedPrincipalAccess,
};
use crate::metrics::{
    build_metrics_router, AuthFailureReason, AuthMethodLabel, PgPoolStats, SandboxOpLabel,
    SandboxResultLabel,
};
use crate::state::{ApiState, ReadinessCheck, ShutdownSignal};
use crate::tests::NoopWasmJsExecutor;
use crate::{build_router, LoginRateLimitConfig, LoginRateLimiter};

struct DrainTestPlugin {
    ws_connected: Arc<Notify>,
    ws_disconnected: Arc<Notify>,
    sse_first_sent: Arc<Notify>,
}

impl DrainTestPlugin {
    fn build_manifest() -> PluginManifestV2 {
        let mut m = PluginManifestV2::new(
            "demo.drain",
            "Demo Drain",
            "1.0.0",
            PluginRuntimeKind::NativeModule,
        );
        m.permissions.required = vec![
            "route:register:/live".into(),
            "route:register:/sse/live".into(),
        ];
        m.permissions.declares.push(DeclaredPermission {
            id: "demo.drain:read".into(),
            description: "Read drain test streams".into(),
            default_roles: vec!["owner".into(), "admin".into(), "member".into()],
        });
        m.routes.push(PluginRouteSpec {
            response_mode: RouteResponseMode::DuplexWs,
            method: "WS".into(),
            path: "/live".into(),
            auth: RouteAuthMode::Public,
            permission: None,
            description: "Plugin WS route for shutdown drain testing".into(),
            request_schema: None,
            response_schema: None,
        });
        m.routes.push(PluginRouteSpec {
            response_mode: RouteResponseMode::SseStream,
            method: "GET".into(),
            path: "/sse/live".into(),
            auth: RouteAuthMode::Public,
            permission: None,
            description: "Plugin SSE route for shutdown drain testing".into(),
            request_schema: None,
            response_schema: None,
        });
        m
    }
}

#[async_trait]
impl ZeroPrivilegePlugin for DrainTestPlugin {
    fn manifest(&self) -> PluginManifestV2 {
        Self::build_manifest()
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        let ws_connected = Arc::clone(&self.ws_connected);
        let ws_disconnected = Arc::clone(&self.ws_disconnected);
        host.ws_register(
            "/live",
            RouteAuthMode::Public,
            None,
            Arc::new(move |mut session| {
                let connected = Arc::clone(&ws_connected);
                let disconnected = Arc::clone(&ws_disconnected);
                Box::pin(async move {
                    connected.notify_waiters();
                    let _ = session.sink.send_frame(WsFrame::Text("ready".into())).await;
                    while let Some(frame) = session.stream.next_frame().await {
                        if matches!(frame, WsFrame::Close) {
                            break;
                        }
                    }
                    disconnected.notify_waiters();
                })
            }),
        )?;

        let sse_first = Arc::clone(&self.sse_first_sent);
        host.routes_register(
            "GET",
            "/sse/live",
            route_handler(move |_req| {
                let first = Arc::clone(&sse_first);
                async move {
                    let s: PluginBodyStream = Box::pin(futures::stream::unfold(
                        (false, first),
                        |(sent, notify)| async move {
                            if !sent {
                                notify.notify_waiters();
                                let chunk = agistack_runtime::format_sse_frame(
                                    None,
                                    Some("1"),
                                    r#"{"alive":true}"#,
                                );
                                Some((Ok(chunk), (true, notify)))
                            } else {
                                // Simulate an open long-lived SSE stream waiting forever.
                                std::future::pending::<()>().await;
                                None
                            }
                        },
                    ));
                    PluginHttpResponse::sse(s)
                }
            }),
        )?;
        Ok(())
    }
}

struct DrainTestFactory {
    ws_connected: Arc<Notify>,
    ws_disconnected: Arc<Notify>,
    sse_first_sent: Arc<Notify>,
}

impl PluginFactory for DrainTestFactory {
    fn manifest(&self) -> PluginManifestV2 {
        DrainTestPlugin::build_manifest()
    }

    fn build(&self) -> Arc<dyn ZeroPrivilegePlugin> {
        Arc::new(DrainTestPlugin {
            ws_connected: Arc::clone(&self.ws_connected),
            ws_disconnected: Arc::clone(&self.ws_disconnected),
            sse_first_sent: Arc::clone(&self.sse_first_sent),
        })
    }
}

struct CountingReadinessCheck {
    calls: Arc<AtomicUsize>,
    healthy: Arc<AtomicBool>,
}

#[async_trait]
impl ReadinessCheck for CountingReadinessCheck {
    async fn check(&self) -> Result<(), String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.healthy.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err("simulated db failure".into())
        }
    }
}

struct DenyingGovernanceGuard {
    deny_tenant: AtomicBool,
    deny_quota: AtomicBool,
}

#[async_trait]
impl TenantGovernanceGuard for DenyingGovernanceGuard {
    async fn ensure_tenant_active(&self, _tenant_id: &str) -> Result<(), GovernanceDenial> {
        if self.deny_tenant.load(Ordering::Acquire) {
            Err(GovernanceDenial::TenantSuspended("suspended".into()))
        } else {
            Ok(())
        }
    }

    async fn record_login_session(
        &self,
        _session_id: &str,
        _user_id: &str,
        _tenant_id: &str,
        _token_hash: &str,
        _expires_at_ms: i64,
    ) -> Result<(), GovernanceDenial> {
        Ok(())
    }

    async fn revoke_login_session(&self, _session_id: &str) -> Result<bool, GovernanceDenial> {
        Ok(true)
    }

    async fn verify_principal_access(
        &self,
        _principal: &agistack_runtime::PrincipalContext,
        _session_id: Option<&str>,
    ) -> Result<VerifiedPrincipalAccess, GovernanceDenial> {
        if self.deny_tenant.load(Ordering::Acquire) {
            Err(GovernanceDenial::TenantSuspended("tenant suspended".into()))
        } else {
            Ok(VerifiedPrincipalAccess {
                is_platform_superadmin: false,
            })
        }
    }

    async fn reserve_api_quota(
        &self,
        _tenant_id: &str,
        _dimension: ApiQuotaDimension,
        _amount: u64,
        _resource_ref: &str,
        _idempotency_key: &str,
    ) -> Result<Option<String>, GovernanceDenial> {
        if self.deny_quota.load(Ordering::Acquire) {
            Err(GovernanceDenial::QuotaExceeded("quota reached".into()))
        } else {
            Ok(None)
        }
    }
}

#[tokio::test]
async fn main_ws_sends_close_1001_on_shutdown() {
    let dir = std::env::temp_dir().join(format!("agistack-ws-close-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("desktop");
    let pm = PluginManager::new(
        "desktop",
        &dir,
        kernel.clone(),
        Arc::new(NoopWasmJsExecutor),
    );
    let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());
    let shutdown = ShutdownSignal::new();
    let state = ApiState::new("desktop", kernel.clone(), pm, identity)
        .with_require_auth(false)
        .with_shutdown_token(shutdown.clone());
    let app = build_router(state, None);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_shutdown = shutdown.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move { server_shutdown.cancelled().await })
            .await;
    });

    let (mut ws_stream, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/api/v1/ws"))
        .await
        .expect("connect main ws");

    shutdown.cancel();

    let close_msg = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(item) = ws_stream.next().await {
            if let Ok(WsMsg::Close(frame)) = item {
                return Some(frame);
            }
        }
        None
    })
    .await
    .expect("must receive WS close before timeout")
    .expect("must receive Close frame");

    let frame = close_msg.expect("Close frame must include 1001 CloseFrame");
    assert_eq!(frame.code, CloseCode::Away);
    assert!(
        frame.reason.contains("shutting down"),
        "unexpected close reason: {}",
        frame.reason
    );

    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    kernel.dispose().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn plugin_ws_bridge_sends_close_1001_and_notifies_plugin_on_shutdown() {
    let dir = std::env::temp_dir().join(format!("agistack-pws-close-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("desktop");
    let pm = PluginManager::new(
        "desktop",
        &dir,
        kernel.clone(),
        Arc::new(NoopWasmJsExecutor),
    );
    let ws_connected = Arc::new(Notify::new());
    let ws_disconnected = Arc::new(Notify::new());
    let sse_first = Arc::new(Notify::new());
    pm.register_native_plugin(Arc::new(DrainTestFactory {
        ws_connected: Arc::clone(&ws_connected),
        ws_disconnected: Arc::clone(&ws_disconnected),
        sse_first_sent: Arc::clone(&sse_first),
    }));
    pm.bootstrap_all(&["demo.drain".into()]).await;

    let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());
    let shutdown = ShutdownSignal::new();
    let state = ApiState::new("desktop", kernel.clone(), pm, identity)
        .with_require_auth(false)
        .with_shutdown_token(shutdown.clone());
    let app = build_router(state, None);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_shutdown = shutdown.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move { server_shutdown.cancelled().await })
            .await;
    });

    let connected_wait = ws_connected.notified();
    let disconnected_wait = ws_disconnected.notified();
    let (mut ws_stream, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/api/v1/p/demo.drain/ws/live"))
            .await
            .expect("connect plugin ws");
    tokio::time::timeout(Duration::from_secs(2), connected_wait)
        .await
        .expect("plugin handler must connect");
    let ready = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
        .await
        .expect("ready frame timeout")
        .expect("ready frame")
        .expect("ws ok");
    assert_eq!(ready, WsMsg::Text("ready".into()));

    shutdown.cancel();

    let close_frame = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(item) = ws_stream.next().await {
            if let Ok(WsMsg::Close(frame)) = item {
                return frame;
            }
        }
        None
    })
    .await
    .expect("plugin WS client must receive close before timeout")
    .expect("plugin WS Close frame must carry CloseCode::Away (1001)");
    assert_eq!(close_frame.code, CloseCode::Away);

    tokio::time::timeout(Duration::from_secs(2), disconnected_wait)
        .await
        .expect("plugin handler must receive clean disconnect notification on shutdown");

    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    kernel.dispose().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn plugin_sse_stream_terminates_promptly_on_shutdown() {
    let dir = std::env::temp_dir().join(format!("agistack-psse-close-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("desktop");
    let pm = PluginManager::new(
        "desktop",
        &dir,
        kernel.clone(),
        Arc::new(NoopWasmJsExecutor),
    );
    let ws_connected = Arc::new(Notify::new());
    let ws_disconnected = Arc::new(Notify::new());
    let sse_first = Arc::new(Notify::new());
    pm.register_native_plugin(Arc::new(DrainTestFactory {
        ws_connected,
        ws_disconnected,
        sse_first_sent: Arc::clone(&sse_first),
    }));
    pm.bootstrap_all(&["demo.drain".into()]).await;

    let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());
    let shutdown = ShutdownSignal::new();
    let state = ApiState::new("desktop", kernel.clone(), pm, identity)
        .with_require_auth(false)
        .with_shutdown_token(shutdown.clone());
    let app = build_router(state, None);

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/p/demo.drain/sse/live")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mut body_stream = resp.into_body().into_data_stream();

    let first_chunk = tokio::time::timeout(Duration::from_secs(2), body_stream.next())
        .await
        .expect("first SSE chunk timeout")
        .expect("first SSE chunk present")
        .expect("first SSE chunk ok");
    assert!(std::str::from_utf8(&first_chunk)
        .unwrap()
        .contains(r#""alive":true"#));

    shutdown.cancel();

    let next_chunk = tokio::time::timeout(Duration::from_secs(1), body_stream.next())
        .await
        .expect("plugin SSE stream must terminate promptly on shutdown instead of hanging");
    assert!(
        next_chunk.is_none(),
        "expected EOF on plugin SSE stream after shutdown, got {next_chunk:?}"
    );

    kernel.dispose().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn metrics_reads_cached_readiness_without_live_probe_and_exposes_rich_metrics() {
    let dir = std::env::temp_dir().join(format!("agistack-metrics-rich-{}", uuid::Uuid::new_v4()));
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

    let probe_calls = Arc::new(AtomicUsize::new(0));
    let probe_healthy = Arc::new(AtomicBool::new(true));
    let guard = Arc::new(DenyingGovernanceGuard {
        deny_tenant: AtomicBool::new(false),
        deny_quota: AtomicBool::new(true),
    });

    let limiter = Arc::new(LoginRateLimiter::new(LoginRateLimitConfig {
        max_attempts_per_ip: 2,
        max_failures_per_email: 2,
        window: Duration::from_secs(60),
        max_in_flight_per_ip: 4,
        max_in_flight_global: 16,
        max_tracked_keys: 1024,
    }));

    let state = ApiState::new("cloud", kernel.clone(), pm, identity)
        .with_require_auth(true)
        .with_jwt_secret(b"metrics-test-jwt-secret-32-bytes-ok".to_vec())
        .with_readiness_check(Arc::new(CountingReadinessCheck {
            calls: Arc::clone(&probe_calls),
            healthy: Arc::clone(&probe_healthy),
        }))
        .with_governance_guard(guard.clone())
        .with_login_rate_limiter(limiter)
        .with_pg_pool_stats_provider(Arc::new(|| PgPoolStats {
            main_active: 5,
            main_idle: 3,
            main_max: 32,
            lease_active: 1,
            lease_idle: 2,
            lease_max: 8,
        }));

    let main_app = build_router(state.clone(), None);
    let metrics_app = build_metrics_router(state.clone());

    // 1. Scraping /metrics BEFORE any /ready call MUST NOT invoke ReadinessCheck::check()!
    for _ in 0..3 {
        let resp = metrics_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let text = String::from_utf8(
            axum::body::to_bytes(resp.into_body(), 128 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(text.contains("agistack_ready 0\n"));
    }
    assert_eq!(
        probe_calls.load(Ordering::SeqCst),
        0,
        "/metrics must NEVER call ReadinessCheck::check()"
    );

    // 1b. Calling /ready while unhealthy returns 503 and MUST NOT pollute HTTP 5xx class metrics (M-2).
    probe_healthy.store(false, Ordering::Release);
    let unready_resp = main_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unready_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(probe_calls.load(Ordering::SeqCst), 1);

    // 2. Calling /ready once healthy runs check() and caches ready=true.
    probe_healthy.store(true, Ordering::Release);
    let ready_resp = main_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ready_resp.status(), StatusCode::OK);
    assert_eq!(probe_calls.load(Ordering::SeqCst), 2);

    // 3. Repeated /metrics scrapes see cached agistack_ready 1 without calling check() again!
    for _ in 0..3 {
        let resp = metrics_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let text = String::from_utf8(
            axum::body::to_bytes(resp.into_body(), 128 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(text.contains("agistack_ready 1\n"));
    }
    assert_eq!(
        probe_calls.load(Ordering::SeqCst),
        2,
        "/metrics must stay O(1) cached without additional DB queries"
    );

    // 4. Exercise HTTP classes, auth failures, quota denials, governance denials, sandbox ops, sync degraded.
    let login_ok = main_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"email":"owner@acme.io","password":"pass1234","tenant_id":"acme"})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(login_ok.status(), StatusCode::OK);
    let login_body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(login_ok.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let token = login_body["token"].as_str().unwrap().to_string();

    // Missing credentials -> 401 auth failure (unknown/missing).
    let unauth = main_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/me")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Bad login -> 401 auth failure (login/invalid_credentials).
    let bad_login = main_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"email":"owner@acme.io","password":"wrong","tenant_id":"acme"})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_login.status(), StatusCode::UNAUTHORIZED);

    // Quota exceeded on API key mint -> 429 + quota_denials_total{dimension="api_keys"} + governance_denials_total{reason="quota_exceeded"}.
    let quota_denied = main_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/api-keys")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({"label":"k1"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(quota_denied.status(), StatusCode::TOO_MANY_REQUESTS);

    // Tenant suspended governance denial -> 403 + governance_denials_total{reason="tenant_suspended"}.
    guard.deny_tenant.store(true, Ordering::Release);
    let suspended = main_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/me")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(suspended.status(), StatusCode::FORBIDDEN);

    // Direct sandbox op + explicit auth failure + plugin sync degraded flag.
    state.metrics.record_sandbox_operation(
        "cubesandbox",
        SandboxOpLabel::Create,
        SandboxResultLabel::Ok,
    );
    state.metrics.record_sandbox_operation(
        "cubesandbox",
        SandboxOpLabel::Create,
        SandboxResultLabel::QuotaExceeded,
    );
    state
        .metrics
        .record_auth_failure(AuthMethodLabel::Jwt, AuthFailureReason::Expired);
    state.metrics.set_plugin_sync_degraded(true);

    let final_metrics = metrics_app
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(final_metrics.status(), StatusCode::OK);
    let text = String::from_utf8(
        axum::body::to_bytes(final_metrics.into_body(), 128 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();

    for expected in [
        "agistack_up 1\n",
        "agistack_ready 1\n",
        "agistack_http_requests_total ",
        r#"agistack_http_requests_by_class_total{method="GET",status_class="2xx"} "#,
        r#"agistack_http_requests_by_class_total{method="POST",status_class="4xx"} "#,
        r#"agistack_http_request_duration_seconds_bucket{le="0.005"} "#,
        r#"agistack_http_request_duration_seconds_bucket{le="+Inf"} "#,
        "agistack_http_request_duration_seconds_sum ",
        "agistack_http_request_duration_seconds_count ",
        r#"agistack_pg_pool_connections{pool="main",state="active"} 5"#,
        r#"agistack_pg_pool_connections{pool="main",state="idle"} 3"#,
        r#"agistack_pg_pool_connections{pool="lease",state="active"} 1"#,
        r#"agistack_pg_pool_connections{pool="lease",state="idle"} 2"#,
        r#"agistack_pg_pool_max_connections{pool="main"} 32"#,
        r#"agistack_pg_pool_max_connections{pool="lease"} 8"#,
        r#"agistack_governance_denials_total{reason="tenant_suspended"} 1"#,
        r#"agistack_governance_denials_total{reason="quota_exceeded"} 1"#,
        r#"agistack_quota_denials_total{dimension="api_keys"} 1"#,
        r#"agistack_auth_failures_total{method="unknown",reason="missing"} 1"#,
        r#"agistack_auth_failures_total{method="login",reason="invalid_credentials"} 1"#,
        r#"agistack_auth_failures_total{method="jwt",reason="expired"} 1"#,
        r#"agistack_sandbox_operations_total{provider="cubesandbox",op="create",result="ok"} 1"#,
        r#"agistack_sandbox_operations_total{provider="cubesandbox",op="create",result="quota_exceeded"} 1"#,
        "agistack_plugin_sync_degraded 1\n",
    ] {
        assert!(
            text.contains(expected),
            "expected metric snippet `{expected}` in:\n{text}"
        );
    }

    // M-2: /ready 503 responses must never pollute 5xx HTTP class metrics.
    assert!(
        !text.contains(r#"status_class="5xx""#),
        "/ready 503 probe must not record into HTTP 5xx class metrics:\n{text}"
    );
    // I-5: histogram le="+Inf" must strictly equal _count.
    let inf_val = text
        .lines()
        .find_map(|l| {
            l.strip_prefix(r#"agistack_http_request_duration_seconds_bucket{le="+Inf"} "#)
        })
        .expect("+Inf bucket line");
    let count_val = text
        .lines()
        .find_map(|l| l.strip_prefix("agistack_http_request_duration_seconds_count "))
        .expect("_count line");
    assert_eq!(inf_val, count_val);

    kernel.dispose().await;
    let _ = std::fs::remove_dir_all(&dir);
}
