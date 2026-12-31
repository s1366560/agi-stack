//! Disposable PostgreSQL 16 side-by-side parity tests for Program C PR-2B:
//! 1. `PlatformAuditStore::query` LIKE wildcard escaping (`_`, `%`, `\`) matches InMemory literally.
//! 2. `PlatformAuthStore`:
//!    - `list_users(Some(tid))` never leaks cross-tenant memberships while preserving `platform_role`
//!      (including legacy `memberships.role = 'superadmin'` and explicit revoked `platform_role_bindings`).
//!    - `update_user` updates atomically in one transaction and revokes sessions when deactivated.
//!    - `remove_membership` atomically deletes membership and revokes BOTH active `user_sessions`
//!      AND active `api_keys` in that tenant only (sibling tenant credentials remain active).
//!    - `update_tenant` preserves `suspended_at_ms` across non-active transitions and clears on `Active`.
//!    - Tenant summary counts (`member_count`, `active_api_key_count`, `session_count`) match identically.
//! 3. `ExternalResourceStore`:
//!    - Identical input validation on `upsert_provider`, `upsert_templates`, `upsert_instance`
//!      (new vs heartbeat), and `record_webhook_receipt`.
//!    - Identical `FreshnessState` (`Unknown` -> `Fresh` -> `Stale` past `PROVIDER_FRESHNESS_STALE_MS`).
//!    - Identical `delete_provider` cascade removal of templates, instances, and webhook receipts.

use std::future::Future;

use agistack_admin_contracts::{
    AdminApiKeyDto, AdminApiKeyStatus, AdminTenantStatus, ExternalProviderKind,
    ExternalTemplateDto, FreshnessState, PlatformAuditAccessKind, PlatformAuditOutcome,
    PlatformRoleDto, SandboxAttributionStatus,
};
use agistack_saas_governance::{
    default_capabilities_for_kind, default_limitations_note, now_ms, AuditQueryFilter,
    ExternalResourceStore, GovernanceError, InMemoryExternalResourceStore,
    InMemoryPlatformAuditStore, InMemoryPlatformAuthStore, NewAuditEvent, PgExternalResourceStore,
    PgPlatformAuditStore, PgPlatformAuthStore, PlatformAuditStore, PlatformAuthStore,
    RecordWebhookInput, UpsertProviderInput, UpsertSandboxInstanceInput,
    PROVIDER_FRESHNESS_STALE_MS,
};
use serde_json::json;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

const ALL_MIGRATIONS: &[&str] = &[
    include_str!("../../storage-pg/migrations/0001_initial_schema.sql"),
    include_str!("../../storage-pg/migrations/0002_tenant_isolation_and_checkpoints.sql"),
    include_str!("../../storage-pg/migrations/0003_scoped_journal.sql"),
    include_str!("../../storage-pg/migrations/0004_session_visibility.sql"),
    include_str!("../../storage-pg/migrations/0005_peer_approval_due.sql"),
    include_str!("../../storage-pg/migrations/0006_session_workspace_binding.sql"),
    include_str!("../../storage-pg/migrations/0007_session_documents.sql"),
    include_str!("../../storage-pg/migrations/0008_session_document_bindings.sql"),
    include_str!("../../storage-pg/migrations/0009_workflow_policy_admission.sql"),
    include_str!("../../storage-pg/migrations/0010_policy_publication.sql"),
    include_str!("../../storage-pg/migrations/0011_durable_inbox.sql"),
    include_str!("../../storage-pg/migrations/0012_cloud_shared_state.sql"),
    include_str!("../../storage-pg/migrations/0013_cloud_multi_replica_state.sql"),
    include_str!("../../storage-pg/migrations/0014_saas_admin_governance.sql"),
    include_str!("../../storage-pg/migrations/0015_external_resources.sql"),
    include_str!("../../storage-pg/migrations/0016_cloud_plugin_registry.sql"),
    include_str!("../../storage-pg/migrations/0017_cloud_seed_installations.sql"),
    include_str!("../../storage-pg/migrations/0018_saas_governance_hardening.sql"),
    include_str!("../../storage-pg/migrations/0019_cloud_agent_workspaces.sql"),
    include_str!("../../storage-pg/migrations/0020_saas_i18n_preferences.sql"),
];

async fn migrated_pool(base_url: &str, schema: &str) -> PgPool {
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect(base_url)
        .await
        .expect("connect base TEST_DATABASE_URL");
    sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .execute(&admin)
        .await
        .expect("drop schema");
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .expect("create schema");
    admin.close().await;

    let schema_owned = schema.to_string();
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .after_connect(move |conn, _meta| {
            let s = schema_owned.clone();
            Box::pin(async move {
                sqlx::query(&format!("SET search_path TO {s}, public"))
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(base_url)
        .await
        .expect("connect schema pool");
    for sql in ALL_MIGRATIONS {
        sqlx::raw_sql(sql)
            .execute(&pool)
            .await
            .expect("apply migration");
    }
    pool
}

fn db_url() -> Option<String> {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("DATABASE_URL")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
}

fn sample_event(action: &str) -> NewAuditEvent {
    NewAuditEvent {
        trace_id: format!("tr-{}", uuid::Uuid::new_v4().simple()),
        actor_user_id: "usr-admin".into(),
        actor_role: "superadmin".into(),
        actor_tenant_id: "default".into(),
        target_tenant_id: Some("tenant-a".into()),
        action: action.into(),
        resource_type: "tenant".into(),
        resource_id: "tenant-a".into(),
        access_kind: PlatformAuditAccessKind::Write,
        outcome: PlatformAuditOutcome::Allowed,
        reason: None,
        summary: json!({
            "password": "leaked-password",
            "cookie": "session=secret",
            "jwt": "eyJ.secret.sig",
            "plaintext": "as_sk_plain",
            "credential": "cred-secret",
            "ok": true,
        }),
    }
}

async fn run_audit_like_parity<S: PlatformAuditStore>(store: &S) {
    for action in [
        "tenant_suspend",
        "tenantXsuspend",
        "quota.100%_cap",
        "quota.100000_cap",
        r"path\literal",
        "pathXliteral",
    ] {
        let saved = store.record(sample_event(action)).await.unwrap();
        let serialized = serde_json::to_string(&saved.summary).unwrap();
        for secret in [
            "leaked-password",
            "session=secret",
            "eyJ.secret.sig",
            "as_sk_plain",
            "cred-secret",
        ] {
            assert!(
                !serialized.contains(secret),
                "audit store failed to redact '{secret}'"
            );
        }
    }

    let check = |pattern: &str, expected: &[&str]| {
        let pat = pattern.to_string();
        let f = AuditQueryFilter {
            action: Some(pat.clone()),
            limit: 50,
            ..Default::default()
        };
        let exp: Vec<String> = expected.iter().map(|s| (*s).to_string()).collect();
        async move {
            let (rows, total) = store.query(&f).await.unwrap();
            let got: Vec<String> = rows.into_iter().map(|r| r.action).collect();
            assert_eq!(total as usize, exp.len(), "total mismatch for '{pat}'");
            assert_eq!(got, exp, "rows mismatch for '{pat}'");
        }
    };

    check("tenant_suspend", &["tenant_suspend"]).await;
    check("100%", &["quota.100%_cap"]).await;
    check(r"path\literal", &[r"path\literal"]).await;
    check("%", &["quota.100%_cap"]).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL pointing to PostgreSQL"]
async fn pg_and_in_memory_platform_audit_like_escaping_and_redaction_match() {
    let Some(url) = db_url() else {
        return;
    };
    let pool = migrated_pool(&url, "pr2b_audit_parity").await;
    let pg = PgPlatformAuditStore::new(pool);
    let mem = InMemoryPlatformAuditStore::new();

    run_audit_like_parity(&mem).await;
    run_audit_like_parity(&pg).await;
}

#[derive(Debug, PartialEq, Eq)]
struct AuthParitySnapshot {
    scoped_user_a_tenants: Vec<String>,
    scoped_user_a_platform_role: Option<PlatformRoleDto>,
    revoked_superadmin_role: Option<PlatformRoleDto>,
    deactivated_active_flag: bool,
    deactivated_session_active: bool,
    removed_membership_deleted: bool,
    removed_tenant_session_active: bool,
    removed_tenant_keys: usize,
    sibling_tenant_session_active: bool,
    sibling_tenant_keys: usize,
    suspended_ts_preserved: bool,
    reactivated_ts_cleared: bool,
    summary_counts: (u64, u64, u64),
}

async fn run_auth_parity<S, F, Fut>(store: &S, seed_key: F) -> AuthParitySnapshot
where
    S: PlatformAuthStore,
    F: Fn(String, String, String, i64) -> Fut,
    Fut: Future<Output = ()>,
{
    store.create_tenant("ta", "Tenant A", "pro").await.unwrap();
    store.create_tenant("tb", "Tenant B", "pro").await.unwrap();

    // User 1 is a legacy superadmin in `tb` AND regular member in `ta`.
    let u1 = store
        .create_user("u1@acme.io", "User One", "StrongPass123!", "ta", "member")
        .await
        .unwrap();
    store
        .assign_membership("tb", &u1.id, "superadmin")
        .await
        .unwrap();

    // User 2 is a legacy superadmin in `ta` whose explicit platform_role_binding is revoked.
    let u2 = store
        .create_user(
            "u2@acme.io",
            "User Two",
            "StrongPass123!",
            "ta",
            "superadmin",
        )
        .await
        .unwrap();
    store
        .set_platform_role(&u2.id, PlatformRoleDto::PlatformSuperadmin, vec![], "root")
        .await
        .unwrap();
    assert!(store.revoke_platform_role(&u2.id).await.unwrap());

    // `list_users(Some("ta"))` MUST NOT leak u1's `tb` membership, yet MUST preserve u1's
    // legacy `PlatformSuperadmin` role and u2's revoked `None` role.
    let ta_users = store.list_users(Some("ta")).await.unwrap();
    let u1_scoped = ta_users.iter().find(|u| u.id == u1.id).unwrap();
    let u2_scoped = ta_users.iter().find(|u| u.id == u2.id).unwrap();
    let scoped_user_a_tenants: Vec<String> = u1_scoped
        .memberships
        .iter()
        .map(|m| m.tenant_id.clone())
        .collect();
    let scoped_user_a_platform_role = u1_scoped.platform_role;
    let revoked_superadmin_role = u2_scoped.platform_role;

    // Create sessions and API keys for u1 in BOTH `ta` and `tb`, and a session for u2 in `ta`.
    let now = now_ms();
    let future = now + 3_600_000;
    let s1_ta = store
        .create_session(&u1.id, "ta", "tok-u1-ta", future)
        .await
        .unwrap();
    let s1_tb = store
        .create_session(&u1.id, "tb", "tok-u1-tb", future)
        .await
        .unwrap();
    let s2_ta = store
        .create_session(&u2.id, "ta", "tok-u2-ta", future)
        .await
        .unwrap();
    seed_key("k1-ta".into(), "ta".into(), u1.id.clone(), now).await;
    seed_key("k1-tb".into(), "tb".into(), u1.id.clone(), now).await;

    // Tenant `ta` summary counts before mutations: 2 members, 1 active key, 0 agent sessions.
    let ta_summary = store.get_tenant("ta").await.unwrap().unwrap();
    let summary_counts = (
        ta_summary.member_count,
        ta_summary.active_api_key_count,
        ta_summary.session_count,
    );

    // Removing u1 from `ta` MUST atomically revoke u1's `ta` session & `ta` API key,
    // leaving u1's `tb` session & `tb` API key intact.
    let removed_membership_deleted = store.remove_membership("ta", &u1.id).await.unwrap();
    let removed_tenant_session_active = store.is_session_active(&s1_ta.session_id).await.unwrap();
    let sibling_tenant_session_active = store.is_session_active(&s1_tb.session_id).await.unwrap();
    let ta_after = store.get_tenant("ta").await.unwrap().unwrap();
    let tb_after = store.get_tenant("tb").await.unwrap().unwrap();
    let removed_tenant_keys = ta_after.active_api_key_count as usize;
    let sibling_tenant_keys = tb_after.active_api_key_count as usize;

    // Deactivating u2 via `update_user` MUST return updated DTO and revoke u2's sessions atomically.
    let updated_u2 = store
        .update_user(&u2.id, Some("User Two Disabled"), Some(false))
        .await
        .unwrap();
    assert_eq!(updated_u2.display_name, "User Two Disabled");
    assert!(matches!(
        store.update_user("nonexistent-user", Some("x"), None).await,
        Err(GovernanceError::NotFound(_))
    ));
    let deactivated_session_active = store.is_session_active(&s2_ta.session_id).await.unwrap();

    // `suspended_at_ms` lifecycle parity: Suspended sets timestamp, Deprovisioning preserves it,
    // Active clears it.
    let susp = store
        .update_tenant("ta", None, None, Some(AdminTenantStatus::Suspended))
        .await
        .unwrap();
    let t_susp = susp.suspended_at_ms.expect("suspended_at_ms must be set");
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let deprov = store
        .update_tenant("ta", None, None, Some(AdminTenantStatus::Deprovisioning))
        .await
        .unwrap();
    let suspended_ts_preserved = deprov.suspended_at_ms == Some(t_susp);
    let react = store
        .update_tenant("ta", None, None, Some(AdminTenantStatus::Active))
        .await
        .unwrap();
    let reactivated_ts_cleared = react.suspended_at_ms.is_none();

    AuthParitySnapshot {
        scoped_user_a_tenants,
        scoped_user_a_platform_role,
        revoked_superadmin_role,
        deactivated_active_flag: updated_u2.is_active,
        deactivated_session_active,
        removed_membership_deleted,
        removed_tenant_session_active,
        removed_tenant_keys,
        sibling_tenant_session_active,
        sibling_tenant_keys,
        suspended_ts_preserved,
        reactivated_ts_cleared,
        summary_counts,
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL pointing to PostgreSQL"]
async fn pg_and_in_memory_platform_auth_pr2b_parity() {
    let Some(url) = db_url() else {
        return;
    };
    let pool = migrated_pool(&url, "pr2b_auth_parity").await;
    let pg = PgPlatformAuthStore::new(pool.clone());
    let mem = InMemoryPlatformAuthStore::new();

    let mem_clone = mem.clone();
    let mem_snap = run_auth_parity(&mem, move |id, tenant_id, user_id, now| {
        let store = mem_clone.clone();
        async move {
            store.seed_api_key(AdminApiKeyDto {
                id: id.clone(),
                tenant_id,
                user_id,
                name: id,
                key_prefix: "as_sk_test".into(),
                role: "member".into(),
                token_kind: "api_key".into(),
                device_id: None,
                created_at_ms: now,
                last_used_at_ms: None,
                expires_at_ms: None,
                revoked_at_ms: None,
                active: true,
                status: AdminApiKeyStatus::Active,
            });
        }
    })
    .await;

    let pg_pool = pool.clone();
    let pg_snap = run_auth_parity(&pg, move |id, tenant_id, user_id, now| {
        let pool = pg_pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO api_keys (id, tenant_id, user_id, name, key_prefix, key_hash, created_at_ms) \
                 VALUES ($1, $2, $3, $4, 'as_sk_test', $5, $6)",
            )
            .bind(&id)
            .bind(&tenant_id)
            .bind(&user_id)
            .bind(&id)
            .bind(format!("hash-{id}-{tenant_id}"))
            .bind(now)
            .execute(&pool)
            .await
            .expect("insert api_key");
        }
    })
    .await;

    assert_eq!(mem_snap, pg_snap);
    assert_eq!(pg_snap.scoped_user_a_tenants, vec!["ta".to_string()]);
    assert_eq!(
        pg_snap.scoped_user_a_platform_role,
        Some(PlatformRoleDto::PlatformSuperadmin)
    );
    assert_eq!(pg_snap.revoked_superadmin_role, None);
    assert!(!pg_snap.deactivated_active_flag);
    assert!(!pg_snap.deactivated_session_active);
    assert!(pg_snap.removed_membership_deleted);
    assert!(!pg_snap.removed_tenant_session_active);
    assert_eq!(pg_snap.removed_tenant_keys, 0);
    assert!(pg_snap.sibling_tenant_session_active);
    assert_eq!(pg_snap.sibling_tenant_keys, 1);
    assert!(pg_snap.suspended_ts_preserved);
    assert!(pg_snap.reactivated_ts_cleared);
    assert_eq!(pg_snap.summary_counts, (2, 1, 0));
}

fn provider_input(id: &str, name: &str, url: &str) -> UpsertProviderInput {
    UpsertProviderInput {
        provider_id: id.into(),
        kind: ExternalProviderKind::CubeSandbox,
        display_name: name.into(),
        endpoint_url: url.into(),
        domain: None,
        secret_record_key: None,
        operator_cr_ref: None,
        enabled: true,
        capabilities: default_capabilities_for_kind(ExternalProviderKind::CubeSandbox),
        limitations_note: default_limitations_note(ExternalProviderKind::CubeSandbox).into(),
    }
}

async fn run_external_parity<S: ExternalResourceStore>(store: &S) {
    // 1. Validation parity on upsert_provider.
    assert!(matches!(
        store
            .upsert_provider(provider_input(
                "bad-ep",
                "Bad Endpoint",
                "ftp://invalid.example.com"
            ))
            .await,
        Err(GovernanceError::Validation(_))
    ));

    let good = store
        .upsert_provider(provider_input(
            "cube-1",
            "Cube US",
            "https://cube.example.com",
        ))
        .await
        .unwrap();
    assert_eq!(good.freshness, FreshnessState::Unknown);

    // 2. Freshness transitions: fresh now -> stale when older than PROVIDER_FRESHNESS_STALE_MS.
    let now = now_ms();
    let fresh = store
        .update_provider_health("cube-1", "healthy", now)
        .await
        .unwrap();
    assert_eq!(fresh.freshness, FreshnessState::Fresh);
    let stale_ts = now - PROVIDER_FRESHNESS_STALE_MS - 5_000;
    let stale = store
        .update_provider_health("cube-1", "healthy", stale_ts)
        .await
        .unwrap();
    assert_eq!(stale.freshness, FreshnessState::Stale);
    let fetched_stale = store.get_provider("cube-1").await.unwrap().unwrap();
    assert_eq!(fetched_stale.freshness, FreshnessState::Stale);

    // 3. Template validation parity.
    assert!(matches!(
        store
            .upsert_templates(
                "cube-1",
                vec![ExternalTemplateDto {
                    provider_id: "cube-1".into(),
                    template_id: "   ".into(),
                    alias: None,
                    status: "ready".into(),
                    vcpu_millis: Some(1000),
                    memory_mb: Some(512),
                    disk_mb: Some(1024),
                    allowed_tenants: vec![],
                    synced_at_ms: now,
                }]
            )
            .await,
        Err(GovernanceError::Validation(_))
    ));
    store
        .upsert_templates(
            "cube-1",
            vec![ExternalTemplateDto {
                provider_id: "cube-1".into(),
                template_id: "tpl-py".into(),
                alias: Some("python".into()),
                status: "ready".into(),
                vcpu_millis: Some(1000),
                memory_mb: Some(1024),
                disk_mb: Some(4096),
                allowed_tenants: vec![],
                synced_at_ms: now,
            }],
        )
        .await
        .unwrap();

    // 4. Instance validation parity: new instance requires non-empty template_id;
    //    heartbeat update to existing instance with empty template_id preserves existing template_id.
    assert!(matches!(
        store
            .upsert_instance(UpsertSandboxInstanceInput {
                provider_id: "cube-1".into(),
                external_sandbox_id: "sbx-new-bad".into(),
                tenant_id: Some("ta".into()),
                user_id: None,
                session_id: None,
                template_id: "".into(),
                state: "running".into(),
                attribution: SandboxAttributionStatus::Attributed,
                vcpu_millis: None,
                memory_mb: None,
                encrypted_envd_token: None,
                expires_at_ms: None,
            })
            .await,
        Err(GovernanceError::Validation(_))
    ));
    store
        .upsert_instance(UpsertSandboxInstanceInput {
            provider_id: "cube-1".into(),
            external_sandbox_id: "sbx-1".into(),
            tenant_id: Some("ta".into()),
            user_id: None,
            session_id: Some("sess-1".into()),
            template_id: "tpl-py".into(),
            state: "running".into(),
            attribution: SandboxAttributionStatus::Attributed,
            vcpu_millis: Some(1000),
            memory_mb: Some(1024),
            encrypted_envd_token: None,
            expires_at_ms: None,
        })
        .await
        .unwrap();
    let hb = store
        .upsert_instance(UpsertSandboxInstanceInput {
            provider_id: "cube-1".into(),
            external_sandbox_id: "sbx-1".into(),
            tenant_id: None,
            user_id: None,
            session_id: None,
            template_id: "".into(),
            state: "stopped".into(),
            attribution: SandboxAttributionStatus::Orphan,
            vcpu_millis: None,
            memory_mb: None,
            encrypted_envd_token: None,
            expires_at_ms: None,
        })
        .await
        .unwrap();
    assert_eq!(hb.template_id, "tpl-py");
    assert_eq!(hb.state, "stopped");

    // 5. Webhook validation & cascade delete parity.
    assert!(matches!(
        store
            .record_webhook_receipt(RecordWebhookInput {
                provider_id: "cube-1".into(),
                delivery_id: "".into(),
                event_type: "sandbox.stopped".into(),
                external_resource_id: "sbx-1".into(),
                tenant_id: None,
                payload: json!({}),
                processed_status: "processed".into(),
            })
            .await,
        Err(GovernanceError::Validation(_))
    ));
    store
        .record_webhook_receipt(RecordWebhookInput {
            provider_id: "cube-1".into(),
            delivery_id: "dlv-1".into(),
            event_type: "sandbox.stopped".into(),
            external_resource_id: "sbx-1".into(),
            tenant_id: None,
            payload: json!({}),
            processed_status: "processed".into(),
        })
        .await
        .unwrap();
    assert_eq!(
        store
            .list_webhook_receipts(Some("cube-1"), None, 20)
            .await
            .unwrap()
            .len(),
        1
    );

    assert!(store.delete_provider("cube-1").await.unwrap());
    assert!(store
        .list_templates(Some("cube-1"))
        .await
        .unwrap()
        .is_empty());
    assert!(store
        .list_instances(Some("cube-1"), None)
        .await
        .unwrap()
        .is_empty());
    assert!(store
        .list_webhook_receipts(Some("cube-1"), None, 20)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL pointing to PostgreSQL"]
async fn pg_and_in_memory_external_resources_pr2b_parity() {
    let Some(url) = db_url() else {
        return;
    };
    let pool = migrated_pool(&url, "pr2b_external_parity").await;
    PgPlatformAuthStore::new(pool.clone())
        .create_tenant("ta", "Tenant A", "pro")
        .await
        .unwrap();
    let pg = PgExternalResourceStore::new(pool);
    let mem = InMemoryExternalResourceStore::new();

    run_external_parity(&mem).await;
    run_external_parity(&pg).await;
}
