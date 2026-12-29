//! Regression tests for Re-Review R1-C1:
//! When a v1 `Public` HTTP or WS route (`permission: None`) upgrades in v2 to
//! `RouteAuthMode::Required` (`permission: None`), an unauthenticated caller sending v2's
//! generation header/query (or a bogus generation header) during stale-generation catch-up
//! MUST receive `401 UNAUTHORIZED` (never `200` or WS `101` upgrade).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use agistack_plugins::cluster_backend::*;
use agistack_plugins::PluginManager;
use agistack_runtime::HostKernel;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use futures::StreamExt;
use serde_json::json;
use tokio_tungstenite::tungstenite::Message as WsMsg;
use tower::ServiceExt;

use super::mocks::{
    setup_identity_and_superadmin, ApiMockBlobs, ApiMockState, NoopBroker, PublicToRequiredFactory,
};
use crate::build_router;
use crate::state::ApiState;
use crate::tests::NoopWasmJsExecutor;

async fn setup_public_to_required_pod(
    tag: &str,
    root: &std::path::Path,
) -> (
    ApiState,
    Arc<ApiMockState>,
    Arc<AtomicBool>,
    String,
    agistack_runtime::PrincipalContext,
    String,
    String,
) {
    let require_auth_now = Arc::new(AtomicBool::new(false));
    let cluster_state = ApiMockState::new();
    {
        let mut g = cluster_state.inner.lock().unwrap();
        g.rows.insert(
            "pub.upgrade".into(),
            ClusterDesiredRowRecord {
                row_id: "pub.upgrade".into(),
                plugin_id: "pub.upgrade".into(),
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

    let kernel = HostKernel::new(tag);
    let pm = PluginManager::new(
        "cloud",
        &root.join(tag),
        kernel.clone(),
        Arc::new(NoopWasmJsExecutor),
    );
    pm.register_native_plugin(Arc::new(PublicToRequiredFactory {
        require_auth_now: Arc::clone(&require_auth_now),
    }));
    pm.attach_cluster_backend(ClusterPluginBackend {
        state: cluster_state.clone(),
        blobs: Arc::new(ApiMockBlobs::default()),
        broker: Arc::new(NoopBroker),
        project_id: "proj-api".into(),
        replica_id: tag.into(),
        boot_id: format!("boot-{tag}"),
        s3_key_prefix: None,
        config: ClusterSyncConfig::default(),
        on_network_policy_hint: None,
    });
    pm.reconcile_from_cluster_once().await.unwrap();

    let (identity, jwt_secret, sa_token, principal) = setup_identity_and_superadmin();
    let state = ApiState::new("cloud", kernel, pm, identity)
        .with_jwt_secret(jwt_secret)
        .with_require_auth(true);

    let gen1 = crate::plugin_events::generation(&state, "pub.upgrade").unwrap();
    let (prefix, seq_str) = gen1.rsplit_once('-').unwrap();
    let gen2 = format!("{prefix}-{}", seq_str.parse::<u64>().unwrap() + 1);
    (
        state,
        cluster_state,
        require_auth_now,
        sa_token,
        principal,
        gen1,
        gen2,
    )
}

fn trigger_v2_upgrade(cluster_state: &ApiMockState, require_auth_now: &AtomicBool) {
    require_auth_now.store(true, Ordering::SeqCst);
    let mut g = cluster_state.inner.lock().unwrap();
    let row = g.rows.get_mut("pub.upgrade").unwrap();
    // Grant optional permission so reconcile unloads v1 (`Public`) and mounts v2 (`Required`).
    row.granted_permissions_json = Some(json!(["route:register:/open", "event:publish:pub.opt"]));
    g.head.desired_revision = 2;
}

#[tokio::test]
async fn r1_c1_http_and_ws_public_to_required_upgrade_rejects_unauthenticated_stale_catchup_with_401(
) {
    let root = std::env::temp_dir().join(format!("agistack-api-r1c1-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();

    // --- 1. HTTP: v1 Public -> v2 Required (`permission: None`), unauth with gen2 MUST return 401! ---
    let (state_http, cluster_http, flag_http, sa_token, _, gen1_http, gen2_http) =
        setup_public_to_required_pod("pod-r1c1-http", &root).await;
    let app_http = build_router(state_http.clone(), None);

    // Sanity check: on v1 (`Public`), unauthenticated caller with gen1 succeeds (`200 OK`).
    let v1_ok = app_http
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/p/pub.upgrade/open")
                .header("x-agistack-plugin-generation", &gen1_http)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(v1_ok.status(), StatusCode::OK);

    // Upgrade cluster desired state to v2 (`RouteAuthMode::Required`, `permission: None`) while
    // this replica is STILL on v1 (`Public`).
    trigger_v2_upgrade(&cluster_http, &flag_http);

    // Unauthenticated caller sends v2's generation header -> stale catch-up converges to v2,
    // re-verifies `RouteAuthMode::Required`, and MUST reject with `401 UNAUTHORIZED` (never 200!).
    let v2_unauth = app_http
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/p/pub.upgrade/open")
                .header("x-agistack-plugin-generation", &gen2_http)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        v2_unauth.status(),
        StatusCode::UNAUTHORIZED,
        "unauthenticated stale catch-up onto an upgraded Required HTTP route must return 401"
    );

    // Authenticated caller with gen2 succeeds (`200 OK`).
    let v2_auth = app_http
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/p/pub.upgrade/open")
                .header(header::AUTHORIZATION, format!("Bearer {sa_token}"))
                .header("x-agistack-plugin-generation", &gen2_http)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(v2_auth.status(), StatusCode::OK);

    // --- 2. HTTP with bogus generation header on lagging v1 Public -> v2 Required also gets 401! ---
    let (state_bogus, cluster_bogus, flag_bogus, _, _, _, _) =
        setup_public_to_required_pod("pod-r1c1-bogus", &root).await;
    let app_bogus = build_router(state_bogus, None);
    trigger_v2_upgrade(&cluster_bogus, &flag_bogus);
    let bogus_resp = app_bogus
        .oneshot(
            Request::builder()
                .uri("/api/v1/p/pub.upgrade/open")
                .header("x-agistack-plugin-generation", "bogus-gen-header")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bogus_resp.status(), StatusCode::UNAUTHORIZED);

    // --- 3. WS: v1 Public -> v2 Required (`permission: None`), unauth with gen2 MUST return 401! ---
    let (state_ws, cluster_ws, flag_ws, _, principal_ws, gen1_ws, gen2_ws) =
        setup_public_to_required_pod("pod-r1c1-ws", &root).await;
    let app_ws = build_router(state_ws.clone(), None);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app_ws).await;
    });

    // Sanity check: on v1 (`Public`), unauthenticated WS with gen1 upgrades cleanly.
    let (mut ws_v1, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/api/v1/p/pub.upgrade/ws/open?__agistack_generation={gen1_ws}"
    ))
    .await
    .expect("v1 Public WS route must allow anonymous caller");
    let frame = ws_v1.next().await.unwrap().unwrap();
    assert_eq!(frame, WsMsg::Text("ws-open-ok".into()));

    // Upgrade cluster desired state to v2 (`RouteAuthMode::Required`) while replica is on v1.
    trigger_v2_upgrade(&cluster_ws, &flag_ws);

    // Unauthenticated WS caller sends v2's generation query -> stale catch-up converges to v2,
    // re-verifies `RouteAuthMode::Required`, and MUST reject with `401 UNAUTHORIZED` (never 101!).
    let unauth_ws_v2 = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/api/v1/p/pub.upgrade/ws/open?__agistack_generation={gen2_ws}"
    ))
    .await;
    match unauth_ws_v2 {
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
            assert_eq!(
                resp.status(),
                StatusCode::UNAUTHORIZED,
                "unauthenticated stale catch-up onto an upgraded Required WS route must return 401"
            );
        }
        other => panic!("expected 401 Unauthorized for upgraded Required WS route, got {other:?}"),
    }

    // Authenticated WS caller with one-time ticket and gen2 upgrades cleanly.
    let (ticket, _) = state_ws.ws_tickets.issue(principal_ws).unwrap();
    let (mut ws_v2_ok, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/api/v1/p/pub.upgrade/ws/open?ticket={ticket}&__agistack_generation={gen2_ws}"
    ))
    .await
    .expect("authenticated WS caller with gen2 must succeed after upgrade");
    let frame2 = ws_v2_ok.next().await.unwrap().unwrap();
    assert_eq!(frame2, WsMsg::Text("ws-open-ok".into()));

    srv.abort();
    let _ = std::fs::remove_dir_all(&root);
}
