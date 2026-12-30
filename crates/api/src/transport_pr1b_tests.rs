//! PR-1B Area 4 transport hardening TDD regression tests covering:
//! - P1-C5 / P3-16: Cloud fail-closed CORS, explicit methods/headers allowlists,
//!   global security headers + plugin frame exemption, HSTS gating on `secure_transport`,
//!   Cookie `Secure` derived from `secure_transport` (immune to `Host` spoofing),
//!   and minimal unauthenticated Cloud `/health` & `/api/v1/profile`.

use std::sync::Arc;

use agistack_plugins::PluginManager;
use agistack_runtime::HostKernel;
use agistack_vault_auth::{TenantRole, TenantUserStore};
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;

use crate::security_pr1b_tests::{mint_jwt, CloudSandboxTestStubFactory};
use crate::tests::NoopWasmJsExecutor;
use crate::{build_router, ApiState};

#[tokio::test]
async fn security_headers_are_emitted_globally_and_exempt_plugin_frames() {
    let dir = std::env::temp_dir().join(format!("agistack-pr1b-sechdr-{}", uuid::Uuid::new_v4()));
    let web = dir.join("web");
    std::fs::create_dir_all(&web).unwrap();
    let html = r#"<meta property="csp-nonce" nonce="__AGISTACK_CSP_NONCE__"><script nonce="__AGISTACK_CSP_NONCE__"></script>"#;
    std::fs::write(web.join("index.html"), html).unwrap();
    std::fs::write(
        web.join("plugin-frame.html"),
        format!(r#"<meta name="agistack-plugin-frame" content="1">{html}"#),
    )
    .unwrap();

    let kernel = HostKernel::new("desktop");
    let pm = PluginManager::new(
        "desktop",
        &dir,
        kernel.clone(),
        Arc::new(NoopWasmJsExecutor),
    );
    let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());
    let state = ApiState::new("desktop", kernel.clone(), pm, identity).with_require_auth(false);
    let app = build_router(state, Some(web));

    // Regular API route (/health) carries nosniff, Referrer-Policy, and X-Frame-Options: DENY (no HSTS on desktop).
    let health = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    assert_eq!(
        health
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        health
            .headers()
            .get(header::REFERRER_POLICY)
            .and_then(|v| v.to_str().ok()),
        Some("no-referrer")
    );
    assert_eq!(
        health
            .headers()
            .get(header::X_FRAME_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("DENY")
    );
    assert!(health
        .headers()
        .get(header::STRICT_TRANSPORT_SECURITY)
        .is_none());

    // Embedded plugin frame HTML carries CSP with frame-ancestors 'self' and MUST NOT carry X-Frame-Options: DENY.
    let frame = app
        .oneshot(
            Request::builder()
                .uri("/plugin-frame.html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(frame.status(), StatusCode::OK);
    assert!(frame
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("frame-ancestors")));
    assert_eq!(
        frame
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert!(
        frame.headers().get(header::X_FRAME_OPTIONS).is_none(),
        "plugin frame carrying CSP frame-ancestors must not set X-Frame-Options: DENY"
    );

    kernel.dispose().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn minimal_cloud_health_strips_plugin_inventory_while_desktop_preserves_it() {
    let dir = std::env::temp_dir().join(format!("agistack-pr1b-health-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("cloud");
    let pm = PluginManager::new("cloud", &dir, kernel.clone(), Arc::new(NoopWasmJsExecutor));
    pm.register_native_plugin(Arc::new(CloudSandboxTestStubFactory));
    pm.bootstrap_all(&["agistack.cloud-sandbox".into()]).await;

    let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());
    let cloud_state = ApiState::new(
        "cloud",
        kernel.clone(),
        Arc::clone(&pm),
        Arc::clone(&identity),
    )
    .with_require_auth(true);
    let cloud_app = build_router(cloud_state, None);

    for uri in ["/health", "/api/v1/profile"] {
        let resp = cloud_app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let body: crate::contracts_host::HealthResponse = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body.status, "ok");
        assert_eq!(body.profile, "cloud");
        assert!(!body.version.is_empty());
        assert!(
            body.active_plugins.is_empty(),
            "unauthenticated Cloud {uri} must strip active_plugins; got {:?}",
            body.active_plugins
        );
        assert!(
            body.active_capabilities.is_empty(),
            "unauthenticated Cloud {uri} must strip active_capabilities; got {:?}",
            body.active_capabilities
        );
    }

    // Desktop profile preserves plugin inventory on /health for local UX & E2E contracts.
    let desktop_state =
        ApiState::new("desktop", kernel.clone(), pm, identity).with_require_auth(false);
    let desktop_app = build_router(desktop_state, None);
    let resp = desktop_app
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
        .await
        .unwrap();
    let body: crate::contracts_host::HealthResponse = serde_json::from_slice(&bytes).unwrap();
    assert!(body
        .active_plugins
        .iter()
        .any(|p| p == "agistack.cloud-sandbox"));

    kernel.dispose().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cors_layer_uses_explicit_methods_and_headers_not_any_wildcard() {
    let dir = std::env::temp_dir().join(format!("agistack-pr1b-cors-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("cloud");
    let pm = PluginManager::new("cloud", &dir, kernel.clone(), Arc::new(NoopWasmJsExecutor));
    let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());
    let state = ApiState::new("cloud", kernel.clone(), pm, identity)
        .with_require_auth(true)
        .with_cors_origins(vec!["https://console.agistack.example".into()]);
    let app = build_router(state, None);

    let preflight = app
        .oneshot(
            Request::builder()
                .method("OPTIONS")
                .uri("/health")
                .header(header::ORIGIN, "https://console.agistack.example")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                .header(
                    header::ACCESS_CONTROL_REQUEST_HEADERS,
                    "authorization, content-type, x-agistack-plugin-generation",
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        preflight
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some("https://console.agistack.example")
    );
    let allow_methods = preflight
        .headers()
        .get(header::ACCESS_CONTROL_ALLOW_METHODS)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert_ne!(
        allow_methods, "*",
        "CORS allow_methods must be explicit, not '*'"
    );
    assert!(allow_methods.contains("POST") && allow_methods.contains("GET"));

    let allow_headers = preflight
        .headers()
        .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert_ne!(
        allow_headers, "*",
        "CORS allow_headers must be explicit, not '*'"
    );
    let lower_hdrs = allow_headers.to_ascii_lowercase();
    for expected in [
        "authorization",
        "content-type",
        "x-agistack-plugin-generation",
        "x-agistack-patch-revision",
        "idempotency-key",
    ] {
        assert!(
            lower_hdrs.contains(expected),
            "expected explicit CORS allow_headers to include '{expected}'; got '{allow_headers}'"
        );
    }

    kernel.dispose().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn non_loopback_cloud_cors_fails_closed_against_localhost_and_wildcard_and_emits_hsts() {
    let dir =
        std::env::temp_dir().join(format!("agistack-pr1b-cloud-cors-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("cloud");
    let pm = PluginManager::new("cloud", &dir, kernel.clone(), Arc::new(NoopWasmJsExecutor));
    let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());

    // 1. Empty cors_origins in non-loopback Cloud (secure_transport = true):
    //    MUST NOT fall back to http://localhost:3000; MUST emit HSTS.
    let empty_state = ApiState::new(
        "cloud",
        kernel.clone(),
        Arc::clone(&pm),
        Arc::clone(&identity),
    )
    .with_require_auth(true)
    .with_cors_origins(Vec::new())
    .with_secure_transport(true);
    let empty_app = build_router(empty_state, None);

    let preflight_localhost = empty_app
        .clone()
        .oneshot(
            Request::builder()
                .method("OPTIONS")
                .uri("/health")
                .header(header::ORIGIN, "http://localhost:3000")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        preflight_localhost
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none(),
        "non-loopback Cloud with empty cors_origins must NOT allow http://localhost:3000"
    );

    let hsts_resp = empty_app
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        hsts_resp
            .headers()
            .get(header::STRICT_TRANSPORT_SECURITY)
            .and_then(|v| v.to_str().ok()),
        Some("max-age=31536000; includeSubDomains")
    );

    // 2. Wildcard "*" passed in cors_origins with secure_transport = true MUST be ignored (fail closed).
    let wildcard_state = ApiState::new(
        "cloud",
        kernel.clone(),
        Arc::clone(&pm),
        Arc::clone(&identity),
    )
    .with_require_auth(true)
    .with_cors_origins(vec!["*".into()])
    .with_secure_transport(true);
    let wildcard_app = build_router(wildcard_state, None);
    let preflight_evil = wildcard_app
        .oneshot(
            Request::builder()
                .method("OPTIONS")
                .uri("/health")
                .header(header::ORIGIN, "https://evil.example")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        preflight_evil
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none(),
        "non-loopback Cloud must never honor wildcard '*' CORS origin"
    );

    // 3. Loopback Cloud (secure_transport = false) omits HSTS and preserves localhost fallback.
    let loopback_state = ApiState::new("cloud", kernel.clone(), pm, identity)
        .with_require_auth(true)
        .with_cors_origins(Vec::new())
        .with_secure_transport(false);
    let loopback_app = build_router(loopback_state, None);
    let loopback_resp = loopback_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        loopback_resp
            .headers()
            .get(header::STRICT_TRANSPORT_SECURITY)
            .is_none(),
        "loopback Cloud (secure_transport = false) must not emit HSTS"
    );
    let loopback_cors = loopback_app
        .oneshot(
            Request::builder()
                .method("OPTIONS")
                .uri("/health")
                .header(header::ORIGIN, "http://localhost:3000")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        loopback_cors
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some("http://localhost:3000")
    );

    kernel.dispose().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn asset_cookie_secure_attribute_tracks_secure_transport_not_spoofed_host_header() {
    let dir = std::env::temp_dir().join(format!("agistack-pr1b-cookie-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("cloud");
    let pm = PluginManager::new("cloud", &dir, kernel.clone(), Arc::new(NoopWasmJsExecutor));
    let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());
    let jwt_secret = b"0123456789abcdef0123456789abcdef".to_vec();
    let (user, _) = identity
        .create_user(
            "cookie@example.com",
            "Cookie",
            "password1234",
            "default",
            TenantRole::Member,
        )
        .unwrap();
    let token = mint_jwt(&jwt_secret, "default", &user.id, TenantRole::Member);

    // 1. secure_transport = true: Set-Cookie MUST carry `; Secure` even with spoofed Host: localhost / 127.0.0.1.
    let secure_state = ApiState::new(
        "cloud",
        kernel.clone(),
        Arc::clone(&pm),
        Arc::clone(&identity),
    )
    .with_require_auth(true)
    .with_jwt_secret(jwt_secret.clone())
    .with_secure_transport(true);
    let secure_app = build_router(secure_state, None);

    for spoofed_host in ["localhost", "127.0.0.1:8000", "app.agistack.example"] {
        let resp = secure_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/ui/boot-graph")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::HOST, spoofed_host)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let set_cookie = resp
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .expect("boot-graph must issue asset cookie for JWT caller");
        assert!(
            set_cookie.contains("; Secure"),
            "secure_transport=true must set '; Secure' even with Host={spoofed_host}; got: {set_cookie}"
        );
    }

    // 2. secure_transport = false (loopback / desktop): Set-Cookie omits `; Secure`.
    let local_state = ApiState::new("cloud", kernel.clone(), pm, identity)
        .with_require_auth(true)
        .with_jwt_secret(jwt_secret)
        .with_secure_transport(false);
    let local_app = build_router(local_state, None);
    let resp = local_app
        .oneshot(
            Request::builder()
                .uri("/api/v1/ui/boot-graph")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::HOST, "app.agistack.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let set_cookie = resp
        .headers()
        .get(header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .expect("boot-graph must issue asset cookie");
    assert!(
        !set_cookie.contains("; Secure"),
        "secure_transport=false must omit '; Secure'; got: {set_cookie}"
    );

    kernel.dispose().await;
    let _ = std::fs::remove_dir_all(&dir);
}
