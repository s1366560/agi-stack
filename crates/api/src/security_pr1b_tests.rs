//! PR-1B Area 3 security lockdown TDD regression tests covering:
//! - P1-S1 / P1-S2: non-superadmin lockdown on `/security/network-policy[/test]`
//!   and `POST /api/v1/p/agistack.cloud-sandbox/test`

use std::sync::Arc;

use agistack_plugins::PluginManager;
use agistack_runtime::{
    route_handler, DeclaredPermission, HostKernel, PluginFactory, PluginHttpResponse,
    PluginManifestV2, PluginRouteSpec, PluginRuntimeKind, RouteAuthMode, RouteResponseMode,
    RuntimeResult, ScopedHostApi, ZeroPrivilegePlugin,
};
use agistack_vault_auth::{sign_session_token, AuthClaims, TenantRole, TenantUserStore};
use async_trait::async_trait;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::json;
use tower::ServiceExt;

use crate::governance::requires_cloud_platform_superadmin;
use crate::tests::NoopWasmJsExecutor;
use crate::{build_router, ApiState};

struct CloudSandboxTestStubPlugin;

impl CloudSandboxTestStubPlugin {
    fn build_manifest() -> PluginManifestV2 {
        let mut m = PluginManifestV2::new(
            "agistack.cloud-sandbox",
            "Cloud Sandbox Stub",
            "0.3.0",
            PluginRuntimeKind::NativeModule,
        );
        m.permissions.required = vec![
            "route:register:/configure".into(),
            "route:register:/test".into(),
        ];
        m.permissions.declares = vec![DeclaredPermission {
            id: "agistack.cloud-sandbox:configure".into(),
            description: "Configure and test cloud sandbox".into(),
            default_roles: vec!["owner".into(), "admin".into()],
        }];
        m.routes = vec![
            PluginRouteSpec {
                method: "POST".into(),
                path: "/configure".into(),
                auth: RouteAuthMode::Required,
                permission: Some("agistack.cloud-sandbox:configure".into()),
                response_mode: RouteResponseMode::Unary,
                description: "stub configure".into(),
                request_schema: None,
                response_schema: None,
            },
            PluginRouteSpec {
                method: "POST".into(),
                path: "/test".into(),
                auth: RouteAuthMode::Required,
                permission: Some("agistack.cloud-sandbox:configure".into()),
                response_mode: RouteResponseMode::Unary,
                description: "stub test".into(),
                request_schema: None,
                response_schema: None,
            },
        ];
        m
    }
}

#[async_trait]
impl ZeroPrivilegePlugin for CloudSandboxTestStubPlugin {
    fn manifest(&self) -> PluginManifestV2 {
        Self::build_manifest()
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        host.routes_register(
            "POST",
            "/configure",
            route_handler(|_| async { PluginHttpResponse::ok_json(&json!({ "ok": true })) }),
        )?;
        host.routes_register(
            "POST",
            "/test",
            route_handler(|_| async { PluginHttpResponse::ok_json(&json!({ "healthy": true })) }),
        )?;
        Ok(())
    }
}

pub(crate) struct CloudSandboxTestStubFactory;

impl PluginFactory for CloudSandboxTestStubFactory {
    fn manifest(&self) -> PluginManifestV2 {
        CloudSandboxTestStubPlugin::build_manifest()
    }

    fn build(&self) -> Arc<dyn ZeroPrivilegePlugin> {
        Arc::new(CloudSandboxTestStubPlugin)
    }
}

pub(crate) fn mint_jwt(secret: &[u8], tenant_id: &str, user_id: &str, role: TenantRole) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock")
        .as_secs();
    sign_session_token(
        &AuthClaims {
            user_id: user_id.into(),
            tenant_id: tenant_id.into(),
            email: format!("{user_id}@example.test"),
            role,
            issued_at_secs: now,
            expires_at_secs: now + 3600,
            session_id: format!("sess-{user_id}"),
        },
        secret,
    )
    .expect("sign token")
}

#[tokio::test]
async fn network_policy_get_and_test_require_superadmin_when_auth_enabled_and_allow_local_dev() {
    let dir = std::env::temp_dir().join(format!("agistack-pr1b-netpol-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("cloud");
    let pm = PluginManager::new("cloud", &dir, kernel.clone(), Arc::new(NoopWasmJsExecutor));
    let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());
    identity.ensure_tenant("acme", "Acme").unwrap();

    let secret = b"pr1b-netpol-secret-key-at-least-32-bytes".to_vec();
    let mut tokens = Vec::new();
    for (name, role) in [
        ("viewer", TenantRole::Viewer),
        ("member", TenantRole::Member),
        ("admin", TenantRole::Admin),
        ("owner", TenantRole::Owner),
        ("superadmin", TenantRole::Superadmin),
    ] {
        let (u, _) = identity
            .create_user(
                &format!("{name}@acme.test"),
                name,
                "StrongPass123!",
                "acme",
                role,
            )
            .unwrap();
        tokens.push((name, role, mint_jwt(&secret, "acme", &u.id, role)));
    }

    let state = ApiState::new(
        "cloud",
        kernel.clone(),
        Arc::clone(&pm),
        Arc::clone(&identity),
    )
    .with_require_auth(true)
    .with_jwt_secret(secret.clone());
    let app = build_router(state, None);

    for (name, role, tok) in &tokens {
        let get_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/security/network-policy")
                    .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let test_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/security/network-policy/test")
                    .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "url": "http://169.254.169.254/latest/meta-data/" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let expected = if *role == TenantRole::Superadmin {
            StatusCode::OK
        } else {
            StatusCode::FORBIDDEN
        };
        assert_eq!(
            get_resp.status(),
            expected,
            "GET /security/network-policy for role '{name}'"
        );
        assert_eq!(
            test_resp.status(),
            expected,
            "POST /security/network-policy/test for role '{name}'"
        );
    }

    // Desktop / local no-auth mode continues to allow both endpoints cleanly.
    let local_state =
        ApiState::new("desktop", kernel.clone(), pm, identity).with_require_auth(false);
    let local_app = build_router(local_state, None);
    let local_get = local_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/security/network-policy")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(local_get.status(), StatusCode::OK);
    let local_test = local_app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/security/network-policy/test")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "url": "http://127.0.0.1:8080/health" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(local_test.status(), StatusCode::OK);

    kernel.dispose().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cloud_sandbox_test_endpoint_requires_platform_superadmin_in_cloud_mode() {
    assert!(requires_cloud_platform_superadmin(
        true,
        "agistack.cloud-sandbox",
        "POST",
        "/test"
    ));
    assert!(requires_cloud_platform_superadmin(
        true,
        "agistack.cloud-sandbox",
        "POST",
        "/test/"
    ));
    assert!(!requires_cloud_platform_superadmin(
        false,
        "agistack.cloud-sandbox",
        "POST",
        "/test"
    ));

    let dir = std::env::temp_dir().join(format!("agistack-pr1b-sbxtest-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("cloud");
    let pm = PluginManager::new("cloud", &dir, kernel.clone(), Arc::new(NoopWasmJsExecutor));
    pm.register_native_plugin(Arc::new(CloudSandboxTestStubFactory));
    pm.bootstrap_all(&["agistack.cloud-sandbox".into()]).await;

    let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());
    identity.ensure_tenant("acme", "Acme").unwrap();
    let (admin_u, _) = identity
        .create_user(
            "admin@acme.test",
            "Admin",
            "StrongPass123!",
            "acme",
            TenantRole::Admin,
        )
        .unwrap();
    let (owner_u, _) = identity
        .create_user(
            "owner@acme.test",
            "Owner",
            "StrongPass123!",
            "acme",
            TenantRole::Owner,
        )
        .unwrap();
    let (super_u, _) = identity
        .create_user(
            "super@acme.test",
            "Super",
            "StrongPass123!",
            "acme",
            TenantRole::Superadmin,
        )
        .unwrap();

    let secret = b"pr1b-sbxtest-secret-key-at-least-32-bytes".to_vec();
    let state = ApiState::new("cloud", kernel.clone(), pm, identity)
        .with_require_auth(true)
        .with_jwt_secret(secret.clone());
    let app = build_router(state, None);

    for (label, uid, role, expected) in [
        (
            "admin",
            &admin_u.id,
            TenantRole::Admin,
            StatusCode::FORBIDDEN,
        ),
        (
            "owner",
            &owner_u.id,
            TenantRole::Owner,
            StatusCode::FORBIDDEN,
        ),
        (
            "superadmin",
            &super_u.id,
            TenantRole::Superadmin,
            StatusCode::OK,
        ),
    ] {
        let tok = mint_jwt(&secret, "acme", uid, role);
        for uri in [
            "/api/v1/p/agistack.cloud-sandbox/test",
            "/api/v1/p/agistack.cloud-sandbox/test/",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from("{}"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                expected,
                "POST {uri} for role '{label}' expected {expected}"
            );
        }
    }

    kernel.dispose().await;
    let _ = std::fs::remove_dir_all(&dir);
}
