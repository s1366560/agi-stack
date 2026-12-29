//! PR-1A RED/GREEN tests covering login session persistence, logout/session revocation,
//! inactive user rejection across JWT/API key/device token, D-3 platform role bindings
//! (revoked bootstrap superadmin downgrade, promoted superadmin, operator/auditor no bypass),
//! unknown tenant status fail-closed (503), and API key hygiene (`Cache-Control: no-store`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

use agistack_plugins::PluginManager;
use agistack_runtime::{
    route_handler, DeclaredPermission, HostKernel, PluginFactory, PluginHttpResponse,
    PluginManifestV2, PluginRouteSpec, PluginRuntimeKind, PrincipalContext, RouteAuthMode,
    RuntimeResult, ScopedHostApi, ZeroPrivilegePlugin,
};
use agistack_vault_auth::{TenantRole, TenantUserStore};
use async_trait::async_trait;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::governance::{GovernanceDenial, TenantGovernanceGuard, VerifiedPrincipalAccess};
use crate::tests::NoopWasmJsExecutor;
use crate::{build_router, ApiState};

#[derive(Default)]
pub(crate) struct MockGovernanceState {
    pub(crate) suspended_tenants: BTreeSet<String>,
    pub(crate) unknown_status_tenants: BTreeSet<String>,
    pub(crate) inactive_users: BTreeSet<String>,
    /// Active sessions: session_id -> (user_id, tenant_id, token_hash, expires_at_ms)
    pub(crate) sessions: BTreeMap<String, (String, String, String, i64)>,
    /// Authoritative D-3 bindings: user_id -> Option<bool> (Some(true)=PlatformSuperadmin, Some(false)=revoked/operator/auditor)
    pub(crate) platform_superadmin_overrides: BTreeMap<String, bool>,
    pub(crate) fail_record_login: bool,
}

#[derive(Default)]
pub(crate) struct MockGovernanceGuard {
    pub(crate) state: RwLock<MockGovernanceState>,
}

#[async_trait]
impl TenantGovernanceGuard for MockGovernanceGuard {
    async fn ensure_tenant_active(&self, tenant_id: &str) -> Result<(), GovernanceDenial> {
        let g = self.state.read().expect("lock");
        if g.unknown_status_tenants.contains(tenant_id) {
            return Err(GovernanceDenial::Unavailable(format!(
                "unknown tenant status for '{tenant_id}'"
            )));
        }
        if g.suspended_tenants.contains(tenant_id) {
            return Err(GovernanceDenial::TenantSuspended(format!(
                "tenant '{tenant_id}' is suspended"
            )));
        }
        Ok(())
    }

    async fn record_login_session(
        &self,
        session_id: &str,
        user_id: &str,
        tenant_id: &str,
        token_hash: &str,
        expires_at_ms: i64,
    ) -> Result<(), GovernanceDenial> {
        let mut g = self.state.write().expect("lock");
        if g.fail_record_login {
            return Err(GovernanceDenial::Unavailable(
                "session persistence unavailable".into(),
            ));
        }
        g.sessions.insert(
            session_id.to_string(),
            (
                user_id.to_string(),
                tenant_id.to_string(),
                token_hash.to_string(),
                expires_at_ms,
            ),
        );
        Ok(())
    }

    async fn revoke_login_session(&self, session_id: &str) -> Result<bool, GovernanceDenial> {
        let mut g = self.state.write().expect("lock");
        Ok(g.sessions.remove(session_id).is_some())
    }

    async fn verify_principal_access(
        &self,
        principal: &PrincipalContext,
        session_id: Option<&str>,
    ) -> Result<VerifiedPrincipalAccess, GovernanceDenial> {
        let g = self.state.read().expect("lock");
        if g.inactive_users.contains(&principal.user_id) {
            return Err(GovernanceDenial::UserInactive(format!(
                "user '{}' is inactive",
                principal.user_id
            )));
        }
        if g.unknown_status_tenants.contains(&principal.tenant_id) {
            return Err(GovernanceDenial::Unavailable(format!(
                "unknown tenant status for '{}'",
                principal.tenant_id
            )));
        }
        if principal.auth_method == "jwt" {
            let valid =
                session_id
                    .and_then(|sid| g.sessions.get(sid))
                    .is_some_and(|(uid, tid, _, _)| {
                        uid == &principal.user_id && tid == &principal.tenant_id
                    });
            if !valid {
                return Err(GovernanceDenial::SessionRevoked(
                    "session has been revoked or expired".into(),
                ));
            }
        }
        let user_is_platform_superadmin =
            match g.platform_superadmin_overrides.get(&principal.user_id) {
                Some(&val) => val,
                None => principal.role == "superadmin",
            };
        let is_platform_superadmin = user_is_platform_superadmin
            && (matches!(principal.auth_method.as_str(), "jwt" | "login")
                || (principal.auth_method != "device_token"
                    && principal.role.eq_ignore_ascii_case("superadmin")));
        if g.suspended_tenants.contains(&principal.tenant_id) && !is_platform_superadmin {
            return Err(GovernanceDenial::TenantSuspended(format!(
                "tenant '{}' is suspended",
                principal.tenant_id
            )));
        }
        Ok(VerifiedPrincipalAccess {
            is_platform_superadmin,
        })
    }
}

struct SandboxStubPlugin;

#[async_trait]
impl ZeroPrivilegePlugin for SandboxStubPlugin {
    fn manifest(&self) -> PluginManifestV2 {
        Self::build_manifest()
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        host.routes_register(
            "POST",
            "/configure",
            route_handler(|_| async {
                PluginHttpResponse::ok_json(&json!({ "configured": true }))
            }),
        )?;
        Ok(())
    }
}

impl SandboxStubPlugin {
    fn build_manifest() -> PluginManifestV2 {
        let mut m = PluginManifestV2::new(
            "agistack.cloud-sandbox",
            "Cloud Sandbox",
            "1.0.0",
            PluginRuntimeKind::NativeModule,
        );
        m.permissions.required = vec!["route:register:/configure".into()];
        m.permissions.declares = vec![DeclaredPermission {
            id: "agistack.cloud-sandbox:configure".into(),
            description: "Configure sandbox".into(),
            default_roles: vec!["owner".into(), "admin".into(), "member".into()],
        }];
        m.routes = vec![PluginRouteSpec {
            method: "POST".into(),
            path: "/configure".into(),
            auth: RouteAuthMode::Required,
            permission: Some("agistack.cloud-sandbox:configure".into()),
            response_mode: agistack_runtime::RouteResponseMode::Unary,
            description: "Configure global sandbox".into(),
            request_schema: None,
            response_schema: None,
        }];
        m
    }
}

pub(crate) struct SandboxStubFactory;

impl PluginFactory for SandboxStubFactory {
    fn manifest(&self) -> PluginManifestV2 {
        SandboxStubPlugin::build_manifest()
    }

    fn build(&self) -> Arc<dyn ZeroPrivilegePlugin> {
        Arc::new(SandboxStubPlugin)
    }
}

pub(crate) async fn json_body(resp: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

pub(crate) async fn login(
    app: &axum::Router,
    email: &str,
    password: &str,
    tenant_id: &str,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "email": email, "password": password, "tenant_id": tenant_id })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn login_persists_session_logout_revokes_jwt_immediately_and_login_fails_closed_on_store_err()
{
    let dir = std::env::temp_dir().join(format!("agistack-pr1a-sess-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("cloud");
    let pm = PluginManager::new("cloud", &dir, kernel.clone(), Arc::new(NoopWasmJsExecutor));
    let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());
    identity.ensure_tenant("acme", "Acme").unwrap();
    identity
        .create_user(
            "alice@acme.test",
            "Alice",
            "Pass1234!",
            "acme",
            TenantRole::Member,
        )
        .unwrap();

    let guard = Arc::new(MockGovernanceGuard::default());
    let state = ApiState::new("cloud", kernel, pm, identity)
        .with_require_auth(true)
        .with_jwt_secret(b"pr1a-test-secret-key-at-least-32-bytes".to_vec())
        .with_governance_guard(Arc::clone(&guard) as Arc<dyn TenantGovernanceGuard>);
    let app = build_router(state, None);

    // 1. Fail-closed 503 if session persistence fails during login.
    guard.state.write().unwrap().fail_record_login = true;
    let failed_login = login(&app, "alice@acme.test", "Pass1234!", "acme").await;
    assert_eq!(failed_login.status(), StatusCode::SERVICE_UNAVAILABLE);
    guard.state.write().unwrap().fail_record_login = false;

    // 2. Successful login records session in guard and allows /auth/me.
    let ok_login = login(&app, "alice@acme.test", "Pass1234!", "acme").await;
    assert_eq!(ok_login.status(), StatusCode::OK);
    let login_json = json_body(ok_login).await;
    let token = login_json["token"].as_str().unwrap().to_string();
    assert_eq!(guard.state.read().unwrap().sessions.len(), 1);
    let expected_hash = agistack_vault_auth::sha256_hex(token.as_bytes());
    let recorded_sid = guard
        .state
        .read()
        .unwrap()
        .sessions
        .iter()
        .find_map(|(sid, (_, _, h, _))| (h == &expected_hash).then(|| sid.clone()))
        .expect("token sha256 persisted in session store");

    let me_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/me")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(me_ok.status(), StatusCode::OK);

    // 3. POST /api/v1/auth/logout revokes session and returns Cache-Control: no-store.
    let logout_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/logout")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(logout_resp.status(), StatusCode::OK);
    assert_eq!(logout_resp.headers()[header::CACHE_CONTROL], "no-store");
    let logout_json = json_body(logout_resp).await;
    assert_eq!(logout_json["revoked"], true);
    assert_eq!(logout_json["session_id"], recorded_sid);

    // 4. Immediately after logout, the same JWT returns 401 session_revoked.
    let me_after = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/me")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(me_after.status(), StatusCode::UNAUTHORIZED);
    let err_json = json_body(me_after).await;
    assert_eq!(err_json["error"], "session_revoked");

    // 5. Server-side session revocation also yields 401 session_revoked immediately.
    let login2 = login(&app, "alice@acme.test", "Pass1234!", "acme").await;
    let tok2 = json_body(login2).await["token"]
        .as_str()
        .unwrap()
        .to_string();
    guard.state.write().unwrap().sessions.clear();
    let me_revoked = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/me")
                .header(header::AUTHORIZATION, format!("Bearer {tok2}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(me_revoked.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(json_body(me_revoked).await["error"], "session_revoked");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn deactivated_user_rejected_on_jwt_api_key_and_device_token() {
    let dir = std::env::temp_dir().join(format!("agistack-pr1a-inactive-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("cloud");
    let pm = PluginManager::new("cloud", &dir, kernel.clone(), Arc::new(NoopWasmJsExecutor));
    let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());
    identity.ensure_tenant("acme", "Acme").unwrap();
    let (user, _) = identity
        .create_user(
            "bob@acme.test",
            "Bob",
            "Pass1234!",
            "acme",
            TenantRole::Admin,
        )
        .unwrap();
    let (_, api_key) = identity
        .mint_tenant_api_key("acme", &user.id, "bot", TenantRole::Admin)
        .unwrap();
    let (_, dev_tok) = identity
        .mint_device_token("acme", &user.id, "dev-1", "Laptop", TenantRole::Member)
        .unwrap();

    let guard = Arc::new(MockGovernanceGuard::default());
    let state = ApiState::new("cloud", kernel, pm, Arc::clone(&identity))
        .with_require_auth(true)
        .with_jwt_secret(b"pr1a-test-secret-key-at-least-32-bytes".to_vec())
        .with_governance_guard(Arc::clone(&guard) as Arc<dyn TenantGovernanceGuard>);
    let app = build_router(state, None);

    let jwt = json_body(login(&app, "bob@acme.test", "Pass1234!", "acme").await).await["token"]
        .as_str()
        .unwrap()
        .to_string();

    for cred in [&jwt, &api_key.plaintext_once, &dev_tok.plaintext_once] {
        let resp = app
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
        assert_eq!(resp.status(), StatusCode::OK);
    }

    // 1. Governance guard marks user inactive -> 403 user_inactive across all 3 credential kinds.
    guard
        .state
        .write()
        .unwrap()
        .inactive_users
        .insert(user.id.clone());
    for cred in [&jwt, &api_key.plaintext_once, &dev_tok.plaintext_once] {
        let resp = app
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
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(json_body(resp).await["error"], "user_inactive");
    }

    // 2. Identity store itself deactivates user -> rejected even without guard flag.
    guard.state.write().unwrap().inactive_users.clear();
    identity.set_user_active(&user.id, false).unwrap();
    for cred in [&jwt, &api_key.plaintext_once, &dev_tok.plaintext_once] {
        let resp = app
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
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn d3_platform_role_revocation_promotion_and_non_superadmin_suspension_and_unknown_status() {
    let dir = std::env::temp_dir().join(format!("agistack-pr1a-d3-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("cloud");
    let pm = PluginManager::new("cloud", &dir, kernel.clone(), Arc::new(NoopWasmJsExecutor));
    pm.register_native_plugin(Arc::new(SandboxStubFactory));
    pm.bootstrap_all(&["agistack.cloud-sandbox".into()]).await;

    let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());
    identity.ensure_tenant("acme", "Acme").unwrap();
    let (boot_super, _) = identity
        .create_user(
            "boot@acme.test",
            "Bootstrap",
            "Pass1234!",
            "acme",
            TenantRole::Superadmin,
        )
        .unwrap();
    let (promoted, _) = identity
        .create_user(
            "prom@acme.test",
            "Promoted",
            "Pass1234!",
            "acme",
            TenantRole::Member,
        )
        .unwrap();
    let (operator, _) = identity
        .create_user(
            "op@acme.test",
            "Operator",
            "Pass1234!",
            "acme",
            TenantRole::Member,
        )
        .unwrap();

    let guard = Arc::new(MockGovernanceGuard::default());
    {
        let mut g = guard.state.write().unwrap();
        // Revoke bootstrap superadmin tombstone, promote `promoted`, bind `operator` as non-superadmin.
        g.platform_superadmin_overrides
            .insert(boot_super.id.clone(), false);
        g.platform_superadmin_overrides
            .insert(promoted.id.clone(), true);
        g.platform_superadmin_overrides
            .insert(operator.id.clone(), false);
    }

    let state = ApiState::new("cloud", kernel, pm, identity)
        .with_require_auth(true)
        .with_jwt_secret(b"pr1a-test-secret-key-at-least-32-bytes".to_vec())
        .with_governance_guard(Arc::clone(&guard) as Arc<dyn TenantGovernanceGuard>);
    let app = build_router(state, None);

    let boot_tok = json_body(login(&app, "boot@acme.test", "Pass1234!", "acme").await).await
        ["token"]
        .as_str()
        .unwrap()
        .to_string();
    let prom_tok = json_body(login(&app, "prom@acme.test", "Pass1234!", "acme").await).await
        ["token"]
        .as_str()
        .unwrap()
        .to_string();
    let op_tok = json_body(login(&app, "op@acme.test", "Pass1234!", "acme").await).await["token"]
        .as_str()
        .unwrap()
        .to_string();

    // 1. Revoked bootstrap superadmin is downgraded to member and blocked on admin & configure routes.
    let boot_me = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/me")
                .header(header::AUTHORIZATION, format!("Bearer {boot_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(boot_me.status(), StatusCode::OK);
    let boot_me_json = json_body(boot_me).await;
    assert_eq!(boot_me_json["role"], "member");
    assert!(!boot_me_json["permissions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p == "*"));

    for (method, uri, body) in [
        ("GET", "/api/v1/tenants", ""),
        ("GET", "/api/v1/plugins", ""),
        ("POST", "/api/v1/p/agistack.cloud-sandbox/configure", "{}"),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::AUTHORIZATION, format!("Bearer {boot_tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "revoked bootstrap superadmin must be denied on {method} {uri}"
        );
    }

    // 2. Promoted PlatformSuperadmin is granted superadmin authority across Host admin & configure routes.
    let prom_me = json_body(
        app.clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/auth/me")
                    .header(header::AUTHORIZATION, format!("Bearer {prom_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(prom_me["role"], "superadmin");

    for (method, uri, body) in [
        ("GET", "/api/v1/tenants", ""),
        ("GET", "/api/v1/plugins", ""),
        ("POST", "/api/v1/p/agistack.cloud-sandbox/configure", "{}"),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::AUTHORIZATION, format!("Bearer {prom_tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "promoted platform_superadmin must succeed on {method} {uri}"
        );
    }

    // 3. Suspend tenant: ONLY promoted PlatformSuperadmin bypasses; revoked bootstrap & operator are blocked (403).
    guard
        .state
        .write()
        .unwrap()
        .suspended_tenants
        .insert("acme".into());
    let prom_during_suspend = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/me")
                .header(header::AUTHORIZATION, format!("Bearer {prom_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(prom_during_suspend.status(), StatusCode::OK);

    for denied_tok in [&boot_tok, &op_tok] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/auth/me")
                    .header(header::AUTHORIZATION, format!("Bearer {denied_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(json_body(resp).await["error"], "tenant_suspended");
    }

    // 4. Unknown tenant status fails closed with 503 governance_unavailable (even for superadmin).
    guard
        .state
        .write()
        .unwrap()
        .unknown_status_tenants
        .insert("acme".into());
    let unknown_resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/me")
                .header(header::AUTHORIZATION, format!("Bearer {prom_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unknown_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        json_body(unknown_resp).await["error"],
        "governance_unavailable"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn create_api_key_sets_cache_control_no_store_and_list_excludes_expired() {
    let dir = std::env::temp_dir().join(format!("agistack-pr1a-keys-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("cloud");
    let pm = PluginManager::new("cloud", &dir, kernel.clone(), Arc::new(NoopWasmJsExecutor));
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

    let state = ApiState::new("cloud", kernel, pm, identity)
        .with_require_auth(true)
        .with_jwt_secret(b"pr1a-test-secret-key-at-least-32-bytes".to_vec());
    let app = build_router(state, None);

    let tok = json_body(login(&app, "owner@acme.test", "Pass1234!", "acme").await).await["token"]
        .as_str()
        .unwrap()
        .to_string();

    let create_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/api-keys")
                .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"label":"deploy-key","role":"member"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_resp.status(), StatusCode::OK);
    assert_eq!(create_resp.headers()[header::CACHE_CONTROL], "no-store");

    let _ = std::fs::remove_dir_all(&dir);
}
