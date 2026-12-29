//! PR-1A RED/GREEN tests covering P0-S2 live enforcement across:
//! - `client_assets` (`/plugins/{id}/modules/...`, `/plugins/combo.mjs`),
//! - `client_leases` (`/plugins/{id}/leases/...`, `/plugins/leases/{lease}/combo.mjs`),
//! - `plugin_asset_routes` (`/plugins/{id}/assets/...`),
//! - `/api/v1/ws` `Subscribe` & idle heartbeat push disconnection,
//! - `/api/v1/events/stream` & `/api/v1/p/{id}/events/stream` live termination,
//! - `/api/v1/p/{id}/ws/*` live inbound frame & periodic tick disconnection.

use std::sync::Arc;
use std::time::Duration;

use agistack_contracts::{ClientWireCommand, ServerWireFrame};
use agistack_plugins::PluginManager;
use agistack_runtime::{
    DeclaredPermission, EffectStack, EventEnvelope, HostKernel, PluginFactory, PluginManifestV2,
    PluginRouteSpec, PluginRuntimeKind, RouteAuthMode, RouteResponseMode, RuntimeResult,
    ScopedHostApi, WsFrame, ZeroPrivilegePlugin,
};
use agistack_vault_auth::{TenantRole, TenantUserStore};
use async_trait::async_trait;
use axum::body::Body;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::State;
use axum::http::{header, Request, StatusCode};
use axum::routing::get;
use axum::Router;
use futures::{SinkExt, StreamExt};
use serde_json::json;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as WsMsg;
use tower::ServiceExt;

use crate::governance::governance_pr1a_auth_tests::{json_body, login, MockGovernanceGuard};
use crate::governance::TenantGovernanceGuard;
use crate::tests::NoopWasmJsExecutor;
use crate::ws::handle_socket_with_session_and_ping_interval;
use crate::{build_router, ApiState};

async fn login_token(app: &Router, email: &str, password: &str, tenant: &str) -> String {
    let resp = login(app, email, password, tenant).await;
    assert_eq!(resp.status(), StatusCode::OK);
    json_body(resp).await["token"].as_str().unwrap().to_string()
}

async fn install_ui_plugin(state: &ApiState, dir: &std::path::Path, id: &str) {
    let key = dir.join("ui.key");
    if !key.exists() {
        std::fs::create_dir_all(dir.join("profiles/cloud")).unwrap();
        agistack_plugins::agipkg::keygen(&key).unwrap();
        let public = std::fs::read_to_string(key.with_extension("pub")).unwrap();
        std::fs::write(
            dir.join("profiles/cloud/trusted_publishers.json"),
            json!([public.trim()]).to_string(),
        )
        .unwrap();
    }
    let pkg = dir.join(format!("fixture-{id}"));
    std::fs::create_dir_all(pkg.join("ui")).unwrap();
    std::fs::write(pkg.join("ui/main.mjs"), "export function Panel(){}").unwrap();
    std::fs::write(pkg.join("ui/panel.html"), "<h1>sandbox</h1>").unwrap();
    let spec = json!({
        "schema_version": "2.1",
        "id": id,
        "name": "Test UI",
        "version": "1.0.0",
        "runtime": { "kind": "declarative", "parallel": true },
        "permissions": {
            "required": [
                "ui:client_module",
                "ui:slot:header.actions",
                format!("event:publish:{id}.ping")
            ],
            "declares": [
                {
                    "id": format!("{id}:read"),
                    "description": "Read plugin events",
                    "default_roles": ["owner", "admin", "member"]
                }
            ]
        },
        "events": {
            "publishes": [{ "topic": format!("{id}.ping"), "client_visible": true }]
        },
        "ui": {
            "slots": [{
                "slot": "header.actions",
                "id": "panel",
                "title": "Panel",
                "renderer": "client_module",
                "scope": "root",
                "entry": "ui/main.mjs",
                "export_name": "Panel"
            }]
        },
        "assets": { "ui_dir": "ui" }
    });
    std::fs::write(pkg.join("agistack-plugin.json"), spec.to_string()).unwrap();
    let archive = dir.join(format!("{id}.agipkg"));
    agistack_plugins::agipkg::pack(&pkg, &archive).unwrap();
    agistack_plugins::agipkg::sign(&archive, &key).unwrap();
    let task = state
        .plugin_manager
        .enqueue_install(agistack_plugins::PluginInstallRequest {
            spec: archive.to_string_lossy().into_owned(),
            allow_incompatible: false,
            accept_risk: false,
            risk_reason: None,
        })
        .unwrap();
    let result = state
        .plugin_manager
        .tasks()
        .wait_for(&task.id, 10_000)
        .await
        .unwrap();
    assert_eq!(
        result.status,
        agistack_plugins::PluginTaskStatus::Done,
        "install failed: {:?}",
        result.error
    );
}

#[tokio::test]
async fn suspended_tenant_and_revoked_session_blocked_on_assets_leases_and_plugin_assets() {
    let dir = std::env::temp_dir().join(format!("agistack-pr1a-assets-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("cloud");
    let pm = PluginManager::new("cloud", &dir, kernel.clone(), Arc::new(NoopWasmJsExecutor));
    let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());
    identity.ensure_tenant("acme", "Acme").unwrap();
    identity
        .create_user(
            "u@acme.test",
            "User",
            "Pass1234!",
            "acme",
            TenantRole::Member,
        )
        .unwrap();

    let guard = Arc::new(MockGovernanceGuard::default());
    let state = ApiState::new("cloud", kernel, pm, identity)
        .with_require_auth(true)
        .with_jwt_secret(b"pr1a-assets-secret-key-at-least-32-bytes".to_vec())
        .with_governance_guard(Arc::clone(&guard) as Arc<dyn TenantGovernanceGuard>);
    install_ui_plugin(&state, &dir, "ext.demo").await;
    let app = build_router(state.clone(), None);

    let tok = login_token(&app, "u@acme.test", "Pass1234!", "acme").await;

    // Mint boot-graph module cookie, UI lease cookie, and sandbox asset cookie while active.
    let graph_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/ui/boot-graph")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(graph_resp.status(), StatusCode::OK);
    let module_cookie = graph_resp.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let graph_json = json_body(graph_resp).await;
    let rev = graph_json["plugins"][0]["rev"]
        .as_str()
        .unwrap()
        .to_string();
    let mod_url = format!("/api/v1/plugins/ext.demo/modules/{rev}/ui/main.mjs");
    let combo_url = format!("/api/v1/plugins/combo.mjs?entries=ext.demo@{rev}");

    let asm_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/ui/assembly")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(asm_resp.status(), StatusCode::OK);
    let asm_json = json_body(asm_resp).await;
    let slot_url = asm_json["slots"][0]["module_url"]
        .as_str()
        .unwrap()
        .to_string();

    let lease_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/ui/leases")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "plugin_id": "ext.demo", "scope": "root", "entry": slot_url })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(lease_resp.status(), StatusCode::OK);
    let lease_cookie = lease_resp.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let lease_json = json_body(lease_resp).await;
    let lease_id = lease_json["lease_id"].as_str().unwrap().to_string();
    let lease_mod_url = lease_json["entry"].as_str().unwrap().to_string();
    let lease_combo_url =
        format!("/api/v1/plugins/leases/{lease_id}/combo.mjs?entries=ext.demo@{rev}");

    let ticket_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/plugins/ext.demo/asset-ticket")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ticket_resp.status(), StatusCode::NO_CONTENT);
    let sandbox_cookie = ticket_resp.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let asset_url = "/api/v1/plugins/ext.demo/assets/ui/panel.html".to_string();

    let endpoints = [
        (mod_url.as_str(), module_cookie.as_str()),
        (combo_url.as_str(), module_cookie.as_str()),
        (lease_mod_url.as_str(), lease_cookie.as_str()),
        (lease_combo_url.as_str(), lease_cookie.as_str()),
        (asset_url.as_str(), sandbox_cookie.as_str()),
    ];

    async fn get_status(app: &Router, url: &str, hdr: header::HeaderName, val: &str) -> StatusCode {
        app.clone()
            .oneshot(
                Request::builder()
                    .uri(url)
                    .header(hdr, val)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }
    let bearer = format!("Bearer {tok}");

    // Active tenant + active session -> all 5 succeed with both Bearer and Cookie.
    for (url, cookie) in endpoints {
        assert_eq!(
            get_status(&app, url, header::AUTHORIZATION, &bearer).await,
            StatusCode::OK,
            "bearer {url}"
        );
        assert_eq!(
            get_status(&app, url, header::COOKIE, cookie).await,
            StatusCode::OK,
            "cookie {url}"
        );
    }

    // Suspend tenant -> ALL 5 return 403 tenant_suspended for BOTH Bearer and Cookie.
    guard
        .state
        .write()
        .unwrap()
        .suspended_tenants
        .insert("acme".into());
    for (url, cookie) in endpoints {
        assert_eq!(
            get_status(&app, url, header::AUTHORIZATION, &bearer).await,
            StatusCode::FORBIDDEN,
            "suspended bearer {url}"
        );
        assert_eq!(
            get_status(&app, url, header::COOKIE, cookie).await,
            StatusCode::FORBIDDEN,
            "suspended cookie {url}"
        );
    }

    // Unsuspend tenant, revoke session -> ALL 5 return 401 session_revoked for BOTH Bearer and Cookie.
    guard.state.write().unwrap().suspended_tenants.clear();
    guard.state.write().unwrap().sessions.clear();
    for (url, cookie) in endpoints {
        assert_eq!(
            get_status(&app, url, header::AUTHORIZATION, &bearer).await,
            StatusCode::UNAUTHORIZED,
            "revoked bearer {url}"
        );
        assert_eq!(
            get_status(&app, url, header::COOKIE, cookie).await,
            StatusCode::UNAUTHORIZED,
            "revoked cookie {url}"
        );
    }

    state.kernel.dispose().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn live_main_ws_blocks_subscribe_and_disconnects_idle_socket_on_heartbeat() {
    let dir = std::env::temp_dir().join(format!("agistack-pr1a-ws-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("cloud");
    let pm = PluginManager::new("cloud", &dir, kernel.clone(), Arc::new(NoopWasmJsExecutor));
    let fx = EffectStack::new();
    kernel.permissions().register_declared_permissions(
        "agistack.agent-runtime",
        &[DeclaredPermission {
            id: "agistack.agent-runtime:read".into(),
            description: "Read".into(),
            default_roles: vec!["member".into()],
        }],
        &fx,
    );
    kernel
        .events()
        .handle(
            "agistack.agent-runtime",
            "agent.command.authorize",
            Arc::new(|env| {
                Box::pin(async move {
                    Ok(json!({ "session_id": env.payload["session_id"], "tenant_id": env.tenant_id }))
                })
            }),
            &fx,
        )
        .unwrap();

    let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());
    identity.ensure_tenant("acme", "Acme").unwrap();
    identity
        .create_user(
            "ws@acme.test",
            "WS",
            "Pass1234!",
            "acme",
            TenantRole::Member,
        )
        .unwrap();

    let guard = Arc::new(MockGovernanceGuard::default());
    let state = ApiState::new("cloud", kernel, pm, identity)
        .with_require_auth(true)
        .with_jwt_secret(b"pr1a-ws-secret-key-at-least-32-bytes".to_vec())
        .with_governance_guard(Arc::clone(&guard) as Arc<dyn TenantGovernanceGuard>);

    // 1. Subscribe command rejected with TENANT_SUSPENDED after mid-connection tenant suspension.
    let app = build_router(state.clone(), None);
    let tok1 = login_token(&app, "ws@acme.test", "Pass1234!", "acme").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let req = tokio_tungstenite::tungstenite::http::Request::builder()
        .uri(format!("ws://{addr}/api/v1/ws"))
        .header("Host", addr.to_string())
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("Authorization", format!("Bearer {tok1}"))
        .body(())
        .unwrap();
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    guard
        .state
        .write()
        .unwrap()
        .suspended_tenants
        .insert("acme".into());
    ws.send(WsMsg::Text(
        serde_json::to_string(&ClientWireCommand::Subscribe {
            session_id: "s-1".into(),
            after_seq: None,
        })
        .unwrap(),
    ))
    .await
    .unwrap();
    let frame_txt = tokio::time::timeout(Duration::from_secs(3), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    let frame: ServerWireFrame = serde_json::from_str(&frame_txt).unwrap();
    match frame {
        ServerWireFrame::Error { failure, .. } => {
            assert_eq!(
                failure.as_ref().map(|f| f.code.as_str()),
                Some("TENANT_SUSPENDED")
            );
        }
        other => panic!("expected TENANT_SUSPENDED on Subscribe, got {other:?}"),
    }
    server.abort();

    // 2. Idle WS disconnects proactively on heartbeat tick after session revocation (no client cmd!).
    guard.state.write().unwrap().suspended_tenants.clear();
    let app2 = build_router(state.clone(), None);
    let tok2 = login_token(&app2, "ws@acme.test", "Pass1234!", "acme").await;
    let resolved = state
        .resolve_principal_with_session(Some(&format!("Bearer {tok2}")), None, None, "/api/v1/ws")
        .unwrap();
    let fast_ws_app = Router::new()
        .route(
            "/fast-ws",
            get(move |ws: WebSocketUpgrade, State(st): State<ApiState>| {
                let res = resolved.clone();
                async move {
                    ws.on_upgrade(move |socket| {
                        handle_socket_with_session_and_ping_interval(
                            socket,
                            st,
                            res,
                            None,
                            Duration::from_millis(40),
                        )
                    })
                }
            }),
        )
        .with_state(state.clone());
    let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let server2 = tokio::spawn(async move {
        let _ = axum::serve(listener2, fast_ws_app).await;
    });

    let (mut ws2, _) = tokio_tungstenite::connect_async(format!("ws://{addr2}/fast-ws"))
        .await
        .unwrap();
    // Revoke session while client sends NOTHING.
    guard.state.write().unwrap().sessions.clear();
    let mut saw_revoked = false;
    let mut saw_close = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(500), ws2.next()).await {
            Ok(Some(Ok(WsMsg::Text(txt)))) => {
                if let Ok(ServerWireFrame::Error { failure, .. }) =
                    serde_json::from_str::<ServerWireFrame>(&txt)
                {
                    if failure.as_ref().map(|f| f.code.as_str()) == Some("SESSION_REVOKED") {
                        saw_revoked = true;
                    }
                }
            }
            Ok(Some(Ok(WsMsg::Close(_)))) | Ok(None) => {
                saw_close = true;
                break;
            }
            Ok(Some(Ok(_))) => continue,
            _ => break,
        }
    }
    assert!(
        saw_revoked,
        "idle WS must emit SESSION_REVOKED on heartbeat"
    );
    assert!(saw_close, "idle WS must close after SESSION_REVOKED");

    server2.abort();
    state.kernel.dispose().await;
    let _ = std::fs::remove_dir_all(&dir);
}

struct EchoWsPlugin;

impl EchoWsPlugin {
    fn build_manifest() -> PluginManifestV2 {
        let mut m = PluginManifestV2::new(
            "demo.ws",
            "Demo WS",
            "1.0.0",
            PluginRuntimeKind::NativeModule,
        );
        m.permissions.required = vec!["route:register:/echo".into()];
        m.routes = vec![PluginRouteSpec {
            method: "WS".into(),
            path: "/echo".into(),
            auth: RouteAuthMode::Required,
            permission: None,
            response_mode: RouteResponseMode::DuplexWs,
            description: "Echo WS".into(),
            request_schema: None,
            response_schema: None,
        }];
        m
    }
}

#[async_trait]
impl ZeroPrivilegePlugin for EchoWsPlugin {
    fn manifest(&self) -> PluginManifestV2 {
        Self::build_manifest()
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        host.ws_register(
            "/echo",
            RouteAuthMode::Required,
            None,
            Arc::new(|mut session| {
                Box::pin(async move {
                    while let Some(frame) = session.stream.next_frame().await {
                        match frame {
                            WsFrame::Text(txt) => {
                                if session
                                    .sink
                                    .send_frame(WsFrame::Text(format!("echo:{txt}")))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            WsFrame::Close => break,
                            WsFrame::Binary(_) => {}
                        }
                    }
                })
            }),
        )?;
        Ok(())
    }
}

struct EchoWsFactory;

impl PluginFactory for EchoWsFactory {
    fn manifest(&self) -> PluginManifestV2 {
        EchoWsPlugin::build_manifest()
    }

    fn build(&self) -> Arc<dyn ZeroPrivilegePlugin> {
        Arc::new(EchoWsPlugin)
    }
}

#[tokio::test]
async fn live_sse_plugin_sse_and_plugin_ws_terminate_after_mid_stream_suspension_or_revoke() {
    let dir = std::env::temp_dir().join(format!("agistack-pr1a-live-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("cloud");
    let pm = PluginManager::new("cloud", &dir, kernel.clone(), Arc::new(NoopWasmJsExecutor));
    pm.register_native_plugin(Arc::new(EchoWsFactory));
    pm.bootstrap_all(&["demo.ws".into()]).await;

    let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());
    identity.ensure_tenant("acme", "Acme").unwrap();
    identity
        .create_user(
            "owner@acme.test",
            "Owner",
            "Pass1234!",
            "acme",
            TenantRole::Owner,
        )
        .unwrap();

    let guard = Arc::new(MockGovernanceGuard::default());
    let state = ApiState::new("cloud", kernel, pm, identity)
        .with_require_auth(true)
        .with_jwt_secret(b"pr1a-live-secret-key-at-least-32-bytes".to_vec())
        .with_governance_guard(Arc::clone(&guard) as Arc<dyn TenantGovernanceGuard>)
        .with_stream_recheck_interval(Duration::from_millis(40));
    install_ui_plugin(&state, &dir, "ext.live").await;
    let app = build_router(state.clone(), None);

    let tok = login_token(&app, "owner@acme.test", "Pass1234!", "acme").await;

    // 1. Live /api/v1/events/stream terminates promptly after mid-stream tenant suspension.
    let sse_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/events/stream?topics=ext.live.*")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    let mut sse_stream = sse_resp.into_body().into_data_stream();
    let first = tokio::time::timeout(Duration::from_secs(2), sse_stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&first).contains("connected"));

    guard
        .state
        .write()
        .unwrap()
        .suspended_tenants
        .insert("acme".into());
    // Publish an event after suspension — stream MUST close without delivering it.
    let caller = state
        .resolve_principal(
            Some(&format!("Bearer {tok}")),
            None,
            None,
            "/api/v1/auth/me",
        )
        .unwrap();
    let _ = state
        .kernel
        .events()
        .publish(EventEnvelope::new(
            "ext.live.ping",
            "ext.live",
            &caller,
            json!({ "secret": "must-not-deliver" }),
        ))
        .await;
    let mut sse_terminated = false;
    for _ in 0..10 {
        match tokio::time::timeout(Duration::from_millis(500), sse_stream.next()).await {
            Ok(None) => {
                sse_terminated = true;
                break;
            }
            Ok(Some(Ok(chunk))) => {
                let text = String::from_utf8_lossy(&chunk);
                assert!(!text.contains("must-not-deliver"));
            }
            _ => break,
        }
    }
    assert!(
        sse_terminated,
        "/api/v1/events/stream must terminate after tenant suspension"
    );

    // 2. Live /api/v1/p/{id}/events/stream terminates promptly on idle tick after session revoke.
    guard.state.write().unwrap().suspended_tenants.clear();
    let psse_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/p/ext.live/events/stream?topics=ext.live.ping")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(psse_resp.status(), StatusCode::OK);
    let mut psse_stream = psse_resp.into_body().into_data_stream();
    let first_p = tokio::time::timeout(Duration::from_secs(2), psse_stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&first_p).contains("connected"));

    guard.state.write().unwrap().sessions.clear();
    let next_p = tokio::time::timeout(Duration::from_secs(2), psse_stream.next())
        .await
        .expect("plugin SSE must close on recheck tick after session revoke");
    assert!(next_p.is_none(), "expected EOF on plugin SSE after revoke");

    // 3. Live plugin WS /api/v1/p/demo.ws/ws/echo closes on periodic tick after suspension
    //    AND closes promptly when a superadmin caller loses superadmin privilege mid-connection.
    let (super_user, _) = state
        .identity
        .create_user(
            "super@acme.test",
            "Super",
            "Pass1234!",
            "acme",
            TenantRole::Superadmin,
        )
        .unwrap();
    let tok_ws = login_token(&app, "owner@acme.test", "Pass1234!", "acme").await;
    let tok_sa = login_token(&app, "super@acme.test", "Pass1234!", "acme").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let ws_req = |tok: &str| {
        tokio_tungstenite::tungstenite::http::Request::builder()
            .uri(format!("ws://{addr}/api/v1/p/demo.ws/ws/echo"))
            .header("Host", addr.to_string())
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
            .header("Authorization", format!("Bearer {tok}"))
            .body(())
            .unwrap()
    };
    async fn expect_ws_closed<S>(ws: &mut S, label: &str)
    where
        S: futures::Stream<Item = Result<WsMsg, tokio_tungstenite::tungstenite::Error>> + Unpin,
    {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(500), ws.next()).await {
                Ok(Some(Ok(WsMsg::Close(_)))) | Ok(None) => return,
                Ok(Some(Ok(_))) => continue,
                _ => break,
            }
        }
        panic!("{label}");
    }
    let (mut pws, _) = tokio_tungstenite::connect_async(ws_req(&tok_ws))
        .await
        .unwrap();
    pws.send(WsMsg::Text("hello".into())).await.unwrap();
    let echo = tokio::time::timeout(Duration::from_secs(2), pws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    assert_eq!(echo, "echo:hello");

    // Suspend tenant while plugin WS is idle -> must close promptly on periodic tick.
    guard
        .state
        .write()
        .unwrap()
        .suspended_tenants
        .insert("acme".into());
    expect_ws_closed(
        &mut pws,
        "live plugin WS must close promptly on periodic tick after tenant suspension",
    )
    .await;

    // 4. Superadmin plugin WS disconnects promptly when superadmin is revoked mid-connection
    //    even while tenant and session remain active and route requires no superadmin permission.
    guard.state.write().unwrap().suspended_tenants.clear();
    let (mut sa_ws, _) = tokio_tungstenite::connect_async(ws_req(&tok_sa))
        .await
        .unwrap();
    sa_ws.send(WsMsg::Text("admin".into())).await.unwrap();
    let sa_echo = tokio::time::timeout(Duration::from_secs(2), sa_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    assert_eq!(sa_echo, "echo:admin");
    guard
        .state
        .write()
        .unwrap()
        .platform_superadmin_overrides
        .insert(super_user.id.clone(), false);
    expect_ws_closed(
        &mut sa_ws,
        "live plugin WS started as superadmin must close after mid-connection superadmin revocation",
    )
    .await;

    server.abort();
    state.kernel.dispose().await;
    let _ = std::fs::remove_dir_all(&dir);
}
