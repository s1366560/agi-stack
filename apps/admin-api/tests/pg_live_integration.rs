//! Live PostgreSQL 16 integration test for `agistack-admin-api` verifying:
//! - Migrations `0001..0019`
//! - Idempotent `--seed-dual-tenant-fixture` seeding
//! - Real PG-backed auth, 0-second session revocation, quotas, audit trail redaction
//! - `PgConfirmRedemptionStore` anti-replay (`409 Conflict`)
//! - `PgProviderSecretStore` AES-256-GCM encryption
//! - Decision D-2 direct shared-PG read aggregation for RFC 0001 plugins & RFC 0002 workspaces/GC
//!
//! Run explicitly against a disposable PG16 container with:
//! `AGISTACK_TEST_DATABASE_URL=postgres://... cargo test --locked -p agistack-admin-api --test pg_live_integration -- --ignored --nocapture`

use std::sync::Arc;

use agistack_admin_api::cluster_telemetry::{
    MockHostForwardClient, MockHostMetricsScraper, PgClusterObservabilityReader,
};
use agistack_admin_api::cubesandbox_client::MockCubeSandboxClient;
use agistack_admin_api::metrics::AdminMetrics;
use agistack_admin_api::operator_port::FakeOperatorPort;
use agistack_admin_api::rate_limit::LoginRateLimiter;
use agistack_admin_api::secret_vault::PgProviderSecretStore;
use agistack_admin_api::seed::{
    seed_dual_tenant_fixture, FIXTURE_DEFAULT_PASSWORD, FIXTURE_OPERATOR_EMAIL,
    FIXTURE_SUPERADMIN_EMAIL, FIXTURE_TENANT_ALPHA, FIXTURE_TENANT_BETA,
};
use agistack_admin_api::{build_api_router, AppState};
use agistack_admin_contracts::ConfirmChallengeDto;
use agistack_saas_governance::{
    now_ms, DoubleConfirmService, PgConfirmRedemptionStore, PgExternalResourceStore,
    PgPlatformAuditStore, PgPlatformAuthStore, PgQuotaLedger,
};
use agistack_storage_pg::PgStore;
use agistack_vault_auth::SecretCipher;
use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt;

const PG_TEST_SECRET: &[u8] = b"pg16_live_test_secret_key_must_be_at_least_32_bytes_long";
const PG_TEST_VAULT_HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

async fn send_json(
    router: &Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(tok) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
    }
    let req = if let Some(val) = body {
        builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(val.to_string()))
            .unwrap()
    } else {
        builder.body(Body::empty()).unwrap()
    };
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 2 * 1024 * 1024).await.unwrap();
    let parsed = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
    (status, parsed)
}

#[tokio::test]
#[ignore = "requires live PostgreSQL 16 via AGISTACK_TEST_DATABASE_URL"]
async fn live_pg16_full_control_plane_and_d2_read_aggregation() {
    let db_url = std::env::var("AGISTACK_TEST_DATABASE_URL")
        .expect("AGISTACK_TEST_DATABASE_URL must be set for pg_live_integration");

    let pg = PgStore::connect(&db_url, 8).await.expect("connect PG16");
    pg.migrate().await.expect("run migrations 0001..0019");
    pg.verify_migrations_present()
        .await
        .expect("verify schema >= 19");

    let pool = pg.pool().clone();
    let cipher = SecretCipher::from_master_key_str(PG_TEST_VAULT_HEX).expect("valid vault key");
    let state = AppState {
        secret_key: Arc::new(PG_TEST_SECRET.to_vec()),
        pg_pool: Some(pool.clone()),
        pg_project_id: "default".into(),
        watch_namespace: None,
        webhook_secret: None,
        session_ttl_secs: 3600,
        cors_origins: Vec::new(),
        trust_proxy_headers: false,
        web_dist: None,
        auth_store: Arc::new(PgPlatformAuthStore::new(pool.clone())),
        quota_ledger: Arc::new(PgQuotaLedger::new(pool.clone())),
        audit_store: Arc::new(PgPlatformAuditStore::new(pool.clone())),
        external_store: Arc::new(PgExternalResourceStore::new(pool.clone())),
        secret_store: Arc::new(PgProviderSecretStore::new(pg.secret_store(), Some(cipher))),
        confirm_service: DoubleConfirmService::new(PG_TEST_SECRET.to_vec()).unwrap(),
        confirm_store: Arc::new(PgConfirmRedemptionStore::new(pool.clone())),
        operator_port: Arc::new(FakeOperatorPort::with_sample_clusters()),
        cubesandbox_client: Arc::new(MockCubeSandboxClient::new()),
        observability_reader: Arc::new(PgClusterObservabilityReader::new(pool.clone())),
        host_metrics_scraper: Arc::new(MockHostMetricsScraper::new()),
        host_forward_client: Arc::new(MockHostForwardClient::new()),
        login_limiter: LoginRateLimiter::default(),
        metrics: Arc::new(AdminMetrics::new()),
    };

    // Seed dual-tenant fixture twice (idempotent against real PG16).
    seed_dual_tenant_fixture(&state)
        .await
        .expect("seed fixture 1");
    seed_dual_tenant_fixture(&state)
        .await
        .expect("seed fixture 2");

    let api = build_api_router(state.clone());

    // 1. Live PG /readyz check.
    let (st, ready) = send_json(&api, Method::GET, "/readyz", None, None).await;
    assert_eq!(st, StatusCode::OK, "readyz failed: {ready}");

    // 2. Login as Superadmin + Operator and verify live PG session revocation.
    let (st, sa_login) = send_json(
        &api,
        Method::POST,
        "/admin/api/v1/auth/login",
        None,
        Some(json!({
            "email": FIXTURE_SUPERADMIN_EMAIL,
            "password": FIXTURE_DEFAULT_PASSWORD
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "sa login failed: {sa_login}");
    let sa_tok = sa_login["access_token"].as_str().unwrap().to_string();

    let (st, op_login) = send_json(
        &api,
        Method::POST,
        "/admin/api/v1/auth/login",
        None,
        Some(json!({
            "email": FIXTURE_OPERATOR_EMAIL,
            "password": FIXTURE_DEFAULT_PASSWORD
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "op login failed: {op_login}");
    let op_tok = op_login["access_token"].as_str().unwrap().to_string();
    let op_sess = op_login["principal"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let (st, _) = send_json(
        &api,
        Method::POST,
        &format!("/admin/api/v1/sessions/{op_sess}/revoke"),
        Some(&sa_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = send_json(
        &api,
        Method::GET,
        "/admin/api/v1/auth/me",
        Some(&op_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 3. PG-backed Quota optimistic concurrency + Usage summary.
    let (st, quota) = send_json(
        &api,
        Method::GET,
        &format!("/admin/api/v1/tenants/{FIXTURE_TENANT_ALPHA}/quota"),
        Some(&sa_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let rev = quota["revision"].as_u64().unwrap();
    let (st, updated_q) = send_json(
        &api,
        Method::PUT,
        &format!("/admin/api/v1/tenants/{FIXTURE_TENANT_ALPHA}/quota"),
        Some(&sa_tok),
        Some(json!({
            "expected_revision": rev,
            "limits": { "max_members": 40 }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "quota update failed: {updated_q}");
    assert_eq!(updated_q["revision"], rev + 1);

    let (st, usage) = send_json(
        &api,
        Method::GET,
        &format!("/admin/api/v1/tenants/{FIXTURE_TENANT_ALPHA}/usage"),
        Some(&sa_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(usage["tenant_id"], FIXTURE_TENANT_ALPHA);

    // 4. PgConfirmRedemptionStore anti-replay (`409 Conflict`).
    let (st, ch_val) = send_json(
        &api,
        Method::POST,
        "/admin/api/v1/confirm-challenges",
        Some(&sa_tok),
        Some(json!({
            "action": "tenant.suspend",
            "target_ref": FIXTURE_TENANT_BETA,
            "payload": { "status": "suspended" }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let ch: ConfirmChallengeDto = serde_json::from_value(ch_val).unwrap();
    let suspend_body = json!({
        "status": "suspended",
        "confirm_token": ch.confirm_token,
        "confirm_phrase": ch.required_phrase,
        "idempotency_key": "pg-live-suspend-1"
    });
    let (st, _) = send_json(
        &api,
        Method::PATCH,
        &format!("/admin/api/v1/tenants/{FIXTURE_TENANT_BETA}"),
        Some(&sa_tok),
        Some(suspend_body.clone()),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, replay) = send_json(
        &api,
        Method::PATCH,
        &format!("/admin/api/v1/tenants/{FIXTURE_TENANT_BETA}"),
        Some(&sa_tok),
        Some(suspend_body),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "expected 409 PG replay: {replay}");

    // 5. Encrypted provider API key via PgSecretStore + SecretCipher + webhook idempotency.
    let (st, prov) = send_json(
        &api,
        Method::POST,
        "/admin/api/v1/providers",
        Some(&sa_tok),
        Some(json!({
            "provider_id": "cube-pg",
            "kind": "cube_sandbox",
            "display_name": "PG Cube",
            "endpoint_url": "https://cube.internal",
            "api_key": "pg-secret-cube-key-999"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "register provider failed: {prov}");
    assert_eq!(prov["has_credentials"], true);
    let decrypted = state
        .secret_store
        .get_provider_api_key("cube-pg")
        .await
        .unwrap();
    assert_eq!(decrypted.as_deref(), Some("pg-secret-cube-key-999"));

    // 6. Seed real RFC 0001 plugin registry rows + RFC 0002 workspace rows in PG16 and query via D-2 routes!
    let now = now_ms();
    let sha = "a".repeat(64);
    sqlx::query(
        "INSERT INTO plugin_artifacts \
         (project_id, archive_sha256, storage_generation, gc_state, dir_sha256, plugin_id, version, \
          schema_version, runtime_kind, s3_object_key, archive_bytes, created_at_ms) \
         VALUES ('default', $1, 1, 'active', $2, 'agistack.cloud-sandbox', '0.2.0', '2', 'native', \
                 'plugins/v1/projects/default/artifacts/a.g1.agipkg', 4096, $3) \
         ON CONFLICT DO NOTHING",
    )
    .bind(&sha)
    .bind("b".repeat(64))
    .bind(now)
    .execute(&pool)
    .await
    .expect("insert plugin_artifacts");

    sqlx::query(
        "INSERT INTO plugin_cluster_head (project_id, profile_name, desired_revision, bootstrap_status, updated_at_ms) \
         VALUES ('default', 'cloud', 3, 'completed', $1) \
         ON CONFLICT (project_id, profile_name) DO UPDATE SET desired_revision = 3",
    )
    .bind(now)
    .execute(&pool)
    .await
    .expect("insert plugin_cluster_head");

    sqlx::query(
        "INSERT INTO plugin_desired_packages \
         (project_id, profile_name, plugin_id, installation_id, parallel_revision, current_archive_sha256, \
          current_dir_sha256, current_version, source, updated_at_ms) \
         VALUES ('default', 'cloud', 'agistack.cloud-sandbox', 'inst-pg-1', 1, $1, $2, '0.2.0', 'market', $3) \
         ON CONFLICT DO NOTHING",
    )
    .bind(&sha)
    .bind("b".repeat(64))
    .bind(now)
    .execute(&pool)
    .await
    .expect("insert plugin_desired_packages");

    sqlx::query(
        "INSERT INTO plugin_replica_state \
         (project_id, profile_name, replica_id, boot_id, host_version, applied_revision, sync_phase, \
          last_sync_ms, heartbeat_at_ms, lease_expires_at_ms) \
         VALUES ('default', 'cloud', 'host-pod-0', 'boot-1', '0.2.0', 3, 'synced', $1, $1, $2) \
         ON CONFLICT DO NOTHING",
    )
    .bind(now)
    .bind(now + 60_000)
    .execute(&pool)
    .await
    .expect("insert plugin_replica_state");

    let (st, plugins_ov) = send_json(
        &api,
        Method::GET,
        "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/plugins",
        Some(&sa_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "pg plugins failed: {plugins_ov}");
    assert_eq!(plugins_ov["sync_status"], "synced");
    assert_eq!(plugins_ov["desired_revision"], 3);
    assert_eq!(plugins_ov["synced_replicas"], 1);
    assert_eq!(plugins_ov["packages"].as_array().unwrap().len(), 1);

    // RFC 0002 workspace + lease + GC queue rows.
    sqlx::query(
        "INSERT INTO agent_workspaces \
         (tenant_id, project_id, workspace_id, owner_user_id, name, visibility, provider_id, \
          persistence_mode, cube_volume_id, lifecycle_state, persistence_status, created_at_ms, updated_at_ms) \
         VALUES ($1, 'default', 'ws-pg-1', 'u-pg', 'PG Workspace', 'private', 'cubesandbox', \
                 'durable_volume', 'ws-pg1234-vol5678', 'reconciling', 'interrupted', $2, $2) \
         ON CONFLICT DO NOTHING",
    )
    .bind(FIXTURE_TENANT_ALPHA)
    .bind(now)
    .execute(&pool)
    .await
    .expect("insert agent_workspaces");

    sqlx::query(
        "INSERT INTO workspace_volume_gc_queue \
         (tenant_id, project_id, workspace_id, cube_volume_id, reason, enqueued_at_ms) \
         VALUES ($1, 'default', 'ws-pg-1', 'ws-pg1234-vol5678', 'user_delete', $2) \
         ON CONFLICT DO NOTHING",
    )
    .bind(FIXTURE_TENANT_ALPHA)
    .bind(now)
    .execute(&pool)
    .await
    .expect("insert workspace_volume_gc_queue");

    let (st, ws_ov) = send_json(
        &api,
        Method::GET,
        "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/workspaces",
        Some(&sa_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "pg workspaces failed: {ws_ov}");
    assert_eq!(ws_ov["total_workspaces"], 1);
    assert_eq!(ws_ov["reconciling_count"], 1);
    assert_eq!(ws_ov["pending_gc_count"], 1);

    let (st, ws_cross) = send_json(
        &api,
        Method::GET,
        &format!(
            "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/workspaces?tenant_id={FIXTURE_TENANT_BETA}"
        ),
        Some(&sa_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ws_cross["total_workspaces"], 0);

    // 7. Verify legacy bootstrap superadmin (no platform_role_bindings row) works against real PG16.
    let legacy = state
        .auth_store
        .create_user(
            "pg-legacy-sa@agistack.local",
            "PG Legacy SA",
            FIXTURE_DEFAULT_PASSWORD,
            FIXTURE_TENANT_ALPHA,
            "superadmin",
        )
        .await
        .expect("create PG legacy superadmin");
    assert!(state
        .auth_store
        .get_platform_role(&legacy.id)
        .await
        .unwrap()
        .is_none());
    let (st, legacy_login) = send_json(
        &api,
        Method::POST,
        "/admin/api/v1/auth/login",
        None,
        Some(json!({
            "email": "pg-legacy-sa@agistack.local",
            "password": FIXTURE_DEFAULT_PASSWORD
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "legacy login failed: {legacy_login}");
    let legacy_tok = legacy_login["access_token"].as_str().unwrap();
    let (st, legacy_me) = send_json(
        &api,
        Method::GET,
        "/admin/api/v1/auth/me",
        Some(legacy_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "legacy /auth/me failed: {legacy_me}");
    assert_eq!(legacy_me["platform_role"], "platform_superadmin");

    // 8. Unconfigured webhook secret fails closed with 503 on real PG16.
    let (st, _) = send_json(
        &api,
        Method::POST,
        "/admin/api/v1/webhooks/cubesandbox",
        None,
        Some(json!({
            "delivery_id": "pg-unauth-1",
            "event_type": "sandbox.terminated",
            "external_resource_id": "sb-1"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);

    // 9. Verify durable PG audit events persisted with zero secret leakage.
    let (st, audit) = send_json(
        &api,
        Method::GET,
        "/admin/api/v1/audit?limit=100",
        Some(&sa_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(audit["total"].as_u64().unwrap() >= 5);
    assert!(!audit.to_string().contains("pg-secret-cube-key-999"));
}
