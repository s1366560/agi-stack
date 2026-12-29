//! Offline API tests for Cloud multi-replica plugin sync (RFC 0001 Phase 3):
//! - Strict Fail-Closed U3 cold-start `GET /ready == 503` before `boot_synced`, flipping to `200`.
//! - Prometheus `GET /metrics` exposing `agistack_plugin_sync_degraded`,
//!   `agistack_plugin_sync_lag_revisions`, and `agistack_plugin_sync_catchup_total`.
//! - Single-flight bounded data-plane catch-up returning `503 PLUGIN_SYNCING` + `Retry-After: 2`
//!   when lagging/timed-out/degraded, and `200` after convergence.
//! - [C1] Authentication & governance enforced BEFORE data-plane catch-up on HTTP & WS misses,
//!   reusing `ResolvedPrincipal` without double-consuming one-time WS `?ticket=`.
//! - [C2] `DeclarativeOnly` rejecting ALL mutating plugin endpoints with
//!   `403 PLUGIN_MANAGEMENT_DECLARATIVE_ONLY` while allowing reads.
//! - [I6] Post-auth `ActivationResolution::Stale` triggering cluster catch-up (`200` / `503` / `409`).
//! - `Idempotency-Key` header deduplication and `409` active-plugin task conflict.

#[path = "plugin_cluster_api_auth_tests.rs"]
mod auth_tests;
#[path = "plugin_cluster_sync_dto_tests.rs"]
mod cluster_sync_dto_tests;
#[path = "plugin_cluster_api_test_mocks.rs"]
mod mocks;

use std::sync::Arc;
use std::time::Duration;

use agistack_plugins::agipkg;
use agistack_plugins::cluster_backend::*;
use agistack_plugins::PluginManager;
use agistack_runtime::HostKernel;
use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message as WsMsg;
use tower::ServiceExt;

use crate::build_router;
use crate::metrics::build_metrics_router;
use crate::state::ApiState;
use crate::tests::NoopWasmJsExecutor;

use mocks::{
    build_pkg, setup_identity_and_superadmin, ApiMockBlobs, ApiMockState, DynEchoFactory,
    NoopBroker, SeedPackage,
};

#[tokio::test]
async fn ready_metrics_503_syncing_declarative_only_and_idempotency_key_end_to_end() {
    let root = std::env::temp_dir().join(format!("agistack-api-cluster-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let key_path = root.join("pub.key");
    let key_id = agipkg::keygen(&key_path).unwrap();
    let pub_b64 = std::fs::read_to_string(root.join("pub.pub")).unwrap();
    let (bytes, sha, dir_sha, manifest) =
        build_pkg(&root, "test.ui", "1.0.0", "console.log('v1');", &key_path);

    let cluster_state = ApiMockState::new();
    cluster_state.seed_package(SeedPackage {
        key_id: &key_id,
        pub_b64: &pub_b64,
        pkg_id: "test.ui",
        version: "1.0.0",
        archive_sha: &sha,
        dir_sha: &dir_sha,
        manifest: &manifest,
        archive_bytes: bytes.len(),
    });
    let blobs = Arc::new(ApiMockBlobs::default());
    blobs.put_once_expected(&sha, 1, bytes).await.unwrap();

    let kernel = HostKernel::new("api-cluster-test");
    let pm = PluginManager::new(
        "cloud",
        &root.join("pod"),
        kernel.clone(),
        Arc::new(NoopWasmJsExecutor),
    );
    pm.attach_cluster_backend(ClusterPluginBackend {
        state: cluster_state,
        blobs: blobs.clone(),
        broker: Arc::new(NoopBroker),
        project_id: "proj-api".into(),
        replica_id: "pod-1".into(),
        boot_id: "boot-1".into(),
        s3_key_prefix: None,
        config: ClusterSyncConfig {
            data_plane_catchup_timeout: Duration::from_millis(200),
            ..Default::default()
        },
        on_network_policy_hint: None,
    });

    let (identity, jwt_secret, sa_token, _) = setup_identity_and_superadmin();
    let mut state =
        ApiState::new("cloud", kernel, pm.clone(), identity).with_jwt_secret(jwt_secret);
    state.require_auth = false;
    let app = build_router(state.clone(), None);
    let metrics_app = build_metrics_router(state.clone());

    // 1. Cold-start strict Fail-Closed U3: `/ready` MUST return 503 before `boot_synced == true`!
    let r0 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r0.status(), StatusCode::SERVICE_UNAVAILABLE);
    let r0_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(r0.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(r0_json["ready"], false);
    assert_eq!(r0_json["plugins"], "bootstrapping");

    // 2. Data-plane asset miss when blob fetch exceeds bounded catch-up -> 503 PLUGIN_SYNCING + Retry-After: 2!
    *blobs.delay_ms.lock().unwrap() = 320;
    let miss_503 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/plugins/test.ui/assets/ui/app.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(miss_503.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(miss_503.headers().get(header::RETRY_AFTER).unwrap(), "2");
    let miss_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(miss_503.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(miss_json["code"], "PLUGIN_SYNCING");

    // Wait for in-flight leader to finish, clear delay, and hit asset again -> 200 OK!
    tokio::time::sleep(Duration::from_millis(380)).await;
    *blobs.delay_ms.lock().unwrap() = 0;
    let hit_200 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/plugins/test.ui/assets/ui/app.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hit_200.status(), StatusCode::OK);
    let asset_body = axum::body::to_bytes(hit_200.into_body(), 64 * 1024)
        .await
        .unwrap();
    assert_eq!(asset_body.as_ref(), b"console.log('v1');");

    // 3. After convergence, `/ready` flips to 200 OK and `/metrics` renders all 3 sync metrics!
    let r1 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);

    let m = metrics_app
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(m.status(), StatusCode::OK);
    let m_text = String::from_utf8(
        axum::body::to_bytes(m.into_body(), 256 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(m_text.contains("agistack_plugin_sync_degraded 0"));
    assert!(m_text.contains("agistack_plugin_sync_lag_revisions 0"));
    assert!(m_text.contains("agistack_plugin_sync_catchup_total 1"));

    // 4. `Idempotency-Key` deduplication and `409` active plugin conflict on `/api/v1/plugins/install`.
    let auth_header = format!("Bearer {sa_token}");
    let make_install = |idem: Option<&str>| {
        let mut b = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/plugins/install")
            .header(header::AUTHORIZATION, &auth_header)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(k) = idem {
            b = b.header("Idempotency-Key", k);
        }
        b.body(Body::from(json!({"spec": "demo.new@1.0.0"}).to_string()))
            .unwrap()
    };
    let i1 = app
        .clone()
        .oneshot(make_install(Some("key-abc")))
        .await
        .unwrap();
    assert_eq!(i1.status(), StatusCode::OK);
    let t1: Value = serde_json::from_slice(
        &axum::body::to_bytes(i1.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let i2 = app
        .clone()
        .oneshot(make_install(Some("key-abc")))
        .await
        .unwrap();
    assert_eq!(i2.status(), StatusCode::OK);
    let t2: Value = serde_json::from_slice(
        &axum::body::to_bytes(i2.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(t1["id"], t2["id"]);

    let i3 = app.clone().oneshot(make_install(None)).await.unwrap();
    assert_eq!(i3.status(), StatusCode::CONFLICT);

    // 5. [C2] `DeclarativeOnly` rejects ALL mutating plugin endpoints with
    //    403 PLUGIN_MANAGEMENT_DECLARATIVE_ONLY while allowing reads.
    pm.set_management_mode(PluginManagementMode::DeclarativeOnly);
    let read_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/plugins")
                .header(header::AUTHORIZATION, &auth_header)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(read_ok.status(), StatusCode::OK);

    let mutating_cases: Vec<(Method, &str, Option<Value>)> = vec![
        (
            Method::POST,
            "/api/v1/plugins/install",
            Some(json!({"spec": "demo.other@1.0.0"})),
        ),
        (
            Method::POST,
            "/api/v1/plugins/install/batch",
            Some(json!({"specs": ["demo.a@1.0.0"], "plan_sha256": "0".repeat(64)})),
        ),
        (
            Method::POST,
            "/api/v1/plugins/updates/apply",
            Some(json!({"plugin_ids": []})),
        ),
        (
            Method::POST,
            "/api/v1/plugins/updates/apply",
            Some(json!({"reviewed_updates": []})),
        ),
        (Method::POST, "/api/v1/plugins/bootstrap/retry", None),
        (Method::DELETE, "/api/v1/plugins/logs", None),
        (
            Method::POST,
            "/api/v1/plugins/test.ui/update",
            Some(json!({})),
        ),
        (
            Method::POST,
            "/api/v1/plugins/test.ui/rollback/1",
            Some(json!({})),
        ),
        (Method::DELETE, "/api/v1/plugins/test.ui", None),
        (Method::POST, "/api/v1/plugins/tasks/task-1/cancel", None),
        (
            Method::POST,
            "/api/v1/plugins/publishers",
            Some(json!({"public_key_ed25519": "AAAA", "label": "x"})),
        ),
        (Method::DELETE, "/api/v1/plugins/publishers/key-1", None),
        (
            Method::PUT,
            "/api/v1/plugins/market/indexes",
            Some(json!([])),
        ),
        (
            Method::POST,
            "/api/v1/plugins/exemptions",
            Some(
                json!({"plugin_id": "test.ui", "allowed_version": "1.0.0", "accept_risk": true, "reason": "r"}),
            ),
        ),
        (Method::DELETE, "/api/v1/plugins/exemptions/test.ui", None),
        (
            Method::POST,
            "/api/v1/plugins/batch/toggle",
            Some(
                json!({"changes": [{"row_id": "test.ui", "enabled": false}], "expected_patch_revision": 1}),
            ),
        ),
        (
            Method::POST,
            "/api/v1/plugins/batch/patch",
            Some(json!({"changes": [], "expected_patch_revision": 1})),
        ),
        (
            Method::POST,
            "/api/v1/plugins/rows",
            Some(
                json!({"plugin_id": "test.ui", "row_id": "test.ui-2", "expected_patch_revision": 1}),
            ),
        ),
        (
            Method::DELETE,
            "/api/v1/plugins/rows/test.ui-2?expected_patch_revision=1",
            None,
        ),
        (
            Method::POST,
            "/api/v1/plugins/test.ui/toggle",
            Some(json!({"enabled": false})),
        ),
        (
            Method::PUT,
            "/api/v1/plugins/test.ui/config",
            Some(json!({"config": {}})),
        ),
        (
            Method::PATCH,
            "/api/v1/plugins/test.ui/config",
            Some(json!({"expected_revision": 1, "changes": {}})),
        ),
        (
            Method::PUT,
            "/api/v1/plugins/test.ui/permissions",
            Some(json!({"granted_permissions": []})),
        ),
    ];

    for (method, path, body_opt) in mutating_cases {
        let mut req = Request::builder()
            .method(method.clone())
            .uri(path)
            .header(header::AUTHORIZATION, &auth_header);
        let body = if let Some(v) = body_opt {
            req = req.header(header::CONTENT_TYPE, "application/json");
            Body::from(v.to_string())
        } else {
            Body::empty()
        };
        let resp = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
        let status = resp.status();
        let body_bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let json_body: Value = serde_json::from_slice(&body_bytes).unwrap_or(json!({}));
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "DeclarativeOnly must return 403 for {method} {path}, got {status} body={json_body}"
        );
        assert_eq!(
            json_body["code"], "PLUGIN_MANAGEMENT_DECLARATIVE_ONLY",
            "wrong error code for {method} {path}: {json_body}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn c1_auth_runs_before_catchup_and_single_ws_ticket_converges_without_double_consume() {
    let root = std::env::temp_dir().join(format!("agistack-api-c1-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();

    let cluster_state = ApiMockState::new();
    {
        let mut g = cluster_state.inner.lock().unwrap();
        g.rows.insert(
            "dyn.echo".into(),
            ClusterDesiredRowRecord {
                row_id: "dyn.echo".into(),
                plugin_id: "dyn.echo".into(),
                instance_key: None,
                source: ClusterRowSource::Native,
                enabled: true,
                config_json: json!({}),
                config_revision: 1,
                granted_permissions_json: None,
                updated_at_ms: 1_000,
            },
        );
        g.head.desired_revision = 1;
    }

    let kernel = HostKernel::new("api-c1-test");
    let pm = PluginManager::new(
        "cloud",
        &root.join("pod-http"),
        kernel.clone(),
        Arc::new(NoopWasmJsExecutor),
    );
    pm.register_native_plugin(Arc::new(DynEchoFactory));
    pm.attach_cluster_backend(ClusterPluginBackend {
        state: cluster_state.clone(),
        blobs: Arc::new(ApiMockBlobs::default()),
        broker: Arc::new(NoopBroker),
        project_id: "proj-api".into(),
        replica_id: "pod-http".into(),
        boot_id: "boot-http".into(),
        s3_key_prefix: None,
        config: ClusterSyncConfig::default(),
        on_network_policy_hint: None,
    });

    let (identity, jwt_secret, sa_token, principal) = setup_identity_and_superadmin();
    let state = ApiState::new("cloud", kernel, pm.clone(), identity.clone())
        .with_jwt_secret(jwt_secret.clone())
        .with_require_auth(true);
    let app = build_router(state.clone(), None);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app_for_srv = app.clone();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app_for_srv).await;
    });

    // 1. Unauthenticated HTTP route miss -> 401 with ZERO catch-ups and ZERO `get_head()` DB calls!
    let unauth_http = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/p/dyn.echo/ping")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth_http.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(pm.cluster_readiness().unwrap().catchup_total, 0);
    assert_eq!(cluster_state.get_head_call_count(), 0);

    // 2. Unauthenticated WS route miss -> 401 with ZERO catch-ups and ZERO `get_head()` DB calls!
    let unauth_ws =
        tokio_tungstenite::connect_async(format!("ws://{addr}/api/v1/p/dyn.echo/ws/stream")).await;
    match unauth_ws {
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }
        other => panic!("expected 401 on unauthenticated WS route miss, got {other:?}"),
    }
    assert_eq!(pm.cluster_readiness().unwrap().catchup_total, 0);
    assert_eq!(cluster_state.get_head_call_count(), 0);

    // 3. Authenticated WS route miss with ONE-TIME `?ticket=` -> triggers catch-up, converges,
    //    reuses resolved principal (no double ticket consume!), upgrades WS, and echoes frame!
    let (ticket, _) = state.ws_tickets.issue(principal).unwrap();
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/api/v1/p/dyn.echo/ws/stream?ticket={ticket}"
    ))
    .await
    .expect("authenticated single-ticket WS miss must converge and upgrade");
    ws.send(WsMsg::Text("hello".into())).await.unwrap();
    let reply = ws.next().await.unwrap().unwrap();
    assert_eq!(reply, WsMsg::Text("echo:hello".into()));
    assert_eq!(pm.cluster_readiness().unwrap().catchup_total, 1);
    assert!(cluster_state.get_head_call_count() >= 1);

    // 4. Fresh lagging pod for authenticated HTTP route miss -> converges and returns 200 OK!
    let kernel2 = HostKernel::new("api-c1-http2");
    let pm2 = PluginManager::new(
        "cloud",
        &root.join("pod-http2"),
        kernel2.clone(),
        Arc::new(NoopWasmJsExecutor),
    );
    pm2.register_native_plugin(Arc::new(DynEchoFactory));
    pm2.attach_cluster_backend(ClusterPluginBackend {
        state: cluster_state.clone(),
        blobs: Arc::new(ApiMockBlobs::default()),
        broker: Arc::new(NoopBroker),
        project_id: "proj-api".into(),
        replica_id: "pod-http2".into(),
        boot_id: "boot-http2".into(),
        s3_key_prefix: None,
        config: ClusterSyncConfig::default(),
        on_network_policy_hint: None,
    });
    let state2 = ApiState::new("cloud", kernel2, pm2.clone(), identity.clone())
        .with_jwt_secret(jwt_secret.clone())
        .with_require_auth(true);
    let app2 = build_router(state2, None);
    let auth_http = app2
        .oneshot(
            Request::builder()
                .uri("/api/v1/p/dyn.echo/ping")
                .header(header::AUTHORIZATION, format!("Bearer {sa_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(auth_http.status(), StatusCode::OK);
    assert_eq!(pm2.cluster_readiness().unwrap().catchup_total, 1);

    // 5. Authenticated miss on degraded pod -> 503 PLUGIN_SYNCING (`Retry-After: 2`).
    let degraded_state = ApiMockState::new();
    let key_path = root.join("deg.key");
    let key_id = agipkg::keygen(&key_path).unwrap();
    let pub_b64 = std::fs::read_to_string(root.join("deg.pub")).unwrap();
    let (bytes, sha, dir_sha, manifest) =
        build_pkg(&root, "test.missing", "1.0.0", "export {};", &key_path);
    degraded_state.seed_package(SeedPackage {
        key_id: &key_id,
        pub_b64: &pub_b64,
        pkg_id: "test.missing",
        version: "1.0.0",
        archive_sha: &sha,
        dir_sha: &dir_sha,
        manifest: &manifest,
        archive_bytes: bytes.len(),
    });
    let kernel3 = HostKernel::new("api-c1-deg");
    let pm3 = PluginManager::new(
        "cloud",
        &root.join("pod-deg"),
        kernel3.clone(),
        Arc::new(NoopWasmJsExecutor),
    );
    pm3.attach_cluster_backend(ClusterPluginBackend {
        state: degraded_state,
        blobs: Arc::new(ApiMockBlobs::default()), // missing blob -> Degraded!
        broker: Arc::new(NoopBroker),
        project_id: "proj-api".into(),
        replica_id: "pod-deg".into(),
        boot_id: "boot-deg".into(),
        s3_key_prefix: None,
        config: ClusterSyncConfig::default(),
        on_network_policy_hint: None,
    });
    let state3 = ApiState::new("cloud", kernel3, pm3, identity)
        .with_jwt_secret(jwt_secret)
        .with_require_auth(true);
    let app3 = build_router(state3, None);
    let deg_resp = app3
        .oneshot(
            Request::builder()
                .uri("/api/v1/p/test.missing/ping")
                .header(header::AUTHORIZATION, format!("Bearer {sa_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(deg_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(deg_resp.headers().get(header::RETRY_AFTER).unwrap(), "2");
    let deg_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(deg_resp.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(deg_json["code"], "PLUGIN_SYNCING");

    srv.abort();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn i6_stale_generation_triggers_cluster_catchup_and_dispatches_or_returns_503_or_409() {
    let root = std::env::temp_dir().join(format!("agistack-api-i6-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();

    let cluster_state = ApiMockState::new();
    {
        let mut g = cluster_state.inner.lock().unwrap();
        g.rows.insert(
            "dyn.echo".into(),
            ClusterDesiredRowRecord {
                row_id: "dyn.echo".into(),
                plugin_id: "dyn.echo".into(),
                instance_key: None,
                source: ClusterRowSource::Native,
                enabled: true,
                config_json: json!({}),
                config_revision: 1,
                granted_permissions_json: None,
                updated_at_ms: 1_000,
            },
        );
        g.head.desired_revision = 1;
    }

    let kernel = HostKernel::new("api-i6-test");
    let pm = PluginManager::new(
        "cloud",
        &root.join("pod-i6"),
        kernel.clone(),
        Arc::new(NoopWasmJsExecutor),
    );
    pm.register_native_plugin(Arc::new(DynEchoFactory));
    pm.attach_cluster_backend(ClusterPluginBackend {
        state: cluster_state.clone(),
        blobs: Arc::new(ApiMockBlobs::default()),
        broker: Arc::new(NoopBroker),
        project_id: "proj-api".into(),
        replica_id: "pod-i6".into(),
        boot_id: "boot-i6".into(),
        s3_key_prefix: None,
        config: ClusterSyncConfig::default(),
        on_network_policy_hint: None,
    });
    pm.reconcile_from_cluster_once().await.unwrap();

    let (identity, jwt_secret, sa_token, _) = setup_identity_and_superadmin();
    let state = ApiState::new("cloud", kernel, pm.clone(), identity)
        .with_jwt_secret(jwt_secret)
        .with_require_auth(true);
    let app = build_router(state.clone(), None);

    let gen1 = crate::plugin_events::generation(&state, "dyn.echo").unwrap();
    let (prefix, seq_str) = gen1.rsplit_once('-').unwrap();
    let next_seq = seq_str.parse::<u64>().unwrap() + 1;
    let gen2 = format!("{prefix}-{next_seq}");

    // Advance cluster desired state to grant the optional permission (forces fiber reload -> gen2!).
    {
        let mut g = cluster_state.inner.lock().unwrap();
        let row = g.rows.get_mut("dyn.echo").unwrap();
        row.granted_permissions_json = Some(json!([
            "route:register:/ping",
            "route:register:/stream",
            "event:publish:dyn.opt"
        ]));
        g.head.desired_revision = 2;
    }

    // Request carrying gen2 hits lagging replica on gen1 -> Stale triggers catch-up -> converges to gen2 -> 200 OK!
    let converged = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/p/dyn.echo/ping")
                .header(header::AUTHORIZATION, format!("Bearer {sa_token}"))
                .header("x-agistack-plugin-generation", &gen2)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(converged.status(), StatusCode::OK);
    assert_eq!(pm.cluster_readiness().unwrap().catchup_total, 1);

    // Now replica is already current at rev 2; bogus stale generation must return 409 CONFLICT!
    let conflict = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/p/dyn.echo/ping")
                .header(header::AUTHORIZATION, format!("Bearer {sa_token}"))
                .header("x-agistack-plugin-generation", "bogus-gen-999")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(conflict.status(), StatusCode::CONFLICT);

    // Seed an unreachable package at rev 3 so catch-up degrades -> stale generation returns 503 PLUGIN_SYNCING!
    let key_path = root.join("i6.key");
    let key_id = agipkg::keygen(&key_path).unwrap();
    let pub_b64 = std::fs::read_to_string(root.join("i6.pub")).unwrap();
    let (bytes, sha, dir_sha, manifest) =
        build_pkg(&root, "test.broken", "1.0.0", "export {};", &key_path);
    cluster_state.seed_package(SeedPackage {
        key_id: &key_id,
        pub_b64: &pub_b64,
        pkg_id: "test.broken",
        version: "1.0.0",
        archive_sha: &sha,
        dir_sha: &dir_sha,
        manifest: &manifest,
        archive_bytes: bytes.len(),
    });
    let syncing = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/p/dyn.echo/ping")
                .header(header::AUTHORIZATION, format!("Bearer {sa_token}"))
                .header("x-agistack-plugin-generation", "future-gen-999")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(syncing.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(syncing.headers().get(header::RETRY_AFTER).unwrap(), "2");
    let syncing_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(syncing.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(syncing_json["code"], "PLUGIN_SYNCING");

    let _ = std::fs::remove_dir_all(&root);
}
