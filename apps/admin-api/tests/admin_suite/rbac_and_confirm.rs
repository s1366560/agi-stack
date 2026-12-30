//! Router integration tests for 3-tier Platform RBAC, namespace scoping, live 0-second revocation,
//! double-confirmation anti-replay (`409 Conflict`), isolated `/metrics` port, and login rate limits.

use agistack_admin_api::rate_limit::{LoginRateLimitConfig, LoginRateLimiter};
use agistack_admin_api::seed::{
    FIXTURE_ALPHA_ADMIN_EMAIL, FIXTURE_ALPHA_MEMBER_EMAIL, FIXTURE_AUDITOR_EMAIL,
    FIXTURE_BETA_ADMIN_EMAIL, FIXTURE_OPERATOR_EMAIL, FIXTURE_SUPERADMIN_EMAIL,
    FIXTURE_TENANT_ALPHA, FIXTURE_TENANT_BETA,
};
use agistack_admin_api::{build_api_router, build_metrics_router};
use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use super::common::{issue_confirm, login_as, login_token, make_harness, send_json};

#[tokio::test]
async fn rbac_three_tiers_namespace_scope_and_zero_second_revocation() {
    let h = make_harness(None).await;

    for non_platform in [
        FIXTURE_ALPHA_ADMIN_EMAIL,
        FIXTURE_ALPHA_MEMBER_EMAIL,
        FIXTURE_BETA_ADMIN_EMAIL,
    ] {
        let (st, body) = login_as(&h.api, non_platform).await;
        assert_eq!(
            st,
            StatusCode::FORBIDDEN,
            "expected 403 for {non_platform}: {body}"
        );
    }

    let (sa_tok, _sa_sess, _sa_uid) = login_token(&h.api, FIXTURE_SUPERADMIN_EMAIL).await;
    let (op_tok, op_sess, _op_uid) = login_token(&h.api, FIXTURE_OPERATOR_EMAIL).await;
    let (aud_tok, _aud_sess, aud_uid) = login_token(&h.api, FIXTURE_AUDITOR_EMAIL).await;

    let (st, headers, me) = send_json(
        &h.api,
        Method::GET,
        "/admin/api/v1/auth/me",
        Some(&sa_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(me["platform_role"], "platform_superadmin");
    assert_eq!(headers.get("x-content-type-options").unwrap(), "nosniff");
    assert_eq!(headers.get("x-frame-options").unwrap(), "DENY");
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");

    let (st, _, ov) = send_json(
        &h.api,
        Method::GET,
        "/admin/api/v1/overview",
        Some(&aud_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ov["total_tenants"], 2);

    let (st, _, _) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/tenants",
        Some(&aud_tok),
        Some(json!({ "id": "t-aud", "name": "Nope" })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, _, _) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/backups",
        Some(&aud_tok),
        Some(json!({ "idempotency_key": "aud-bk-1" })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, _, _) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/tenants",
        Some(&op_tok),
        Some(json!({ "id": "t-op", "name": "Nope" })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, _, _) = send_json(
        &h.api,
        Method::PUT,
        &format!("/admin/api/v1/tenants/{FIXTURE_TENANT_ALPHA}/quota"),
        Some(&op_tok),
        Some(json!({ "expected_revision": 1, "limits": { "max_members": 99 } })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, _, clusters) = send_json(
        &h.api,
        Method::GET,
        "/admin/api/v1/clusters",
        Some(&op_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let list = clusters.as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["namespace"], "agistack-alpha");

    let (st, _, _) = send_json(
        &h.api,
        Method::GET,
        "/admin/api/v1/clusters/agistack-beta/cluster-beta",
        Some(&op_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, _, _) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/clusters/agistack-beta/cluster-beta/backups",
        Some(&op_tok),
        Some(json!({ "idempotency_key": "op-bk-beta" })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, _, receipt) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/backups",
        Some(&op_tok),
        Some(json!({ "idempotency_key": "op-bk-alpha" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "expected backup ok: {receipt}");
    assert_eq!(receipt["kind"], "AgiStackBackup");

    // 0-second session revocation.
    let (st, _, _) = send_json(
        &h.api,
        Method::POST,
        &format!("/admin/api/v1/sessions/{op_sess}/revoke"),
        Some(&sa_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _, _) = send_json(
        &h.api,
        Method::GET,
        "/admin/api/v1/auth/me",
        Some(&op_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 0-second platform role revocation.
    let (st, _, _) = send_json(
        &h.api,
        Method::DELETE,
        &format!("/admin/api/v1/platform-roles/{aud_uid}"),
        Some(&sa_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _, _) = send_json(
        &h.api,
        Method::GET,
        "/admin/api/v1/auth/me",
        Some(&aud_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Audit trail captures denials and mutations.
    let (st, _, audit) = send_json(
        &h.api,
        Method::GET,
        "/admin/api/v1/audit?limit=100",
        Some(&sa_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(audit["total"].as_u64().unwrap() >= 8);
}

#[tokio::test]
async fn double_confirm_enforces_impact_preview_and_rejects_replay_with_409() {
    let h = make_harness(None).await;
    let (sa_tok, _, _) = login_token(&h.api, FIXTURE_SUPERADMIN_EMAIL).await;

    let (st, _, _) = send_json(
        &h.api,
        Method::PATCH,
        &format!("/admin/api/v1/tenants/{FIXTURE_TENANT_BETA}"),
        Some(&sa_tok),
        Some(json!({ "status": "suspended" })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let ch = issue_confirm(
        &h.api,
        &sa_tok,
        "tenant.suspend",
        FIXTURE_TENANT_BETA,
        json!({ "status": "suspended" }),
    )
    .await;
    assert_eq!(ch.affected_tenants, vec![FIXTURE_TENANT_BETA.to_string()]);

    let suspend_body = json!({
        "status": "suspended",
        "confirm_token": ch.confirm_token,
        "confirm_phrase": ch.required_phrase,
        "idempotency_key": "idem-suspend-beta-1"
    });
    let (st, _, body) = send_json(
        &h.api,
        Method::PATCH,
        &format!("/admin/api/v1/tenants/{FIXTURE_TENANT_BETA}"),
        Some(&sa_tok),
        Some(suspend_body.clone()),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "got {body}");
    assert_eq!(body["status"], "suspended");

    let (st, _, replay) = send_json(
        &h.api,
        Method::PATCH,
        &format!("/admin/api/v1/tenants/{FIXTURE_TENANT_BETA}"),
        Some(&sa_tok),
        Some(suspend_body),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "expected 409 replay: {replay}");
    assert_eq!(replay["error"]["code"], "confirm_replay");

    let m_payload = json!({ "paused": true, "force_resume_token": Value::Null });
    let m_ch = issue_confirm(
        &h.api,
        &sa_tok,
        "cluster.maintenance",
        "agistack-alpha/cluster-alpha",
        m_payload,
    )
    .await;
    assert_eq!(
        m_ch.affected_tenants,
        vec![FIXTURE_TENANT_ALPHA.to_string()]
    );
    let maint_body = json!({
        "paused": true,
        "confirm": {
            "confirm_token": m_ch.confirm_token,
            "confirm_phrase": m_ch.required_phrase,
            "idempotency_key": "idem-maint-1"
        }
    });
    let (st, _, _) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/maintenance",
        Some(&sa_tok),
        Some(maint_body.clone()),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _, _) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/maintenance",
        Some(&sa_tok),
        Some(maint_body),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
}

#[tokio::test]
async fn metrics_port_isolation_and_login_rate_limiting() {
    let mut h = make_harness(None).await;
    h.state.login_limiter = LoginRateLimiter::new(LoginRateLimitConfig {
        max_failures_per_email: 2,
        max_attempts_per_ip: 10,
        ..LoginRateLimitConfig::default()
    });
    h.api = build_api_router(h.state.clone());
    h.metrics = build_metrics_router(h.state.clone());

    for (method, uri) in [
        (Method::GET, "/metrics"),
        (Method::GET, "/metrics/"),
        (Method::GET, "/metrics/extra"),
        (Method::POST, "/metrics"),
    ] {
        let resp_api_metrics = h
            .api
            .clone()
            .oneshot(
                Request::builder()
                    .method(method.clone())
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp_api_metrics.status(),
            StatusCode::NOT_FOUND,
            "main API router must return 404 for {method} {uri}"
        );
    }

    for router in [&h.api, &h.metrics] {
        for path in ["/healthz", "/readyz"] {
            let (st, _, _) = send_json(router, Method::GET, path, None, None).await;
            assert_eq!(st, StatusCode::OK, "probe {path} failed");
        }
    }

    let resp_metrics = h
        .metrics
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_metrics.status(), StatusCode::OK);
    let body = String::from_utf8(
        to_bytes(resp_metrics.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(body.contains("agistack_admin_http_requests_total"));
    assert!(body.contains("agistack_admin_confirm_replays_total"));

    for _ in 0..2 {
        let (st, _, _) = send_json(
            &h.api,
            Method::POST,
            "/admin/api/v1/auth/login",
            None,
            Some(json!({
                "email": FIXTURE_SUPERADMIN_EMAIL,
                "password": "wrong-password"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
    }
    let (st, headers, _) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/auth/login",
        None,
        Some(json!({
            "email": FIXTURE_SUPERADMIN_EMAIL,
            "password": "wrong-password"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert!(headers.get(header::RETRY_AFTER).is_some());
}

#[tokio::test]
async fn spa_fallback_preserves_api_404_and_cors_is_fail_closed() {
    let dir = tempfile::tempdir().expect("create temp web dist");
    std::fs::write(
        dir.path().join("index.html"),
        "<!doctype html><html><body>Admin Portal SPA</body></html>",
    )
    .unwrap();

    let mut h = make_harness(None).await;
    h.state.web_dist = Some(dir.path().to_path_buf());
    h.state.cors_origins = vec!["https://admin.example.com".into()];
    let api = build_api_router(h.state.clone());

    // Non-API path falls back to SPA index.html.
    let resp_spa = api
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/clusters/agistack-alpha")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_spa.status(), StatusCode::OK);
    let html = String::from_utf8(
        to_bytes(resp_spa.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("Admin Portal SPA"));

    // Unknown API path returns JSON 404 + no-store (never SPA HTML).
    let (st, headers, body) = send_json(
        &api,
        Method::GET,
        "/admin/api/v1/does-not-exist",
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    assert_eq!(body["error"]["code"], "not_found");

    // Metrics paths MUST return 404 even when SPA fallback is mounted.
    for (method, uri) in [
        (Method::GET, "/metrics"),
        (Method::GET, "/metrics/"),
        (Method::GET, "/metrics/extra"),
        (Method::POST, "/metrics"),
    ] {
        let (st_m, hdr_m, _) = send_json(&api, method.clone(), uri, None, None).await;
        assert_eq!(
            st_m,
            StatusCode::NOT_FOUND,
            "SPA fallback must never serve {method} {uri}"
        );
        assert_eq!(hdr_m.get(header::CACHE_CONTROL).unwrap(), "no-store");
    }

    // CORS allows explicitly configured origin and omits header for unlisted origins.
    let resp_ok = api
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::OPTIONS)
                .uri("/admin/api/v1/auth/login")
                .header(header::ORIGIN, "https://admin.example.com")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp_ok
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some("https://admin.example.com")
    );

    let resp_denied = api
        .oneshot(
            Request::builder()
                .method(Method::OPTIONS)
                .uri("/admin/api/v1/auth/login")
                .header(header::ORIGIN, "https://evil.example.org")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp_denied
        .headers()
        .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .is_none());
}
