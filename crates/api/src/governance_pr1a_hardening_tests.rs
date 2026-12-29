//! PR-1A Fix Round 1 TDD regression tests covering:
//! 1. Critical: role-attenuated `as_sk_` API keys and `as_dev_` device tokens owned by a
//!    `PlatformSuperadmin` MUST NOT escalate to superadmin or bypass `TenantSuspended`,
//!    while revoked bootstrap superadmin `superadmin` API keys MUST downgrade to `member`.
//! 2. Important #2: `RouteAuthMode::Public` plugin HTTP and WS routes MUST enforce governance
//!    on explicitly attached credentials (rejecting revoked JWTs/suspended tenants and
//!    downgrading revoked bootstrap superadmins) while still allowing anonymous access.
//! 3. Important #3: D-3 promoted `PlatformSuperadmin` with `memberships.role = "member"` MUST
//!    NOT mint unusable `admin`/`owner`/`superadmin` API keys above their tenant membership role.

use std::sync::Arc;
use std::time::Duration;

use agistack_plugins::PluginManager;
use agistack_runtime::{
    route_handler, HostKernel, PluginFactory, PluginHttpResponse, PluginManifestV2,
    PluginRouteSpec, PluginRuntimeKind, RouteAuthMode, RouteResponseMode, RuntimeResult,
    ScopedHostApi, WsFrame, ZeroPrivilegePlugin,
};
use agistack_vault_auth::{TenantRole, TenantUserStore};
use async_trait::async_trait;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use futures::{SinkExt, StreamExt};
use serde_json::json;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as WsMsg;
use tower::ServiceExt;

use crate::governance::governance_pr1a_auth_tests::{
    json_body, login, MockGovernanceGuard, SandboxStubFactory,
};
use crate::governance::TenantGovernanceGuard;
use crate::tests::NoopWasmJsExecutor;
use crate::{build_router, ApiState};

struct PublicEchoPlugin;

impl PublicEchoPlugin {
    fn build_manifest() -> PluginManifestV2 {
        let mut m = PluginManifestV2::new(
            "demo.pub",
            "Public Demo",
            "1.0.0",
            PluginRuntimeKind::NativeModule,
        );
        m.permissions.required = vec![
            "route:register:/public-whoami".into(),
            "route:register:/public-echo".into(),
        ];
        m.routes = vec![
            PluginRouteSpec {
                method: "GET".into(),
                path: "/public-whoami".into(),
                auth: RouteAuthMode::Public,
                permission: None,
                response_mode: RouteResponseMode::Unary,
                description: "Public whoami".into(),
                request_schema: None,
                response_schema: None,
            },
            PluginRouteSpec {
                method: "WS".into(),
                path: "/public-echo".into(),
                auth: RouteAuthMode::Public,
                permission: None,
                response_mode: RouteResponseMode::DuplexWs,
                description: "Public echo WS".into(),
                request_schema: None,
                response_schema: None,
            },
        ];
        m
    }
}

#[async_trait]
impl ZeroPrivilegePlugin for PublicEchoPlugin {
    fn manifest(&self) -> PluginManifestV2 {
        Self::build_manifest()
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        host.routes_register(
            "GET",
            "/public-whoami",
            route_handler(|req| async move {
                PluginHttpResponse::ok_json(&json!({
                    "user_id": req.principal.user_id,
                    "role": req.principal.role,
                    "auth_method": req.principal.auth_method,
                    "is_superadmin": req.principal.is_platform_superadmin(),
                }))
            }),
        )?;
        host.ws_register(
            "/public-echo",
            RouteAuthMode::Public,
            None,
            Arc::new(|mut session| {
                Box::pin(async move {
                    let role = session.principal.role.clone();
                    while let Some(frame) = session.stream.next_frame().await {
                        match frame {
                            WsFrame::Text(txt) => {
                                if session
                                    .sink
                                    .send_frame(WsFrame::Text(format!("{role}:{txt}")))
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

struct PublicEchoFactory;

impl PluginFactory for PublicEchoFactory {
    fn manifest(&self) -> PluginManifestV2 {
        PublicEchoPlugin::build_manifest()
    }

    fn build(&self) -> Arc<dyn ZeroPrivilegePlugin> {
        Arc::new(PublicEchoPlugin)
    }
}

#[tokio::test]
async fn superadmin_delegated_api_key_and_device_token_do_not_escalate_or_bypass_suspended_tenant()
{
    let dir = std::env::temp_dir().join(format!("agistack-pr1a-cred-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("cloud");
    let pm = PluginManager::new("cloud", &dir, kernel.clone(), Arc::new(NoopWasmJsExecutor));
    pm.register_native_plugin(Arc::new(SandboxStubFactory));
    pm.bootstrap_all(&["agistack.cloud-sandbox".into()]).await;

    let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());
    identity.ensure_tenant("acme", "Acme").unwrap();
    let (active_sa, _) = identity
        .create_user(
            "active-sa@acme.test",
            "Active SA",
            "Pass1234!",
            "acme",
            TenantRole::Superadmin,
        )
        .unwrap();
    let (revoked_sa, _) = identity
        .create_user(
            "revoked-sa@acme.test",
            "Revoked SA",
            "Pass1234!",
            "acme",
            TenantRole::Superadmin,
        )
        .unwrap();

    // Mint least-privilege keys and a superadmin key for the active PlatformSuperadmin.
    let (_, member_key) = identity
        .mint_tenant_api_key("acme", &active_sa.id, "member-k", TenantRole::Member)
        .unwrap();
    let (_, viewer_key) = identity
        .mint_tenant_api_key("acme", &active_sa.id, "viewer-k", TenantRole::Viewer)
        .unwrap();
    let (_, sa_key) = identity
        .mint_tenant_api_key("acme", &active_sa.id, "sa-k", TenantRole::Superadmin)
        .unwrap();
    let (_, dev_tok) = identity
        .mint_device_token("acme", &active_sa.id, "dev-1", "Laptop", TenantRole::Member)
        .unwrap();
    let (_, revoked_sa_key) = identity
        .mint_tenant_api_key("acme", &revoked_sa.id, "old-sa-k", TenantRole::Superadmin)
        .unwrap();

    let guard = Arc::new(MockGovernanceGuard::default());
    {
        let mut g = guard.state.write().unwrap();
        g.platform_superadmin_overrides
            .insert(active_sa.id.clone(), true);
        g.platform_superadmin_overrides
            .insert(revoked_sa.id.clone(), false);
    }

    let state = ApiState::new("cloud", kernel, pm, identity)
        .with_require_auth(true)
        .with_jwt_secret(b"pr1a-cred-secret-key-at-least-32-bytes".to_vec())
        .with_governance_guard(Arc::clone(&guard) as Arc<dyn TenantGovernanceGuard>);
    let app = build_router(state.clone(), None);

    let sa_jwt = json_body(login(&app, "active-sa@acme.test", "Pass1234!", "acme").await).await
        ["token"]
        .as_str()
        .unwrap()
        .to_string();

    // 1. Active tenant: member/viewer API keys and device token MUST NOT escalate to superadmin.
    for (cred, expected_role) in [
        (&member_key.plaintext_once, "member"),
        (&viewer_key.plaintext_once, "viewer"),
        (&dev_tok.plaintext_once, "member"),
    ] {
        let me = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/auth/me")
                    .header(header::AUTHORIZATION, format!("Bearer {cred}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(me.status(), StatusCode::OK);
        assert_eq!(json_body(me).await["role"], expected_role);

        for (method, uri) in [
            ("GET", "/api/v1/tenants"),
            ("GET", "/api/v1/plugins"),
            ("POST", "/api/v1/p/agistack.cloud-sandbox/configure"),
        ] {
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header(header::AUTHORIZATION, format!("Bearer {cred}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                r.status(),
                StatusCode::FORBIDDEN,
                "delegated {expected_role} credential must be denied on {method} {uri}"
            );
        }
    }

    // Active superadmin's explicit superadmin API key retains superadmin access.
    for (method, uri) in [
        ("GET", "/api/v1/tenants"),
        ("GET", "/api/v1/plugins"),
        ("POST", "/api/v1/p/agistack.cloud-sandbox/configure"),
    ] {
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(
                        header::AUTHORIZATION,
                        format!("Bearer {}", sa_key.plaintext_once),
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            r.status(),
            StatusCode::OK,
            "superadmin API key should pass {method} {uri}"
        );
    }

    // 2. Revoked bootstrap superadmin's pre-existing superadmin API key MUST downgrade to member.
    let rev_me = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/me")
                .header(
                    header::AUTHORIZATION,
                    format!("Bearer {}", revoked_sa_key.plaintext_once),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rev_me.status(), StatusCode::OK);
    assert_eq!(json_body(rev_me).await["role"], "member");
    for (method, uri) in [
        ("GET", "/api/v1/tenants"),
        ("GET", "/api/v1/plugins"),
        ("POST", "/api/v1/p/agistack.cloud-sandbox/configure"),
    ] {
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(
                        header::AUTHORIZATION,
                        format!("Bearer {}", revoked_sa_key.plaintext_once),
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            r.status(),
            StatusCode::FORBIDDEN,
            "revoked bootstrap superadmin API key must be denied on {method} {uri}"
        );
    }

    // 3. Suspended tenant: delegated API keys, device token, and revoked SA API key are blocked
    //    403 tenant_suspended, while full SA JWT and active SA superadmin API key still succeed.
    guard
        .state
        .write()
        .unwrap()
        .suspended_tenants
        .insert("acme".into());
    for cred in [
        &member_key.plaintext_once,
        &viewer_key.plaintext_once,
        &dev_tok.plaintext_once,
        &revoked_sa_key.plaintext_once,
    ] {
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/auth/me")
                    .header(header::AUTHORIZATION, format!("Bearer {cred}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        assert_eq!(json_body(r).await["error"], "tenant_suspended");
    }
    for cred in [&sa_jwt, &sa_key.plaintext_once] {
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/auth/me")
                    .header(header::AUTHORIZATION, format!("Bearer {cred}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
    }

    state.kernel.dispose().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn public_plugin_routes_reject_revoked_jwt_and_downgrade_revoked_bootstrap_superadmin() {
    let dir = std::env::temp_dir().join(format!("agistack-pr1a-pub-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("cloud");
    let pm = PluginManager::new("cloud", &dir, kernel.clone(), Arc::new(NoopWasmJsExecutor));
    pm.register_native_plugin(Arc::new(PublicEchoFactory));
    pm.bootstrap_all(&["demo.pub".into()]).await;

    let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());
    identity.ensure_tenant("acme", "Acme").unwrap();
    let (boot_sa, _) = identity
        .create_user(
            "boot@acme.test",
            "Boot SA",
            "Pass1234!",
            "acme",
            TenantRole::Superadmin,
        )
        .unwrap();

    let guard = Arc::new(MockGovernanceGuard::default());
    let state = ApiState::new("cloud", kernel, pm, identity)
        .with_require_auth(true)
        .with_jwt_secret(b"pr1a-pub-secret-key-at-least-32-bytes".to_vec())
        .with_governance_guard(Arc::clone(&guard) as Arc<dyn TenantGovernanceGuard>)
        .with_stream_recheck_interval(Duration::from_millis(40));
    let app = build_router(state.clone(), None);

    // 1. Anonymous caller without credentials still accesses Public HTTP route cleanly.
    let anon = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/p/demo.pub/public-whoami")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(anon.status(), StatusCode::OK);
    let anon_body = json_body(anon).await;
    assert_eq!(anon_body["auth_method"], "none");
    assert_eq!(anon_body["is_superadmin"], false);

    // 2. Revoked bootstrap superadmin JWT on Public HTTP route receives downgraded role "member".
    let tok = json_body(login(&app, "boot@acme.test", "Pass1234!", "acme").await).await["token"]
        .as_str()
        .unwrap()
        .to_string();
    guard
        .state
        .write()
        .unwrap()
        .platform_superadmin_overrides
        .insert(boot_sa.id.clone(), false);
    let downgraded = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/p/demo.pub/public-whoami")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(downgraded.status(), StatusCode::OK);
    let downgraded_body = json_body(downgraded).await;
    assert_eq!(downgraded_body["role"], "member");
    assert_eq!(downgraded_body["is_superadmin"], false);

    // 3. Revoked JWT MUST fail closed with 401 session_revoked on Public HTTP and Public WS.
    guard.state.write().unwrap().sessions.clear();
    let revoked_http = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/p/demo.pub/public-whoami")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(revoked_http.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(json_body(revoked_http).await["error"], "session_revoked");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let live_tok = json_body(login(&app, "boot@acme.test", "Pass1234!", "acme").await).await
        ["token"]
        .as_str()
        .unwrap()
        .to_string();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let pub_ws_req = |bearer: &str| {
        tokio_tungstenite::tungstenite::http::Request::builder()
            .uri(format!("ws://{addr}/api/v1/p/demo.pub/ws/public-echo"))
            .header("Host", addr.to_string())
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
            .header("Authorization", format!("Bearer {bearer}"))
            .body(())
            .unwrap()
    };

    // Public WS with revoked JWT fails handshake with 401.
    let ws_err = tokio_tungstenite::connect_async(pub_ws_req(&tok))
        .await
        .expect_err("revoked JWT must be rejected on Public WS");
    match ws_err {
        tokio_tungstenite::tungstenite::Error::Http(resp) => {
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }
        other => panic!("expected HTTP 401 handshake rejection, got {other:?}"),
    }

    // Authenticated Public WS sees downgraded role "member" and closes when session is revoked.
    let (mut auth_ws, _) = tokio_tungstenite::connect_async(pub_ws_req(&live_tok))
        .await
        .unwrap();
    auth_ws.send(WsMsg::Text("hi".into())).await.unwrap();
    let auth_reply = tokio::time::timeout(Duration::from_secs(2), auth_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    assert_eq!(auth_reply, "member:hi");
    guard.state.write().unwrap().sessions.clear();
    let mut auth_closed = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(500), auth_ws.next()).await {
            Ok(Some(Ok(WsMsg::Close(_)))) | Ok(None) => {
                auth_closed = true;
                break;
            }
            Ok(Some(Ok(_))) => continue,
            _ => break,
        }
    }
    assert!(
        auth_closed,
        "authenticated Public WS must close after mid-connection session revocation"
    );

    // Anonymous Public WS still connects and echoes.
    let (mut anon_ws, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/api/v1/p/demo.pub/ws/public-echo"))
            .await
            .unwrap();
    anon_ws.send(WsMsg::Text("ping".into())).await.unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(2), anon_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    assert_eq!(reply, "anonymous:ping");

    server.abort();
    state.kernel.dispose().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn promoted_platform_superadmin_with_member_membership_cannot_mint_api_key_above_membership_role(
) {
    let dir = std::env::temp_dir().join(format!("agistack-pr1a-keycap-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("cloud");
    let pm = PluginManager::new("cloud", &dir, kernel.clone(), Arc::new(NoopWasmJsExecutor));
    let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());
    identity.ensure_tenant("acme", "Acme").unwrap();
    let (prom, _) = identity
        .create_user(
            "prom@acme.test",
            "Promoted SA",
            "Pass1234!",
            "acme",
            TenantRole::Member,
        )
        .unwrap();
    let (boot, _) = identity
        .create_user(
            "boot@acme.test",
            "Bootstrap SA",
            "Pass1234!",
            "acme",
            TenantRole::Superadmin,
        )
        .unwrap();

    let guard = Arc::new(MockGovernanceGuard::default());
    guard
        .state
        .write()
        .unwrap()
        .platform_superadmin_overrides
        .insert(prom.id.clone(), true);

    let state = ApiState::new("cloud", kernel, pm, identity)
        .with_require_auth(true)
        .with_jwt_secret(b"pr1a-keycap-secret-key-at-least-32-bytes".to_vec())
        .with_governance_guard(Arc::clone(&guard) as Arc<dyn TenantGovernanceGuard>);
    let app = build_router(state.clone(), None);

    let prom_jwt = json_body(login(&app, "prom@acme.test", "Pass1234!", "acme").await).await
        ["token"]
        .as_str()
        .unwrap()
        .to_string();
    let boot_jwt = json_body(login(&app, "boot@acme.test", "Pass1234!", "acme").await).await
        ["token"]
        .as_str()
        .unwrap()
        .to_string();

    // Promoted superadmin with `member` membership cannot mint admin/owner/superadmin keys.
    for forbidden_role in ["admin", "owner", "superadmin"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/api-keys")
                    .header(header::AUTHORIZATION, format!("Bearer {prom_jwt}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "label": format!("bad-{forbidden_role}"), "role": forbidden_role })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "promoted SA with member membership must not mint '{forbidden_role}' API key"
        );
    }

    // Minting member and viewer keys succeeds, and the minted member key actually authenticates.
    let ok_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/api-keys")
                .header(header::AUTHORIZATION, format!("Bearer {prom_jwt}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "label": "ok-member", "role": "member" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);
    let minted_key = json_body(ok_resp).await["plaintext_key"]
        .as_str()
        .unwrap()
        .to_string();
    let me = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/me")
                .header(header::AUTHORIZATION, format!("Bearer {minted_key}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(me.status(), StatusCode::OK);
    assert_eq!(json_body(me).await["role"], "member");

    // True bootstrap superadmin (`memberships.role = superadmin`) can still mint a superadmin key.
    let boot_key_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/api-keys")
                .header(header::AUTHORIZATION, format!("Bearer {boot_jwt}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "label": "ok-sa", "role": "superadmin" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(boot_key_resp.status(), StatusCode::OK);
    let _ = boot.id;

    state.kernel.dispose().await;
    let _ = std::fs::remove_dir_all(&dir);
}
