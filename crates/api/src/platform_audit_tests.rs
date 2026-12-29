//! TDD tests verifying Host platform audit wiring across auth, admin, network policy,
//! and plugin lifecycle write routes, strict secret redaction, and non-fatal sink error handling.

use std::sync::{Arc, Mutex};

use agistack_plugins::PluginManager;
use agistack_runtime::{
    route_handler, DeclaredPermission, HostKernel, PluginFactory, PluginHttpResponse,
    PluginManifestV2, PluginRouteSpec, PluginRuntimeKind, RouteAuthMode, RuntimeResult,
    ScopedHostApi, ZeroPrivilegePlugin,
};
use agistack_vault_auth::{TenantRole, TenantUserStore};
use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use super::*;
use crate::routes::build_router;
use crate::state::ApiState;
use crate::tests::NoopWasmJsExecutor;

#[derive(Default, Clone)]
struct RecordingAuditSink {
    events: Arc<Mutex<Vec<HostPlatformAuditEvent>>>,
    fail_writes: bool,
}

impl RecordingAuditSink {
    fn events(&self) -> Vec<HostPlatformAuditEvent> {
        self.events.lock().unwrap().clone()
    }
}

#[async_trait]
impl HostPlatformAuditSink for RecordingAuditSink {
    async fn record(&self, event: HostPlatformAuditEvent) -> Result<(), String> {
        if self.fail_writes {
            return Err("simulated transient pg write failure".into());
        }
        self.events.lock().unwrap().push(event);
        Ok(())
    }
}

struct AuditTestPlugin;

impl AuditTestPlugin {
    fn manifest() -> PluginManifestV2 {
        let mut m = PluginManifestV2::new(
            "demo.audited",
            "Demo Audited",
            "1.0.0",
            PluginRuntimeKind::NativeModule,
        );
        m.permissions.required = vec!["route:register:/ping".into()];
        m.permissions.declares.push(DeclaredPermission {
            id: "demo.audited:read".into(),
            description: "Ping".into(),
            default_roles: vec!["owner".into(), "admin".into(), "member".into()],
        });
        m.routes.push(PluginRouteSpec {
            response_mode: Default::default(),
            method: "GET".into(),
            path: "/ping".into(),
            auth: RouteAuthMode::Required,
            permission: Some("demo.audited:read".into()),
            description: "Ping".into(),
            request_schema: None,
            response_schema: None,
        });
        m
    }
}

#[async_trait]
impl ZeroPrivilegePlugin for AuditTestPlugin {
    fn manifest(&self) -> PluginManifestV2 {
        Self::manifest()
    }
    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        host.routes_register(
            "GET",
            "/ping",
            route_handler(|_| async move { PluginHttpResponse::ok_json(&json!({"ok": true})) }),
        )?;
        Ok(())
    }
}

struct AuditTestFactory;
impl PluginFactory for AuditTestFactory {
    fn manifest(&self) -> PluginManifestV2 {
        AuditTestPlugin::manifest()
    }
    fn build(&self) -> Arc<dyn ZeroPrivilegePlugin> {
        Arc::new(AuditTestPlugin)
    }
}

async fn setup_cloud_app(
    sink: Arc<RecordingAuditSink>,
) -> (axum::Router, Arc<TenantUserStore>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("agistack-audit-test-{}", Uuid::new_v4()));
    let kernel = HostKernel::new("cloud");
    let pm = PluginManager::new("cloud", &dir, kernel.clone(), Arc::new(NoopWasmJsExecutor));
    pm.register_native_plugin(Arc::new(AuditTestFactory));
    pm.bootstrap_all(&["demo.audited".into()]).await;

    let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());
    identity.ensure_tenant("acme", "Acme").unwrap();
    identity
        .create_user(
            "super@acme.io",
            "Super Admin",
            "SuperSecretPass!99",
            "acme",
            TenantRole::Superadmin,
        )
        .unwrap();
    let (member, _) = identity
        .create_user(
            "member@acme.io",
            "Regular Member",
            "MemberPass!88",
            "acme",
            TenantRole::Member,
        )
        .unwrap();
    let _ = member;

    let state = ApiState::new("cloud", kernel, pm, Arc::clone(&identity))
        .with_require_auth(true)
        .with_jwt_secret(b"audit-test-jwt-secret-0123456789ab".to_vec())
        .with_platform_audit(sink);
    let app = build_router(state, None);
    (app, identity, dir)
}

async fn body_json(resp: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(resp.into_body(), 256 * 1024)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

#[tokio::test]
async fn host_auth_admin_network_and_plugin_write_routes_emit_redacted_audit_events() {
    let sink = Arc::new(RecordingAuditSink::default());
    let (app, _identity, dir) = setup_cloud_app(Arc::clone(&sink)).await;

    // 1. Denied login records auth.login (Denied) without leaking password.
    let bad_login = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/login")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"email":"super@acme.io","password":"WRONG_PASSWORD_LEAK_CHECK","tenant_id":"acme"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_login.status(), StatusCode::UNAUTHORIZED);

    // 2. Allowed login records auth.login (Allowed) without leaking password or JWT token.
    let ok_login = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/login")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"email":"super@acme.io","password":"SuperSecretPass!99","tenant_id":"acme"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_login.status(), StatusCode::OK);
    let login_body = body_json(ok_login).await;
    let jwt = login_body["token"].as_str().unwrap().to_string();

    // 3. Create + revoke API key (must never leak plaintext_key).
    let mint_key = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/api-keys")
                .header("authorization", format!("Bearer {jwt}"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"label":"ci-bot","role":"member"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mint_key.status(), StatusCode::OK);
    let key_body = body_json(mint_key).await;
    let key_id = key_body["key_id"].as_str().unwrap().to_string();
    let plaintext_key = key_body["plaintext_key"].as_str().unwrap().to_string();

    let revoke_key = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/v1/auth/api-keys/{key_id}"))
                .header("authorization", format!("Bearer {jwt}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(revoke_key.status(), StatusCode::OK);

    // 4. Create + revoke device token (must never leak plaintext device token).
    let mint_dev = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/device-tokens")
                .header("authorization", format!("Bearer {jwt}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"device_id":"dev-mac-1","device_name":"MacBook"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mint_dev.status(), StatusCode::OK);
    let dev_body = body_json(mint_dev).await;
    let dev_key_id = dev_body["key_id"].as_str().unwrap().to_string();
    let dev_token = dev_body["token"].as_str().unwrap().to_string();

    let revoke_dev = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/v1/auth/device-tokens/{dev_key_id}"))
                .header("authorization", format!("Bearer {jwt}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(revoke_dev.status(), StatusCode::OK);

    // 5. Admin tenant create, user create (no password leak!), membership assign, event publish.
    let create_t = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/tenants")
                .header("authorization", format!("Bearer {jwt}"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"id":"beta","name":"Beta Corp"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_t.status(), StatusCode::OK);

    let create_u = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/users")
                .header("authorization", format!("Bearer {jwt}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"email":"new@beta.io","display_name":"New User","password":"UltraSecretUserPass!77","tenant_id":"beta","role":"member"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_u.status(), StatusCode::OK);
    let created_uid = body_json(create_u).await["user"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let assign_m = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/tenants/beta/members")
                .header("authorization", format!("Bearer {jwt}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "user_id": created_uid, "role": "admin" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(assign_m.status(), StatusCode::OK);

    let pub_ev = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/events/publish")
                .header("authorization", format!("Bearer {jwt}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"topic":"host.test.notice","payload":{"token":"should-be-redacted"}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pub_ev.status(), StatusCode::OK);

    // 6. Network policy update & test (strip credentials/query from audited URL).
    let np_get = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/security/network-policy")
                .header("authorization", format!("Bearer {jwt}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(np_get.status(), StatusCode::OK);
    let np_cur = body_json(np_get).await;
    let mut np_policy = np_cur["policy"].clone();
    np_policy["allow_private_ips"] = Value::Bool(false);
    let np_update = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/v1/security/network-policy")
                .header("authorization", format!("Bearer {jwt}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "revision": np_cur["revision"],
                        "policy": np_policy,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(np_update.status(), StatusCode::OK);

    let np_test = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/security/network-policy/test")
                .header("authorization", format!("Bearer {jwt}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"url":"https://user:SECRET_BASIC@example.com/hook?api_key=QUERY_SECRET_XYZ"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(np_test.status(), StatusCode::OK);

    // 7. Plugin lifecycle: disable, enable, permissions update, config update, uninstall attempt.
    let dis = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/plugins/demo.audited/toggle")
                .header("authorization", format!("Bearer {jwt}"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"enabled":false}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dis.status(), StatusCode::OK);

    let en = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/plugins/demo.audited/toggle")
                .header("authorization", format!("Bearer {jwt}"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"enabled":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(en.status(), StatusCode::OK);

    let perms = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/v1/plugins/demo.audited/permissions")
                .header("authorization", format!("Bearer {jwt}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"granted_permissions":["route:register:/ping"]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(perms.status(), StatusCode::OK);

    let cfg = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/v1/plugins/demo.audited/config")
                .header("authorization", format!("Bearer {jwt}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"config":{"api_key":"PLUGIN_SECRET_KEY_123","mode":"fast"}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let _ = cfg.status();

    let uninst = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/v1/plugins/demo.audited")
                .header("authorization", format!("Bearer {jwt}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let _ = uninst.status();

    // 8. Logout records auth.logout.
    let logout = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/logout")
                .header("authorization", format!("Bearer {jwt}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(logout.status(), StatusCode::OK);

    let events = sink.events();
    let actions: Vec<(&str, HostAuditOutcome)> = events
        .iter()
        .map(|e| (e.action.as_str(), e.outcome))
        .collect();

    for expected in [
        ("auth.login", HostAuditOutcome::Denied),
        ("auth.login", HostAuditOutcome::Allowed),
        ("auth.api_key.create", HostAuditOutcome::Allowed),
        ("auth.api_key.revoke", HostAuditOutcome::Allowed),
        ("auth.device_token.create", HostAuditOutcome::Allowed),
        ("auth.device_token.revoke", HostAuditOutcome::Allowed),
        ("admin.tenant.create", HostAuditOutcome::Allowed),
        ("admin.user.create", HostAuditOutcome::Allowed),
        ("admin.membership.assign", HostAuditOutcome::Allowed),
        ("admin.event.publish", HostAuditOutcome::Allowed),
        ("admin.network_policy.update", HostAuditOutcome::Allowed),
        ("admin.network_policy.test", HostAuditOutcome::Allowed),
        ("plugin.disable", HostAuditOutcome::Allowed),
        ("plugin.enable", HostAuditOutcome::Allowed),
        ("plugin.permissions.update", HostAuditOutcome::Allowed),
        ("auth.logout", HostAuditOutcome::Allowed),
    ] {
        assert!(
            actions.contains(&expected),
            "missing expected audit event {expected:?}; recorded: {actions:?}"
        );
    }
    assert!(
        events.iter().any(|e| e.action == "plugin.settings.update"),
        "expected plugin.settings.update event"
    );
    assert!(
        events.iter().any(|e| e.action == "plugin.uninstall"),
        "expected plugin.uninstall event"
    );

    let pub_ev_audit = events
        .iter()
        .find(|e| e.action == "admin.event.publish")
        .expect("expected admin.event.publish event");
    assert_eq!(pub_ev_audit.summary["topic"], "host.test.notice");
    assert_eq!(pub_ev_audit.summary["payload_keys"], json!(["token"]));
    assert!(
        pub_ev_audit.summary["payload_bytes"].as_u64().unwrap_or(0) > 0,
        "expected numeric payload_bytes in admin.event.publish summary"
    );
    assert!(
        pub_ev_audit.summary.get("payload").is_none(),
        "admin.event.publish summary must not embed raw payload"
    );

    // Every single event must have a non-empty trace_id and ZERO leaked secrets!
    let serialized = format!("{events:?}");
    for secret in [
        "WRONG_PASSWORD_LEAK_CHECK",
        "SuperSecretPass!99",
        "UltraSecretUserPass!77",
        "SECRET_BASIC",
        "QUERY_SECRET_XYZ",
        "PLUGIN_SECRET_KEY_123",
        "should-be-redacted",
        &jwt,
        &plaintext_key,
        &dev_token,
    ] {
        assert!(
            !serialized.contains(secret),
            "audit trail leaked sensitive value '{secret}'"
        );
    }
    assert!(events.iter().all(|e| !e.trace_id.trim().is_empty()));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn redact_host_audit_json_normalizes_hyphenated_and_auth_secret_keys() {
    let input = json!({
        "x-api-key": "KEY-HYPHEN-SECRET",
        "private-key": "PRIV-HYPHEN-SECRET",
        "access-key": "ACCESS-HYPHEN-SECRET",
        "bearer": "BEARER-SECRET",
        "passphrase": "PASS-PHRASE-SECRET",
        "nested": {
            "X-API-KEY": "UPPER-HYPHEN-SECRET",
            "display-name": "safe-value"
        },
        "items": [
            { "access-key-id": "NESTED-ARRAY-SECRET", "label": "ok" }
        ]
    });
    let redacted = redact_host_audit_json(&input);
    let dumped = serde_json::to_string(&redacted).unwrap();
    for secret in [
        "KEY-HYPHEN-SECRET",
        "PRIV-HYPHEN-SECRET",
        "ACCESS-HYPHEN-SECRET",
        "BEARER-SECRET",
        "PASS-PHRASE-SECRET",
        "UPPER-HYPHEN-SECRET",
        "NESTED-ARRAY-SECRET",
    ] {
        assert!(
            !dumped.contains(secret),
            "redact_host_audit_json failed to scrub '{secret}': {dumped}"
        );
    }
    assert_eq!(redacted["x-api-key"], "[REDACTED]");
    assert_eq!(redacted["private-key"], "[REDACTED]");
    assert_eq!(redacted["access-key"], "[REDACTED]");
    assert_eq!(redacted["bearer"], "[REDACTED]");
    assert_eq!(redacted["passphrase"], "[REDACTED]");
    assert_eq!(redacted["nested"]["X-API-KEY"], "[REDACTED]");
    assert_eq!(redacted["nested"]["display-name"], "safe-value");
    assert_eq!(redacted["items"][0]["access-key-id"], "[REDACTED]");
    assert_eq!(redacted["items"][0]["label"], "ok");
}

#[tokio::test]
async fn transient_audit_sink_failure_does_not_fail_host_write_request() {
    let sink = Arc::new(RecordingAuditSink {
        events: Arc::new(Mutex::new(Vec::new())),
        fail_writes: true,
    });
    let (app, _identity, dir) = setup_cloud_app(sink).await;

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/login")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"email":"super@acme.io","password":"SuperSecretPass!99","tenant_id":"acme"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = std::fs::remove_dir_all(&dir);
}
