//! PR-1B Area 5 TDD regression tests covering:
//! - P2-12: Login sliding-window rate limiting (per-email failures + per-IP attempts)
//!   with `429 Too Many Requests` + `Retry-After`, bounded map eviction, and per-IP
//!   concurrency limit preventing one attacker IP from starving other callers with `503`.
//! - PR-1A R1 minor cleanup:
//!   1. `create_api_key` fails closed (`403`) when `max_mintable_role` is `None`.
//!   2. `create_device_token` checks `CredentialRole` (falling back to membership role)
//!      so a D-3 promoted `PlatformSuperadmin` with `viewer` membership gets `403`.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use agistack_plugins::PluginManager;
use agistack_runtime::{HostKernel, PrincipalContext};
use agistack_vault_auth::identity_backend::IdentityBackend;
use agistack_vault_auth::notification_preferences::NotificationPreference;
use agistack_vault_auth::{
    ApiKeySummary, LoginError, MintedApiKey, TenantMembershipRecord, TenantRecord, TenantRole,
    TenantUserStore, UserRecord, VerifiedApiKey,
};
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use serde_json::json;
use tower::ServiceExt;

use crate::governance::governance_pr1a_auth_tests::{json_body, login, MockGovernanceGuard};
use crate::governance::TenantGovernanceGuard;
use crate::routes_host_auth::host_auth_routes;
use crate::tests::NoopWasmJsExecutor;
use crate::{build_router, ApiState};

/// Fast in-memory mock identity backend for deterministic rate-limit and concurrency tests
/// without paying cost-12 bcrypt latency on every attempt.
struct FastMockIdentityBackend {
    /// When set, logins for emails starting with `"slow-"` block until `release` is signaled.
    gate: Arc<(Mutex<SlowGateState>, Condvar)>,
    slow_entered: Arc<AtomicUsize>,
}

#[derive(Default)]
struct SlowGateState {
    released: bool,
}

impl FastMockIdentityBackend {
    fn new() -> Self {
        Self {
            gate: Arc::new((Mutex::new(SlowGateState::default()), Condvar::new())),
            slow_entered: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn release_slow(&self) {
        let (lock, cvar) = &*self.gate;
        let mut g = lock.lock().unwrap();
        g.released = true;
        cvar.notify_all();
    }
}

impl IdentityBackend for FastMockIdentityBackend {
    fn ensure_tenant(&self, id: &str, name: &str) -> Result<TenantRecord, String> {
        Ok(TenantRecord {
            id: id.into(),
            name: name.into(),
            default_locale: None,
            default_timezone: None,
            created_at_ms: 0,
        })
    }

    fn list_tenants(&self) -> Result<Vec<TenantRecord>, String> {
        Ok(Vec::new())
    }

    fn create_user(
        &self,
        _email: &str,
        _display_name: &str,
        _password: &str,
        _tenant_id: &str,
        _role: TenantRole,
    ) -> Result<(UserRecord, TenantMembershipRecord), String> {
        Err("not implemented in mock".into())
    }

    fn bootstrap_admin_if_empty(
        &self,
        _email: &str,
        _display_name: &str,
        _password: &str,
        _tenant_id: &str,
        _role: TenantRole,
    ) -> Result<bool, String> {
        Ok(false)
    }

    fn authenticate_user(
        &self,
        email: &str,
        password: &str,
        preferred_tenant: Option<&str>,
    ) -> Result<(UserRecord, String, TenantRole), LoginError> {
        let norm = email.trim().to_ascii_lowercase();
        if norm.starts_with("slow-") {
            self.slow_entered.fetch_add(1, Ordering::SeqCst);
            let (lock, cvar) = &*self.gate;
            let mut g = lock.lock().unwrap();
            while !g.released {
                let (next_g, timeout) = cvar.wait_timeout(g, Duration::from_secs(5)).unwrap();
                g = next_g;
                if timeout.timed_out() {
                    break;
                }
            }
            return Err(LoginError::Denied);
        }
        if password == "CorrectPass123!" {
            return Ok((
                UserRecord {
                    id: format!("usr-{norm}"),
                    email: norm,
                    display_name: "Legit".into(),
                    preferred_locale: None,
                    preferred_timezone: None,
                    created_at_ms: 0,
                },
                preferred_tenant.unwrap_or("default").to_string(),
                TenantRole::Member,
            ));
        }
        Err(LoginError::Denied)
    }

    fn list_users(&self) -> Result<Vec<UserRecord>, String> {
        Ok(Vec::new())
    }

    fn list_users_for_tenant(&self, _tenant_id: &str) -> Result<Vec<UserRecord>, String> {
        Ok(Vec::new())
    }

    fn assign_membership(
        &self,
        _tenant_id: &str,
        _user_id: &str,
        _role: TenantRole,
    ) -> Result<TenantMembershipRecord, String> {
        Err("not implemented in mock".into())
    }

    fn get_membership_role(
        &self,
        _tenant_id: &str,
        _user_id: &str,
    ) -> Result<Option<TenantRole>, String> {
        Ok(Some(TenantRole::Member))
    }

    fn user_has_superadmin_role(&self, _user_id: &str) -> Result<bool, String> {
        Ok(false)
    }

    fn list_memberships(&self, _tenant_id: &str) -> Result<Vec<TenantMembershipRecord>, String> {
        Ok(Vec::new())
    }

    fn mint_tenant_api_key(
        &self,
        _tenant_id: &str,
        _user_id: &str,
        _label: &str,
        _role: TenantRole,
    ) -> Result<(ApiKeySummary, MintedApiKey), String> {
        Err("not implemented in mock".into())
    }

    fn mint_device_token(
        &self,
        _tenant_id: &str,
        _user_id: &str,
        _device_id: &str,
        _label: &str,
        _role: TenantRole,
    ) -> Result<(ApiKeySummary, MintedApiKey), String> {
        Err("not implemented in mock".into())
    }

    fn verify_api_key(&self, _raw_key: &str) -> Option<VerifiedApiKey> {
        None
    }

    fn verify_device_token(&self, _raw_token: &str) -> Option<VerifiedApiKey> {
        None
    }

    fn revoke_api_key(
        &self,
        _tenant_id: &str,
        _key_id: &str,
        _caller_user_id: Option<&str>,
    ) -> Result<bool, String> {
        Ok(false)
    }

    fn revoke_device_token(
        &self,
        _tenant_id: &str,
        _key_id: &str,
        _caller_user_id: Option<&str>,
    ) -> Result<bool, String> {
        Ok(false)
    }

    fn revoke_device_tokens(
        &self,
        _tenant_id: &str,
        _user_id: &str,
        _device_id: &str,
    ) -> Result<usize, String> {
        Ok(0)
    }

    fn list_api_keys(&self, _tenant_id: &str) -> Result<Vec<ApiKeySummary>, String> {
        Ok(Vec::new())
    }

    fn list_device_tokens_for_user(
        &self,
        _tenant_id: &str,
        _user_id: &str,
    ) -> Result<Vec<ApiKeySummary>, String> {
        Ok(Vec::new())
    }

    fn notification_preferences(
        &self,
        _profile: &str,
        _tenant_id: &str,
        _user_id: &str,
    ) -> Result<Vec<NotificationPreference>, String> {
        Ok(Vec::new())
    }

    fn set_notification_preference(
        &self,
        _profile: &str,
        _tenant_id: &str,
        _user_id: &str,
        _plugin_id: &str,
        _enabled: bool,
        _expected_revision: u32,
    ) -> Result<bool, String> {
        Ok(false)
    }
}

async fn login_with_ip(
    app: &axum::Router,
    ip: SocketAddr,
    email: &str,
    password: &str,
) -> Response {
    let mut req = Request::builder()
        .method("POST")
        .uri("/api/v1/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({ "email": email, "password": password, "tenant_id": "default" }).to_string(),
        ))
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(ip));
    app.clone().oneshot(req).await.unwrap()
}

#[tokio::test]
async fn create_api_key_fails_closed_when_max_mintable_role_is_unavailable() {
    let dir = std::env::temp_dir().join(format!("agistack-pr1b-apikey-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("cloud");
    let pm = PluginManager::new("cloud", &dir, kernel.clone(), Arc::new(NoopWasmJsExecutor));
    let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());
    identity.ensure_tenant("acme", "Acme").unwrap();
    let state = ApiState::new("cloud", kernel.clone(), pm, identity).with_require_auth(true);

    // Mount host_auth_routes directly with a JWT principal whose user has NO membership
    // in `identity` and NO `CredentialRole` extension -> max_mintable_role resolves to None.
    // Must fail closed with 403 Forbidden instead of silently minting an API key.
    let app = host_auth_routes()
        .layer(middleware::from_fn(
            |mut req: axum::extract::Request, next: Next| async move {
                req.extensions_mut().insert(PrincipalContext {
                    tenant_id: "acme".into(),
                    user_id: "usr-missing-membership".into(),
                    email: "ghost@acme.test".into(),
                    role: "superadmin".into(),
                    permissions: std::collections::BTreeSet::from(["*".to_string()]),
                    auth_method: "jwt".into(),
                });
                next.run(req).await
            },
        ))
        .with_state(state);

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/api-keys")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "label": "orphan-key", "role": "member" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "create_api_key must fail closed with 403 when max_mintable_role is None"
    );

    kernel.dispose().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn create_device_token_rejects_d3_promoted_superadmin_with_viewer_membership() {
    let dir = std::env::temp_dir().join(format!("agistack-pr1b-devtok-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("cloud");
    let pm = PluginManager::new("cloud", &dir, kernel.clone(), Arc::new(NoopWasmJsExecutor));
    let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());
    identity.ensure_tenant("acme", "Acme").unwrap();
    let (viewer, _) = identity
        .create_user(
            "viewer-super@acme.test",
            "Viewer Superadmin",
            "StrongPass123!",
            "acme",
            TenantRole::Viewer,
        )
        .unwrap();

    let guard = Arc::new(MockGovernanceGuard::default());
    guard
        .state
        .write()
        .unwrap()
        .platform_superadmin_overrides
        .insert(viewer.id.clone(), true);

    let state = ApiState::new("cloud", kernel.clone(), pm, identity)
        .with_require_auth(true)
        .with_jwt_secret(b"pr1b-devtok-secret-key-at-least-32-bytes".to_vec())
        .with_governance_guard(Arc::clone(&guard) as Arc<dyn TenantGovernanceGuard>);
    let app = build_router(state, None);

    let login_resp = login(&app, "viewer-super@acme.test", "StrongPass123!", "acme").await;
    assert_eq!(login_resp.status(), StatusCode::OK);
    let token = json_body(login_resp).await["token"]
        .as_str()
        .unwrap()
        .to_string();

    // Caller is promoted to PlatformSuperadmin (principal.role == "superadmin"),
    // yet their tenant membership / CredentialRole is "viewer". Minting a "member"
    // device token MUST be rejected with 403 Forbidden.
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/device-tokens")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "device_id": "laptop-1", "device_name": "Laptop" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "D-3 promoted superadmin with viewer membership must not mint member device token"
    );

    kernel.dispose().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn login_rate_limiter_enforces_per_email_and_per_ip_limits_with_retry_after() {
    let dir = std::env::temp_dir().join(format!("agistack-pr1b-ratelim-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("cloud");
    let pm = PluginManager::new("cloud", &dir, kernel.clone(), Arc::new(NoopWasmJsExecutor));
    let mock = Arc::new(FastMockIdentityBackend::new());
    let identity = Arc::new(TenantUserStore::with_backend(mock));
    let state = ApiState::new("cloud", kernel.clone(), pm, identity)
        .with_require_auth(true)
        .with_jwt_secret(b"pr1b-rate-limit-secret-at-least-32-bytes".to_vec());
    let app = build_router(state, None);

    // 1. Per-email failed attempts: 10 failed logins from distinct IPs succeed with 401,
    //    then the 11th attempt for the same email returns 429 Too Many Requests with Retry-After.
    for i in 0..10u8 {
        let ip: SocketAddr = format!("198.51.100.{}:40000", i + 1).parse().unwrap();
        let resp = login_with_ip(&app, ip, "Victim@Acme.Test", "wrong-pass").await;
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "attempt {i} before threshold should return 401"
        );
    }
    let blocked_email = login_with_ip(
        &app,
        "198.51.100.99:40000".parse().unwrap(),
        "victim@acme.test",
        "CorrectPass123!",
    )
    .await;
    assert_eq!(
        blocked_email.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "11th login after 10 failures for same normalized email must return 429"
    );
    let retry_after: u64 = blocked_email
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .expect("429 response must include numeric Retry-After header");
    assert!(retry_after >= 1);

    // 2. Per-IP attempts: 30 attempts from one IP across distinct emails, then 31st returns 429.
    let spray_ip: SocketAddr = "203.0.113.7:50000".parse().unwrap();
    for i in 0..30usize {
        let resp = login_with_ip(&app, spray_ip, &format!("spray-{i}@acme.test"), "wrong").await;
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "per-IP attempt {i} before 30 threshold should return 401"
        );
    }
    let blocked_ip = login_with_ip(&app, spray_ip, "spray-31@acme.test", "CorrectPass123!").await;
    assert_eq!(
        blocked_ip.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "31st attempt from same IP within window must return 429"
    );
    assert!(blocked_ip.headers().get(header::RETRY_AFTER).is_some());

    kernel.dispose().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn login_per_ip_concurrency_limit_prevents_one_attacker_ip_from_starving_other_callers() {
    let dir = std::env::temp_dir().join(format!("agistack-pr1b-conc-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("cloud");
    let pm = PluginManager::new("cloud", &dir, kernel.clone(), Arc::new(NoopWasmJsExecutor));
    let mock = Arc::new(FastMockIdentityBackend::new());
    let identity = Arc::new(TenantUserStore::with_backend(
        Arc::clone(&mock) as Arc<dyn IdentityBackend>
    ));
    let state = ApiState::new("cloud", kernel.clone(), pm, identity)
        .with_require_auth(true)
        .with_jwt_secret(b"pr1b-concurrency-secret-at-least-32-bytes".to_vec());
    let app = build_router(state, None);

    let attacker_ip: SocketAddr = "192.0.2.55:41000".parse().unwrap();
    let victim_ip: SocketAddr = "192.0.2.88:42000".parse().unwrap();

    // Launch 2 slow in-flight logins from attacker_ip (filling attacker_ip's <=2 concurrency cap).
    let mut attacker_tasks = Vec::new();
    for i in 0..2 {
        let app_clone = app.clone();
        attacker_tasks.push(tokio::spawn(async move {
            login_with_ip(&app_clone, attacker_ip, &format!("slow-{i}@evil.test"), "x").await
        }));
    }
    // Wait until both slow logins have entered authenticate_user.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while mock.slow_entered.load(Ordering::SeqCst) < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for 2 attacker logins to enter backend"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Attacker's 3rd..10th concurrent requests MUST immediately get 429 (not consume global permits).
    let third = login_with_ip(&app, attacker_ip, "slow-3@evil.test", "x").await;
    assert_eq!(
        third.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "3rd concurrent login from same IP must return 429 instead of exhausting global pool"
    );
    assert!(third.headers().get(header::RETRY_AFTER).is_some());

    // Meanwhile a legitimate caller from a different IP STILL succeeds with 200 OK!
    let legit = login_with_ip(&app, victim_ip, "alice@acme.test", "CorrectPass123!").await;
    assert_eq!(
        legit.status(),
        StatusCode::OK,
        "legitimate caller from distinct IP must not be starved by attacker IP"
    );

    mock.release_slow();
    for task in attacker_tasks {
        let _ = task.await;
    }

    kernel.dispose().await;
    let _ = std::fs::remove_dir_all(&dir);
}
