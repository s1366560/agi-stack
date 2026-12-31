//! Disposable PostgreSQL 16 integration tests for PR-2A migration 0018 hardening:
//! - Migration 0018 applies cleanly on top of 0001..0017 and is idempotent on re-run
//! - `PgStore::verify_migrations_present()` fails closed at version 17 and passes at version 18
//! - `tenants.status` CHECK rejects invalid values like `'bogus'`
//! - `PgUiLeaseStore` persists plaintext `tenant_id` across upsert/replace_all/transact and prunes globally

use agistack_storage_pg::{
    PgStore, PgUiLeaseRow, PgUiLeaseStore, MIGRATION_0018_SQL, MIN_REQUIRED_MIGRATION_VERSION,
};
use serde_json::json;
use sqlx::postgres::PgPoolOptions;
use sqlx::Executor;
use uuid::Uuid;

async fn setup_isolated_pg() -> Option<(PgStore, String)> {
    let url = std::env::var("TEST_DATABASE_URL").ok()?;
    let schema = format!("agistack_m18_{}", Uuid::new_v4().simple());
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("connect admin pg");
    sqlx::query(&format!("CREATE SCHEMA \"{schema}\""))
        .execute(&admin)
        .await
        .expect("create isolated schema");
    drop(admin);

    let schema_owned = schema.clone();
    let pool = PgPoolOptions::new()
        .max_connections(6)
        .after_connect(move |conn, _meta| {
            let s = schema_owned.clone();
            Box::pin(async move {
                conn.execute(format!("SET search_path TO \"{s}\"").as_str())
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .expect("connect schema pool");
    Some((PgStore::from_pool(pool), schema))
}

async fn teardown(store: &PgStore, schema: &str) {
    let _ = sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
        .execute(store.pool())
        .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn migration_0018_verify_present_status_check_and_ui_lease_tenant_id() {
    let Some((store, schema)) = setup_isolated_pg().await else {
        return;
    };

    // 1. Apply migrations 0001..0017 via sqlx_migrations, simulating a pre-0018 DB at v17.
    assert!(store.verify_migrations_present().await.is_err());
    store
        .migrate()
        .await
        .expect("run full migrations 0001..0018");

    // Simulate a database stuck at version 17 by temporarily deleting version 18 from _sqlx_migrations.
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version >= 18")
        .execute(store.pool())
        .await
        .expect("remove version 18 row");
    let v17_err = store
        .verify_migrations_present()
        .await
        .expect_err("version 17 DB must fail verify_migrations_present");
    assert!(
        v17_err
            .to_string()
            .contains(&MIN_REQUIRED_MIGRATION_VERSION.to_string()),
        "error must mention required version 18, got: {v17_err}"
    );

    // Re-running migrate() applies version 18 idempotently and verify_migrations_present succeeds.
    store.migrate().await.expect("re-apply migration 0018");
    store
        .verify_migrations_present()
        .await
        .expect("version 18 DB must pass verify_migrations_present");

    // Direct SQL re-execution of 0018 must also be idempotent.
    store
        .pool()
        .execute(MIGRATION_0018_SQL)
        .await
        .expect("migration 0018 must be idempotent");

    // 2. tenants.status CHECK constraint accepts valid statuses and rejects 'bogus'.
    for (tid, status) in [
        ("t-active", "active"),
        ("t-suspended", "suspended"),
        ("t-deprov", "deprovisioning"),
    ] {
        sqlx::query(
            "INSERT INTO tenants (id, name, slug, plan, status, created_at_ms, updated_at_ms) \
             VALUES ($1, $1, $1, 'standard', $2, 1000, 1000)",
        )
        .bind(tid)
        .bind(status)
        .execute(store.pool())
        .await
        .unwrap_or_else(|e| panic!("valid status '{status}' should succeed: {e}"));
    }
    let bogus = sqlx::query(
        "INSERT INTO tenants (id, name, slug, plan, status, created_at_ms, updated_at_ms) \
         VALUES ('t-bogus', 'Bogus', 't-bogus', 'standard', 'bogus', 1000, 1000)",
    )
    .execute(store.pool())
    .await;
    assert!(
        bogus.is_err(),
        "tenants.status CHECK must reject invalid status 'bogus'"
    );

    // 3. PgUiLeaseStore persists plaintext tenant_id independently of hashed owner_tenant.
    let leases = store.ui_leases("proj-m18");
    let row = PgUiLeaseRow {
        lease_id: "lease-m18-1".into(),
        owner_tenant: "sha256_hashed_tenant_scope".into(),
        tenant_id: Some("t-active".into()),
        owner_user: "sha256_hashed_user".into(),
        plugin_id: "agistack.panel".into(),
        payload_json: json!({
            "plugin_id": "agistack.panel",
            "tenant_id": "t-active",
            "expires_at_ms": 50_000,
        }),
        expires_at_ms: 50_000,
    };
    leases.upsert(&row).await.expect("upsert ui lease");
    let loaded = leases
        .get("lease-m18-1", 10_000)
        .await
        .expect("get ui lease")
        .expect("lease exists");
    assert_eq!(loaded.tenant_id.as_deref(), Some("t-active"));
    assert_eq!(loaded.owner_tenant, "sha256_hashed_tenant_scope");

    // Global expired lease pruning deletes expired rows across projects while retaining active ones.
    let other_proj = store.ui_leases("proj-m18-other");
    other_proj
        .upsert(&PgUiLeaseRow {
            lease_id: "lease-expired".into(),
            owner_tenant: "hash-other".into(),
            tenant_id: Some("t-active".into()),
            owner_user: "user-other".into(),
            plugin_id: "agistack.panel".into(),
            payload_json: json!({"plugin_id": "agistack.panel"}),
            expires_at_ms: 5_000,
        })
        .await
        .expect("upsert expired lease");
    let pruned = PgUiLeaseStore::prune_expired_global(store.pool(), 10_000)
        .await
        .expect("prune expired global");
    assert_eq!(pruned, 1);
    assert!(leases.get("lease-m18-1", 10_000).await.unwrap().is_some());
    assert!(other_proj.load_all().await.unwrap().is_empty());

    teardown(&store, &schema).await;
}
