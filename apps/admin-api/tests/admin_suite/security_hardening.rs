//! Regression integration tests for Fix Round 1/5 security and interoperability hardening:
//! - Critical #1: Fail-closed `/webhooks/cubesandbox` when secret unconfigured + 256 KiB body cap.
//! - Critical #2: SSRF / traversal / fragment / non-existent cluster blocking on Host forwarding.
//! - Critical #4: Fail-closed empty `allowed_namespaces` for `PlatformOperator` + trim/drop empties.
//! - Critical #5: Wire-compatible `AuthClaims.role` for D-3 promoted `PlatformSuperadmin` AND
//!   legacy bootstrap `superadmin` login + middleware access without `platform_role_bindings` row.
//! - Important #6: Peer-IP login rate limiting immune to spoofed `X-Forwarded-For` headers.
//! - Important #8: Role and namespace scope enforcement inside `POST /confirm-challenges`.

use agistack_admin_api::build_api_router;
use agistack_admin_api::rate_limit::{LoginRateLimitConfig, LoginRateLimiter};
use agistack_admin_api::seed::{
    FIXTURE_AUDITOR_EMAIL, FIXTURE_DEFAULT_PASSWORD, FIXTURE_OPERATOR_EMAIL,
    FIXTURE_SUPERADMIN_EMAIL, FIXTURE_TENANT_ALPHA,
};
use agistack_admin_contracts::{
    ExternalProviderKind, ProviderCapabilityMatrixDto, SandboxAttributionStatus,
};
use agistack_saas_governance::{now_ms, UpsertProviderInput, UpsertSandboxInstanceInput};
use agistack_vault_auth::{verify_session_token, TenantRole};
use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use serde_json::json;
use tower::ServiceExt;

use super::common::{login_token, make_harness, send_json, TEST_SECRET};

#[tokio::test]
async fn critical_1_webhook_fails_closed_when_secret_unconfigured_and_enforces_body_cap() {
    let h = make_harness(None).await;
    let _ = h
        .state
        .external_store
        .upsert_provider(UpsertProviderInput {
            provider_id: "cube-prod".into(),
            kind: ExternalProviderKind::CubeSandbox,
            display_name: "CubeSandbox Prod".into(),
            endpoint_url: "https://cube-api.internal".into(),
            domain: Some("cube.internal".into()),
            secret_record_key: None,
            operator_cr_ref: None,
            enabled: true,
            capabilities: ProviderCapabilityMatrixDto::default(),
            limitations_note: String::new(),
        })
        .await
        .unwrap();
    let _ = h
        .state
        .external_store
        .upsert_instance(UpsertSandboxInstanceInput {
            provider_id: "cube-prod".into(),
            external_sandbox_id: "sb-protected".into(),
            tenant_id: Some(FIXTURE_TENANT_ALPHA.into()),
            user_id: Some("u1".into()),
            session_id: None,
            template_id: "tpl-python".into(),
            state: "running".into(),
            attribution: SandboxAttributionStatus::Attributed,
            vcpu_millis: Some(1000),
            memory_mb: Some(1024),
            encrypted_envd_token: None,
            expires_at_ms: None,
        })
        .await
        .unwrap();

    let wh_body = json!({
        "delivery_id": "deliv-unauth-1",
        "provider_id": "cube-prod",
        "event_type": "sandbox.terminated",
        "external_resource_id": "sb-protected",
        "tenant_id": FIXTURE_TENANT_ALPHA
    })
    .to_string();

    let req = Request::builder()
        .method(Method::POST)
        .uri("/admin/api/v1/webhooks/cubesandbox")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(wh_body))
        .unwrap();
    let resp = h.api.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);

    // Sandbox instance must remain running and untouched.
    let (inst, _) = h
        .state
        .external_store
        .get_instance("cube-prod", "sb-protected")
        .await
        .unwrap()
        .expect("sandbox still present");
    assert_eq!(inst.state, "running");

    // Verify explicit 256 KiB body limit rejects oversized webhook payloads.
    let h_cfg = make_harness(Some("secret-32-bytes-for-body-cap-test")).await;
    let huge = vec![b'a'; 300 * 1024];
    let req_huge = Request::builder()
        .method(Method::POST)
        .uri("/admin/api/v1/webhooks/cubesandbox")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(huge))
        .unwrap();
    let resp_huge = h_cfg.api.clone().oneshot(req_huge).await.unwrap();
    assert_eq!(resp_huge.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn critical_2_host_forward_blocks_traversal_fragment_injection_and_unknown_clusters() {
    let h = make_harness(None).await;
    let (sa_tok, _, _) = login_token(&h.api, FIXTURE_SUPERADMIN_EMAIL).await;

    // Cluster name containing %23 fragment injection must be rejected with 400.
    let (st, _, _) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/clusters/agistack-alpha/evil.example%23/plugins/forward",
        Some(&sa_tok),
        Some(json!({
            "method": "POST",
            "path": "/api/v1/plugins/agistack.demo/toggle"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Non-existent cluster with valid RFC 1123 name must return 404 before forwarding.
    let (st, _, _) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/clusters/agistack-alpha/cluster-does-not-exist/plugins/forward",
        Some(&sa_tok),
        Some(json!({
            "method": "POST",
            "path": "/api/v1/plugins/agistack.demo/toggle"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Percent-encoded traversal & backslash in plugin forward path -> 400.
    for bad_path in [
        "/api/v1/plugins/%2e%2e/tenants/x",
        "/api/v1/plugins/foo\\bar",
        "/api/v1/plugins/foo#frag",
    ] {
        let (st, _, _) = send_json(
            &h.api,
            Method::POST,
            "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/plugins/forward",
            Some(&sa_tok),
            Some(json!({ "method": "POST", "path": bad_path })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "path {bad_path} must fail");
    }

    // Unsafe workspace_id containing encoded ? or # must return 400.
    for bad_ws in ["ws%3Fforce=1", "ws%23frag", ".."] {
        let (st, _, _) = send_json(
            &h.api,
            Method::POST,
            &format!(
                "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/workspaces/{bad_ws}/recover"
            ),
            Some(&sa_tok),
            Some(json!({
                "tenant_id": FIXTURE_TENANT_ALPHA,
                "reason": "test",
                "confirm_cube_master_checked": true
            })),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::BAD_REQUEST,
            "workspace_id {bad_ws} must fail"
        );
    }

    assert!(
        h.forward_client.recorded_calls().is_empty(),
        "zero forward calls must occur on rejected requests"
    );
}

#[tokio::test]
async fn critical_4_platform_operator_empty_allowed_namespaces_fails_closed() {
    let h = make_harness(None).await;
    let (sa_tok, _, _) = login_token(&h.api, FIXTURE_SUPERADMIN_EMAIL).await;
    let (op_tok, _, op_uid) = login_token(&h.api, FIXTURE_OPERATOR_EMAIL).await;
    let (aud_tok, _, aud_uid) = login_token(&h.api, FIXTURE_AUDITOR_EMAIL).await;

    // Set PlatformOperator with whitespace/empty allowed_namespaces -> normalized to [].
    let (st, _, body) = send_json(
        &h.api,
        Method::PUT,
        &format!("/admin/api/v1/platform-roles/{op_uid}"),
        Some(&sa_tok),
        Some(json!({
            "role": "platform_operator",
            "allowed_namespaces": ["   ", ""]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "got {body}");
    assert_eq!(body["allowed_namespaces"].as_array().unwrap().len(), 0);

    // Fail-closed: empty allowed_namespaces grants ZERO cluster visibility and 403 on detail/writes.
    let (st, _, clusters) = send_json(
        &h.api,
        Method::GET,
        "/admin/api/v1/clusters",
        Some(&op_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(clusters.as_array().unwrap().len(), 0);

    let (st, _, _) = send_json(
        &h.api,
        Method::GET,
        "/admin/api/v1/clusters/agistack-alpha/cluster-alpha",
        Some(&op_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, _, _) = send_json(
        &h.api,
        Method::PATCH,
        "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/spec",
        Some(&op_tok),
        Some(json!({ "replicas": 3, "idempotency_key": "idem-empty-ns" })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // PlatformAuditor with empty allowed_namespaces retains read-only visibility across all clusters,
    // and when explicitly scoped to agistack-alpha sees only agistack-alpha.
    let (st, _, aud_all) = send_json(
        &h.api,
        Method::GET,
        "/admin/api/v1/clusters",
        Some(&aud_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(aud_all.as_array().unwrap().len(), 2);

    let (st, _, _) = send_json(
        &h.api,
        Method::PUT,
        &format!("/admin/api/v1/platform-roles/{aud_uid}"),
        Some(&sa_tok),
        Some(json!({
            "role": "platform_auditor",
            "allowed_namespaces": [" agistack-alpha ", ""]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _, aud_scoped) = send_json(
        &h.api,
        Method::GET,
        "/admin/api/v1/clusters",
        Some(&aud_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(aud_scoped.as_array().unwrap().len(), 1);
    assert_eq!(aud_scoped[0]["namespace"], "agistack-alpha");

    let (st, _, _) = send_json(
        &h.api,
        Method::GET,
        "/admin/api/v1/clusters/agistack-beta/cluster-beta",
        Some(&aud_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn critical_5_d3_promoted_superadmin_and_legacy_bootstrap_superadmin_interoperate() {
    let h = make_harness(None).await;
    let (sa_tok, _, _) = login_token(&h.api, FIXTURE_SUPERADMIN_EMAIL).await;

    // (a) D-3 promoted PlatformSuperadmin whose memberships.role == "member".
    let (st, _, created_member) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/users",
        Some(&sa_tok),
        Some(json!({
            "email": "promoted-sa@agistack.local",
            "display_name": "Promoted SA",
            "password": FIXTURE_DEFAULT_PASSWORD,
            "tenant_id": FIXTURE_TENANT_ALPHA,
            "role": "member"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "got {created_member}");
    let promoted_uid = created_member["id"].as_str().unwrap();

    let (st, _, _) = send_json(
        &h.api,
        Method::PUT,
        &format!("/admin/api/v1/platform-roles/{promoted_uid}"),
        Some(&sa_tok),
        Some(json!({
            "role": "platform_superadmin",
            "allowed_namespaces": []
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (promoted_tok, _, _) = login_token(&h.api, "promoted-sa@agistack.local").await;
    let now_secs = (now_ms().max(0) / 1000) as u64;
    let claims = verify_session_token(&promoted_tok, TEST_SECRET, now_secs)
        .expect("verify promoted superadmin JWT");
    assert_eq!(
        claims.role,
        TenantRole::Member,
        "AuthClaims.role must match memberships.role for Host has_current_membership compatibility"
    );

    let (st, _, me) = send_json(
        &h.api,
        Method::GET,
        "/admin/api/v1/auth/me",
        Some(&promoted_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "got {me}");
    assert_eq!(me["platform_role"], "platform_superadmin");
    assert_eq!(me["tenant_role"], "member");

    // (b) Legacy bootstrap superadmin (`memberships.role = "superadmin"`, NO platform_role_bindings row).
    let legacy = h
        .state
        .auth_store
        .create_user(
            "legacy-bootstrap@agistack.local",
            "Legacy Bootstrap SA",
            FIXTURE_DEFAULT_PASSWORD,
            FIXTURE_TENANT_ALPHA,
            "superadmin",
        )
        .await
        .expect("create legacy bootstrap superadmin");
    assert!(
        h.state
            .auth_store
            .get_platform_role(&legacy.id)
            .await
            .unwrap()
            .is_none(),
        "legacy bootstrap user must have no explicit platform_role_bindings row"
    );

    let (legacy_tok, _, _) = login_token(&h.api, "legacy-bootstrap@agistack.local").await;
    let (st, _, legacy_me) = send_json(
        &h.api,
        Method::GET,
        "/admin/api/v1/auth/me",
        Some(&legacy_tok),
        None,
    )
    .await;
    assert_eq!(
        st,
        StatusCode::OK,
        "legacy superadmin /auth/me failed: {legacy_me}"
    );
    assert_eq!(legacy_me["platform_role"], "platform_superadmin");

    let (st, _, ov) = send_json(
        &h.api,
        Method::GET,
        "/admin/api/v1/overview",
        Some(&legacy_tok),
        None,
    )
    .await;
    assert_eq!(
        st,
        StatusCode::OK,
        "legacy superadmin /overview failed: {ov}"
    );
}

#[tokio::test]
async fn important_6_spoofed_xff_does_not_bypass_login_rate_limiting() {
    let mut h = make_harness(None).await;
    assert!(
        !h.state.trust_proxy_headers,
        "trust_proxy_headers must default to false"
    );
    h.state.login_limiter = LoginRateLimiter::new(LoginRateLimitConfig {
        max_attempts_per_ip: 4,
        ..Default::default()
    });
    let api = build_api_router(h.state.clone());

    let mut hit_429 = false;
    let peer: std::net::SocketAddr = "203.0.113.42:44321".parse().unwrap();
    for i in 0..8 {
        let body = json!({
            "email": format!("unknown-user-{i}@agistack.local"),
            "password": "wrong-password-123"
        })
        .to_string();
        let mut req = Request::builder()
            .method(Method::POST)
            .uri("/admin/api/v1/auth/login")
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-forwarded-for", format!("198.51.100.{}", i + 1))
            .body(Body::from(body))
            .unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(peer));
        let resp = api.clone().oneshot(req).await.unwrap();
        if resp.status() == StatusCode::TOO_MANY_REQUESTS {
            hit_429 = true;
            break;
        }
    }
    assert!(
        hit_429,
        "rotating X-Forwarded-For headers must not bypass per-IP login rate limit when trust_proxy_headers=false"
    );
}

#[tokio::test]
async fn important_8_confirm_challenges_enforce_role_and_namespace_scope() {
    let h = make_harness(None).await;
    let (op_tok, _, _) = login_token(&h.api, FIXTURE_OPERATOR_EMAIL).await;

    // PlatformOperator cannot request tenant.suspend challenge (PlatformSuperadmin only).
    let (st, _, _) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/confirm-challenges",
        Some(&op_tok),
        Some(json!({
            "action": "tenant.suspend",
            "target_ref": FIXTURE_TENANT_ALPHA,
            "payload": { "status": "suspended" }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // PlatformOperator scoped to agistack-alpha cannot request challenge for agistack-beta.
    let (st, _, _) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/confirm-challenges",
        Some(&op_tok),
        Some(json!({
            "action": "cluster.maintenance",
            "target_ref": "agistack-beta/cluster-beta",
            "payload": { "paused": true }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // PlatformOperator scoped to agistack-alpha CAN request challenge for agistack-alpha.
    let (st, _, body) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/confirm-challenges",
        Some(&op_tok),
        Some(json!({
            "action": "cluster.maintenance",
            "target_ref": "agistack-alpha/cluster-alpha",
            "payload": { "paused": true }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "got {body}");

    // Unknown action fails closed with 400.
    let (st, _, _) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/confirm-challenges",
        Some(&op_tok),
        Some(json!({
            "action": "custom.unlisted",
            "target_ref": "anything",
            "payload": {}
        })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}
