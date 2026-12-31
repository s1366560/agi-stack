//! Disposable PostgreSQL 16 integration tests for PR-1A:
//! 1. Single-query `PgPlatformAuthStore::verify_data_plane_access` enforcing
//!    `users.is_active`, `memberships`, `user_sessions` revocation/expiry,
//!    authoritative D-3 `platform_role_bindings` tombstone/promotion, and
//!    strict `PlatformSuperadmin`-only suspended-tenant bypass.
//! 2. Atomic tenant session revocation on `update_tenant` -> `Suspended` / `Deprovisioning`.
//! 3. P1-S4 fail-closed handling of unknown `tenants.status` across all auth/tenant reads.

use agistack_admin_contracts::{AdminTenantStatus, PlatformRoleDto};
use agistack_saas_governance::{
    now_ms, DataPlaneAccessVerdict, GovernanceError, PgPlatformAuthStore, PlatformAuthStore,
};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

const MIGRATIONS: &[&str] = &[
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

async fn isolated_pool(base_url: &str, schema: &str) -> PgPool {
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
    PgPoolOptions::new()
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
        .expect("connect schema pool")
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_verify_data_plane_access_revocation_d3_roles_and_unknown_status_fail_closed() {
    let base_url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    let schema = format!(
        "dp_rev_{}",
        &uuid::Uuid::new_v4().simple().to_string()[..10]
    );
    let pool = isolated_pool(&base_url, &schema).await;
    for sql in MIGRATIONS {
        sqlx::raw_sql(sql)
            .execute(&pool)
            .await
            .expect("apply migration");
    }

    let auth = PgPlatformAuthStore::new(pool.clone());
    auth.create_tenant("tenant-alpha", "Alpha", "standard")
        .await
        .unwrap();
    auth.create_tenant("tenant-beta", "Beta", "standard")
        .await
        .unwrap();

    let member = auth
        .create_user(
            "member@alpha.test",
            "Member",
            "StrongPass123!",
            "tenant-alpha",
            "member",
        )
        .await
        .unwrap();
    let operator = auth
        .create_user(
            "op@alpha.test",
            "Operator",
            "StrongPass123!",
            "tenant-alpha",
            "member",
        )
        .await
        .unwrap();
    let auditor = auth
        .create_user(
            "aud@alpha.test",
            "Auditor",
            "StrongPass123!",
            "tenant-alpha",
            "member",
        )
        .await
        .unwrap();
    let promoted = auth
        .create_user(
            "prom@alpha.test",
            "Promoted",
            "StrongPass123!",
            "tenant-alpha",
            "member",
        )
        .await
        .unwrap();
    let boot_super = auth
        .create_user(
            "root@alpha.test",
            "Bootstrap Root",
            "StrongPass123!",
            "tenant-alpha",
            "superadmin",
        )
        .await
        .unwrap();
    let beta_user = auth
        .create_user(
            "beta@beta.test",
            "Beta User",
            "StrongPass123!",
            "tenant-beta",
            "member",
        )
        .await
        .unwrap();

    let exp = now_ms() + 300_000;
    let expired = now_ms() - 10_000;

    // 1. Session creation, active check, expiry check, and revocation check.
    let s_member = auth
        .create_session_with_id("auth-m-1", &member.id, "tenant-alpha", "hash-m-1", exp)
        .await
        .unwrap();
    assert_eq!(s_member.session_id, "auth-m-1");
    auth.create_session_with_id(
        "auth-m-exp",
        &member.id,
        "tenant-alpha",
        "hash-m-exp",
        expired,
    )
    .await
    .unwrap();
    auth.create_session_with_id("auth-b-1", &beta_user.id, "tenant-beta", "hash-b-1", exp)
        .await
        .unwrap();

    assert_eq!(
        auth.verify_data_plane_access(
            &member.id,
            "tenant-alpha",
            Some("auth-m-1"),
            "jwt",
            Some("member")
        )
        .await
        .unwrap(),
        DataPlaneAccessVerdict::Allowed {
            is_platform_superadmin: false
        }
    );
    assert!(matches!(
        auth.verify_data_plane_access(
            &member.id,
            "tenant-alpha",
            Some("auth-m-exp"),
            "jwt",
            Some("member")
        )
        .await
        .unwrap(),
        DataPlaneAccessVerdict::SessionRevoked(_)
    ));
    assert!(matches!(
        auth.verify_data_plane_access(&member.id, "tenant-alpha", None, "jwt", Some("member"))
            .await
            .unwrap(),
        DataPlaneAccessVerdict::SessionRevoked(_)
    ));
    assert!(matches!(
        auth.verify_data_plane_access(
            &member.id,
            "tenant-alpha",
            Some("auth-unknown"),
            "jwt",
            Some("member")
        )
        .await
        .unwrap(),
        DataPlaneAccessVerdict::SessionRevoked(_)
    ));
    assert!(auth.revoke_session("auth-m-1").await.unwrap());
    assert!(matches!(
        auth.verify_data_plane_access(
            &member.id,
            "tenant-alpha",
            Some("auth-m-1"),
            "jwt",
            Some("member")
        )
        .await
        .unwrap(),
        DataPlaneAccessVerdict::SessionRevoked(_)
    ));

    // 2. Authoritative D-3 platform_role_bindings: tombstone vs promotion vs operator/auditor.
    auth.create_session_with_id(
        "auth-boot",
        &boot_super.id,
        "tenant-alpha",
        "hash-boot",
        exp,
    )
    .await
    .unwrap();
    assert_eq!(
        auth.verify_data_plane_access(
            &boot_super.id,
            "tenant-alpha",
            Some("auth-boot"),
            "jwt",
            Some("superadmin")
        )
        .await
        .unwrap(),
        DataPlaneAccessVerdict::Allowed {
            is_platform_superadmin: true
        }
    );
    // Revoke legacy bootstrap superadmin -> tombstone overrides memberships.role='superadmin'.
    assert!(auth.revoke_platform_role(&boot_super.id).await.unwrap());
    assert_eq!(
        auth.verify_data_plane_access(
            &boot_super.id,
            "tenant-alpha",
            Some("auth-boot"),
            "jwt",
            Some("superadmin")
        )
        .await
        .unwrap(),
        DataPlaneAccessVerdict::Allowed {
            is_platform_superadmin: false
        }
    );

    // Promote member -> PlatformSuperadmin; operator -> PlatformOperator; auditor -> PlatformAuditor.
    auth.set_platform_role(
        &promoted.id,
        PlatformRoleDto::PlatformSuperadmin,
        vec![],
        "system",
    )
    .await
    .unwrap();
    auth.set_platform_role(
        &operator.id,
        PlatformRoleDto::PlatformOperator,
        vec!["ns-a".into()],
        "system",
    )
    .await
    .unwrap();
    auth.set_platform_role(
        &auditor.id,
        PlatformRoleDto::PlatformAuditor,
        vec![],
        "system",
    )
    .await
    .unwrap();

    // 3. Suspending tenant-alpha atomically revokes tenant-alpha's sessions while preserving tenant-beta.
    auth.create_session_with_id("auth-m-2", &member.id, "tenant-alpha", "hash-m-2", exp)
        .await
        .unwrap();
    auth.update_tenant(
        "tenant-alpha",
        None,
        None,
        Some(AdminTenantStatus::Suspended),
    )
    .await
    .unwrap();
    assert!(!auth.is_session_active("auth-m-2").await.unwrap());
    assert!(!auth.is_session_active("auth-boot").await.unwrap());
    assert!(auth.is_session_active("auth-b-1").await.unwrap());

    // Mint a fresh JWT session for promoted PlatformSuperadmin to test suspended-tenant bypass.
    auth.create_session_with_id(
        "auth-prom-susp",
        &promoted.id,
        "tenant-alpha",
        "hash-prom",
        exp,
    )
    .await
    .unwrap();
    assert_eq!(
        auth.verify_data_plane_access(
            &promoted.id,
            "tenant-alpha",
            Some("auth-prom-susp"),
            "jwt",
            Some("member")
        )
        .await
        .unwrap(),
        DataPlaneAccessVerdict::Allowed {
            is_platform_superadmin: true
        }
    );
    // Superadmin's explicit `superadmin` API key retains bypass; delegated `member`/`viewer`
    // API keys and `device_token`s MUST be rejected with TenantSuspended.
    assert_eq!(
        auth.verify_data_plane_access(
            &promoted.id,
            "tenant-alpha",
            None,
            "api_key",
            Some("superadmin")
        )
        .await
        .unwrap(),
        DataPlaneAccessVerdict::Allowed {
            is_platform_superadmin: true
        }
    );
    for (method, role) in [
        ("api_key", "member"),
        ("api_key", "viewer"),
        ("device_token", "member"),
        ("device_token", "superadmin"),
    ] {
        assert!(
            matches!(
                auth.verify_data_plane_access(
                    &promoted.id,
                    "tenant-alpha",
                    None,
                    method,
                    Some(role)
                )
                .await
                .unwrap(),
                DataPlaneAccessVerdict::TenantSuspended(_)
            ),
            "expected TenantSuspended for promoted SA delegated {method}/{role}"
        );
    }
    for denied_uid in [&boot_super.id, &operator.id, &auditor.id, &member.id] {
        assert!(
            matches!(
                auth.verify_data_plane_access(
                    denied_uid,
                    "tenant-alpha",
                    None,
                    "api_key",
                    Some("superadmin")
                )
                .await
                .unwrap(),
                DataPlaneAccessVerdict::TenantSuspended(_)
            ),
            "expected TenantSuspended for user {denied_uid}"
        );
    }

    // 4. Deactivated user -> UserInactive across JWT and API key (even for promoted superadmin).
    auth.update_user(&promoted.id, None, Some(false))
        .await
        .unwrap();
    assert!(matches!(
        auth.verify_data_plane_access(
            &promoted.id,
            "tenant-alpha",
            None,
            "api_key",
            Some("superadmin")
        )
        .await
        .unwrap(),
        DataPlaneAccessVerdict::UserInactive(_)
    ));

    // 5. P1-S4: Unknown tenants.status MUST fail closed with GovernanceError::Storage everywhere.
    // Drop the 0018 CHECK constraint in this isolated test schema to simulate legacy/corrupt rows.
    sqlx::query("ALTER TABLE tenants DROP CONSTRAINT IF EXISTS tenants_status_check")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE tenants SET status = 'unexpected_corrupt_state' WHERE id = 'tenant-beta'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(matches!(
        auth.verify_data_plane_access(
            &beta_user.id,
            "tenant-beta",
            Some("auth-b-1"),
            "jwt",
            Some("member")
        )
        .await,
        Err(GovernanceError::Storage(_))
    ));
    assert!(matches!(
        auth.get_tenant("tenant-beta").await,
        Err(GovernanceError::Storage(_))
    ));
    assert!(matches!(
        auth.list_tenants().await,
        Err(GovernanceError::Storage(_))
    ));
    assert!(matches!(
        auth.authenticate("beta@beta.test", "StrongPass123!", Some("tenant-beta"))
            .await,
        Err(GovernanceError::Storage(_))
    ));
    assert!(matches!(
        auth.resolve_active_identity(&beta_user.id, "tenant-beta", "auth-b-1")
            .await,
        Err(GovernanceError::Storage(_))
    ));

    // Cleanup isolated schema.
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&base_url)
        .await
        .expect("connect cleanup");
    let _ = sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .execute(&admin)
        .await;
}
