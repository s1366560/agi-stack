//! PR-2A tests verifying HTTP 429 quota admission, commit on success, and release on error
//! across host-managed `Members`, `ApiKeys`, and `UiLeases` dimensions.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use agistack_plugins::PluginManager;
use agistack_runtime::{HostKernel, PrincipalContext};
use agistack_vault_auth::{TenantRole, TenantUserStore};
use async_trait::async_trait;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::governance::{
    ApiQuotaDimension, GovernanceDenial, TenantGovernanceGuard, VerifiedPrincipalAccess,
};
use crate::tests::NoopWasmJsExecutor;
use crate::{build_router, ApiState};

#[derive(Default)]
struct QuotaTracker {
    limits: BTreeMap<(String, u8), u64>,
    used: BTreeMap<(String, u8), u64>,
    active: BTreeMap<String, (String, u8, u64)>,
    committed: Vec<String>,
    released: Vec<String>,
    seq: u64,
    sessions: BTreeMap<String, (String, String)>,
}

fn dim_key(dim: ApiQuotaDimension) -> u8 {
    match dim {
        ApiQuotaDimension::Members => 1,
        ApiQuotaDimension::ApiKeys => 2,
        ApiQuotaDimension::UiLeases => 3,
    }
}

#[derive(Default)]
struct QuotaMockGuard {
    state: Mutex<QuotaTracker>,
}

impl QuotaMockGuard {
    fn set_limit(&self, tenant: &str, dim: ApiQuotaDimension, limit: u64) {
        self.state
            .lock()
            .unwrap()
            .limits
            .insert((tenant.to_string(), dim_key(dim)), limit);
    }

    fn set_used(&self, tenant: &str, dim: ApiQuotaDimension, used: u64) {
        self.state
            .lock()
            .unwrap()
            .used
            .insert((tenant.to_string(), dim_key(dim)), used);
    }

    fn counts(&self) -> (usize, usize, usize) {
        let g = self.state.lock().unwrap();
        (g.active.len(), g.committed.len(), g.released.len())
    }
}

#[async_trait]
impl TenantGovernanceGuard for QuotaMockGuard {
    async fn ensure_tenant_active(&self, _tenant_id: &str) -> Result<(), GovernanceDenial> {
        Ok(())
    }

    async fn record_login_session(
        &self,
        session_id: &str,
        user_id: &str,
        tenant_id: &str,
        _token_hash: &str,
        _expires_at_ms: i64,
    ) -> Result<(), GovernanceDenial> {
        self.state.lock().unwrap().sessions.insert(
            session_id.to_string(),
            (user_id.to_string(), tenant_id.to_string()),
        );
        Ok(())
    }

    async fn revoke_login_session(&self, session_id: &str) -> Result<bool, GovernanceDenial> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .sessions
            .remove(session_id)
            .is_some())
    }

    async fn verify_principal_access(
        &self,
        principal: &PrincipalContext,
        session_id: Option<&str>,
    ) -> Result<VerifiedPrincipalAccess, GovernanceDenial> {
        let g = self.state.lock().unwrap();
        if principal.auth_method == "jwt" {
            let ok = session_id
                .and_then(|sid| g.sessions.get(sid))
                .is_some_and(|(u, t)| u == &principal.user_id && t == &principal.tenant_id);
            if !ok {
                return Err(GovernanceDenial::SessionRevoked("revoked".into()));
            }
        }
        Ok(VerifiedPrincipalAccess {
            is_platform_superadmin: principal.role.eq_ignore_ascii_case("superadmin"),
        })
    }

    async fn reserve_api_quota(
        &self,
        tenant_id: &str,
        dimension: ApiQuotaDimension,
        amount: u64,
        _resource_ref: &str,
        _idempotency_key: &str,
    ) -> Result<Option<String>, GovernanceDenial> {
        let mut g = self.state.lock().unwrap();
        let dk = dim_key(dimension);
        let key = (tenant_id.to_string(), dk);
        let limit = g.limits.get(&key).copied();
        let base_used = g.used.get(&key).copied().unwrap_or(0);
        let in_flight: u64 = g
            .active
            .values()
            .filter(|(t, d, _)| t == tenant_id && *d == dk)
            .map(|(_, _, a)| *a)
            .sum();
        if let Some(cap) = limit {
            if base_used.saturating_add(in_flight).saturating_add(amount) > cap {
                return Err(GovernanceDenial::QuotaExceeded(format!(
                    "quota exceeded for {dimension:?} (limit {cap})"
                )));
            }
        }
        g.seq += 1;
        let id = format!("res-{}", g.seq);
        g.active
            .insert(id.clone(), (tenant_id.to_string(), dk, amount));
        Ok(Some(id))
    }

    async fn commit_api_quota(&self, reservation_id: &str) -> Result<(), GovernanceDenial> {
        let mut g = self.state.lock().unwrap();
        if let Some((tenant, dk, amt)) = g.active.remove(reservation_id) {
            *g.used.entry((tenant, dk)).or_insert(0) += amt;
            g.committed.push(reservation_id.to_string());
        }
        Ok(())
    }

    async fn release_api_quota(&self, reservation_id: &str) {
        let mut g = self.state.lock().unwrap();
        if g.active.remove(reservation_id).is_some() {
            g.released.push(reservation_id.to_string());
        }
    }
}

async fn json_body(resp: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn post_json(
    app: &axum::Router,
    uri: &str,
    bearer: Option<&str>,
    body: Value,
) -> axum::response::Response {
    let mut builder = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(tok) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
    }
    app.clone()
        .oneshot(builder.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn members_and_api_keys_quotas_enforce_429_commit_on_success_and_release_on_error() {
    let dir = std::env::temp_dir().join(format!("agistack-pr2a-api-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("cloud");
    let pm = PluginManager::new("cloud", &dir, kernel.clone(), Arc::new(NoopWasmJsExecutor));
    let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());
    identity.ensure_tenant("acme", "Acme").unwrap();
    identity.ensure_tenant("other", "Other").unwrap();
    let _owner = identity
        .create_user(
            "owner@acme.test",
            "Owner",
            "Pass1234!",
            "acme",
            TenantRole::Superadmin,
        )
        .unwrap();
    let external = identity
        .create_user(
            "ext@other.test",
            "External",
            "Pass1234!",
            "other",
            TenantRole::Member,
        )
        .unwrap();

    let guard = Arc::new(QuotaMockGuard::default());
    // Owner already occupies 1 member slot; allow 2 total members and 2 total api keys.
    guard.set_used("acme", ApiQuotaDimension::Members, 1);
    guard.set_limit("acme", ApiQuotaDimension::Members, 2);
    guard.set_limit("acme", ApiQuotaDimension::ApiKeys, 2);

    let state = ApiState::new("cloud", kernel, pm, identity)
        .with_require_auth(true)
        .with_jwt_secret(b"pr2a-api-quota-secret-key-at-least-32-bytes".to_vec())
        .with_governance_guard(Arc::clone(&guard) as Arc<dyn TenantGovernanceGuard>);
    let app = build_router(state, None);

    let login_resp = post_json(
        &app,
        "/api/v1/auth/login",
        None,
        json!({
            "email": "owner@acme.test",
            "password": "Pass1234!",
            "tenant_id": "acme"
        }),
    )
    .await;
    assert_eq!(login_resp.status(), StatusCode::OK);
    let jwt = json_body(login_resp).await["token"]
        .as_str()
        .unwrap()
        .to_string();

    // 1. Creating second member in acme succeeds and commits reservation.
    let ok_user = post_json(
        &app,
        "/api/v1/users",
        Some(&jwt),
        json!({
            "email": "bob@acme.test",
            "display_name": "Bob",
            "password": "Password123!",
            "tenant_id": "acme",
            "role": "member"
        }),
    )
    .await;
    assert_eq!(ok_user.status(), StatusCode::OK);
    let bob_id = json_body(ok_user).await["user"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(guard.counts(), (0, 1, 0));

    // 2. Creating third member hits Members cap -> 429 quota_exceeded.
    let capped_user = post_json(
        &app,
        "/api/v1/users",
        Some(&jwt),
        json!({
            "email": "charlie@acme.test",
            "display_name": "Charlie",
            "password": "Password123!",
            "tenant_id": "acme",
            "role": "member"
        }),
    )
    .await;
    assert_eq!(capped_user.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(json_body(capped_user).await["error"], "quota_exceeded");

    // 3. Assigning a brand-new membership for `external` hits Members cap -> 429.
    let capped_assign = post_json(
        &app,
        "/api/v1/tenants/acme/members",
        Some(&jwt),
        json!({ "user_id": external.0.id, "role": "member" }),
    )
    .await;
    assert_eq!(capped_assign.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(json_body(capped_assign).await["error"], "quota_exceeded");

    // 4. Updating role of an EXISTING member does NOT consume a new Members slot -> 200.
    let update_existing = post_json(
        &app,
        "/api/v1/tenants/acme/members",
        Some(&jwt),
        json!({ "user_id": bob_id, "role": "admin" }),
    )
    .await;
    assert_eq!(update_existing.status(), StatusCode::OK);

    // 5. Duplicate email creation error releases the reserved Members slot when room exists.
    guard.set_limit("acme", ApiQuotaDimension::Members, 3);
    let dup_user = post_json(
        &app,
        "/api/v1/users",
        Some(&jwt),
        json!({
            "email": "bob@acme.test",
            "display_name": "Bob Dup",
            "password": "Password123!",
            "tenant_id": "acme",
            "role": "member"
        }),
    )
    .await;
    assert_eq!(dup_user.status(), StatusCode::BAD_REQUEST);
    assert_eq!(guard.counts(), (0, 1, 1));

    // 6. ApiKeys quota covers both `POST /api/v1/auth/api-keys` and `POST /api/v1/auth/device-tokens`.
    let key1 = post_json(
        &app,
        "/api/v1/auth/api-keys",
        Some(&jwt),
        json!({ "label": "k1", "role": "member" }),
    )
    .await;
    assert_eq!(key1.status(), StatusCode::OK);

    let dev1 = post_json(
        &app,
        "/api/v1/auth/device-tokens",
        Some(&jwt),
        json!({ "device_id": "dev-1", "device_name": "Laptop" }),
    )
    .await;
    assert_eq!(dev1.status(), StatusCode::OK);
    assert_eq!(guard.counts(), (0, 3, 1));

    // Third key/device token is rejected with 429 quota_exceeded.
    let key2 = post_json(
        &app,
        "/api/v1/auth/api-keys",
        Some(&jwt),
        json!({ "label": "k2", "role": "member" }),
    )
    .await;
    assert_eq!(key2.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(json_body(key2).await["error"], "quota_exceeded");

    let dev2 = post_json(
        &app,
        "/api/v1/auth/device-tokens",
        Some(&jwt),
        json!({ "device_id": "dev-2", "device_name": "Desktop" }),
    )
    .await;
    assert_eq!(dev2.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(json_body(dev2).await["error"], "quota_exceeded");
}

#[tokio::test]
async fn ui_leases_acquire_enforces_429_and_releases_on_invalid_plugin() {
    let dir = std::env::temp_dir().join(format!("agistack-pr2a-ui-{}", uuid::Uuid::new_v4()));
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
            TenantRole::Owner,
        )
        .unwrap();

    let guard = Arc::new(QuotaMockGuard::default());
    guard.set_limit("acme", ApiQuotaDimension::UiLeases, 1);

    let state = ApiState::new("cloud", kernel, pm, identity)
        .with_require_auth(true)
        .with_jwt_secret(b"pr2a-ui-quota-secret-key-at-least-32-bytes".to_vec())
        .with_governance_guard(Arc::clone(&guard) as Arc<dyn TenantGovernanceGuard>);
    let app = build_router(state, None);

    let login_resp = post_json(
        &app,
        "/api/v1/auth/login",
        None,
        json!({
            "email": "alice@acme.test",
            "password": "Pass1234!",
            "tenant_id": "acme"
        }),
    )
    .await;
    let jwt = json_body(login_resp).await["token"]
        .as_str()
        .unwrap()
        .to_string();

    // 1. Acquire on non-existent plugin reserves then releases on error (does not leak quota).
    let missing = post_json(
        &app,
        "/api/v1/ui/leases",
        Some(&jwt),
        json!({
            "plugin_id": "missing.panel",
            "scope": "tab-1",
            "entry": "/api/v1/plugins/missing.panel/assets/index.mjs?rev=1"
        }),
    )
    .await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert_eq!(guard.counts(), (0, 0, 1));

    // 2. When UiLeases usage is at cap, acquiring a brand-new lease returns 429 quota_exceeded.
    guard.set_used("acme", ApiQuotaDimension::UiLeases, 1);
    let capped = post_json(
        &app,
        "/api/v1/ui/leases",
        Some(&jwt),
        json!({
            "plugin_id": "missing.panel",
            "scope": "tab-2",
            "entry": "/api/v1/plugins/missing.panel/assets/index.mjs?rev=1"
        }),
    )
    .await;
    assert_eq!(capped.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(json_body(capped).await["error"], "quota_exceeded");

    // 3. Renewal request (`expected_lease_id: Some(...)`) bypasses new-lease UiLeases reservation.
    let renewal = post_json(
        &app,
        "/api/v1/ui/leases",
        Some(&jwt),
        json!({
            "plugin_id": "missing.panel",
            "scope": "tab-2",
            "entry": "/api/v1/plugins/missing.panel/assets/index.mjs?rev=1",
            "expected_lease_id": "existing-lease-id"
        }),
    )
    .await;
    assert_eq!(renewal.status(), StatusCode::NOT_FOUND);
}
