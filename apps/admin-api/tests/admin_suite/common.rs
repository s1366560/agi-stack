//! Shared test harness for `agistack-admin-api` Axum router integration suites.

use std::sync::Arc;

use agistack_admin_api::cluster_telemetry::{
    InMemoryClusterObservabilityReader, MockHostForwardClient, MockHostMetricsScraper,
};
use agistack_admin_api::cubesandbox_client::MockCubeSandboxClient;
use agistack_admin_api::operator_port::FakeOperatorPort;
use agistack_admin_api::seed::{seed_dual_tenant_fixture, FIXTURE_DEFAULT_PASSWORD};
use agistack_admin_api::{build_api_router, build_metrics_router, AppState};
use agistack_admin_contracts::ConfirmChallengeDto;
use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt;

pub const TEST_SECRET: &[u8] = b"0123456789abcdef0123456789abcdef_admin_test";

pub struct TestHarness {
    pub state: AppState,
    pub api: Router,
    pub metrics: Router,
    pub fake_op: Arc<FakeOperatorPort>,
    pub mock_cube: Arc<MockCubeSandboxClient>,
    pub obs_reader: Arc<InMemoryClusterObservabilityReader>,
    pub metrics_scraper: Arc<MockHostMetricsScraper>,
    pub forward_client: Arc<MockHostForwardClient>,
}

pub async fn make_harness(webhook_secret: Option<&str>) -> TestHarness {
    let fake_op = Arc::new(FakeOperatorPort::with_sample_clusters());
    let mock_cube = Arc::new(MockCubeSandboxClient::new());
    let obs_reader = Arc::new(InMemoryClusterObservabilityReader::new());
    let metrics_scraper = Arc::new(MockHostMetricsScraper::new());
    let forward_client = Arc::new(MockHostForwardClient::new());

    let mut state = AppState::in_memory_with_doubles(
        TEST_SECRET.to_vec(),
        fake_op.clone(),
        mock_cube.clone(),
        obs_reader.clone(),
        metrics_scraper.clone(),
        forward_client.clone(),
    )
    .expect("build in-memory state");
    state.webhook_secret = webhook_secret.map(str::to_string);

    seed_dual_tenant_fixture(&state)
        .await
        .expect("seed fixture once");
    seed_dual_tenant_fixture(&state)
        .await
        .expect("seed fixture idempotently");

    let api = build_api_router(state.clone());
    let metrics = build_metrics_router(state.clone());
    TestHarness {
        state,
        api,
        metrics,
        fake_op,
        mock_cube,
        obs_reader,
        metrics_scraper,
        forward_client,
    }
}

pub async fn send_json(
    router: &Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(tok) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
    }
    let req = if let Some(val) = body {
        builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(val.to_string()))
            .expect("build json request")
    } else {
        builder.body(Body::empty()).expect("build empty request")
    };
    let resp = router.clone().oneshot(req).await.expect("dispatch request");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), 2 * 1024 * 1024)
        .await
        .expect("read body");
    let parsed = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
    (status, headers, parsed)
}

pub async fn login_as(router: &Router, email: &str) -> (StatusCode, Value) {
    let (status, headers, body) = send_json(
        router,
        Method::POST,
        "/admin/api/v1/auth/login",
        None,
        Some(json!({
            "email": email,
            "password": FIXTURE_DEFAULT_PASSWORD,
        })),
    )
    .await;
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    (status, body)
}

pub async fn login_token(router: &Router, email: &str) -> (String, String, String) {
    let (status, body) = login_as(router, email).await;
    assert_eq!(status, StatusCode::OK, "login failed for {email}: {body}");
    let token = body["access_token"].as_str().unwrap().to_string();
    let session_id = body["principal"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let user_id = body["principal"]["user_id"].as_str().unwrap().to_string();
    (token, session_id, user_id)
}

pub async fn issue_confirm(
    router: &Router,
    token: &str,
    action: &str,
    target_ref: &str,
    payload: Value,
) -> ConfirmChallengeDto {
    let (status, _, body) = send_json(
        router,
        Method::POST,
        "/admin/api/v1/confirm-challenges",
        Some(token),
        Some(json!({
            "action": action,
            "target_ref": target_ref,
            "payload": payload,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "issue confirm failed: {body}");
    serde_json::from_value(body).expect("decode ConfirmChallengeDto")
}
