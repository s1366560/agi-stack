//! Disposable PostgreSQL 16 integration tests for Migration `0020_saas_i18n_preferences.sql`:
//! - Migration 0020 applies cleanly on top of 0001..0019 and is idempotent on re-run
//! - `PgStore::verify_migrations_present()` fails closed at version 19 and passes at version 20
//! - `PgIdentityStore::update_user_preferences` and `update_tenant_preferences` persist,
//!   partially update, explicitly clear (`Some(None)`), and reject invalid locale/timezone inputs.

use agistack_storage_pg::{PgStore, MIGRATION_0020_SQL, MIN_REQUIRED_MIGRATION_VERSION};
use sqlx::postgres::PgPoolOptions;
use sqlx::Executor;
use uuid::Uuid;

async fn setup_isolated_pg() -> Option<(PgStore, String)> {
    let url = std::env::var("TEST_DATABASE_URL").ok()?;
    let schema = format!("agistack_m20_{}", Uuid::new_v4().simple());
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
async fn migration_0020_idempotency_and_preference_roundtrip() {
    let Some((store, schema)) = setup_isolated_pg().await else {
        return;
    };

    assert!(store.verify_migrations_present().await.is_err());
    store.migrate().await.expect("run migrations 0001..0020");

    // Simulate pre-0020 DB stuck at v19.
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version >= 20")
        .execute(store.pool())
        .await
        .expect("delete version 20 row");
    let v19_err = store
        .verify_migrations_present()
        .await
        .expect_err("version 19 must fail verify_migrations_present");
    assert!(v19_err
        .to_string()
        .contains(&MIN_REQUIRED_MIGRATION_VERSION.to_string()));

    store.migrate().await.expect("re-run migration 0020");
    store
        .verify_migrations_present()
        .await
        .expect("version 20 must pass verify_migrations_present");
    store
        .pool()
        .execute(MIGRATION_0020_SQL)
        .await
        .expect("direct re-execution of migration 0020 must be idempotent");

    let id = store.identity_store();
    let tenant = id.ensure_tenant("acme", "Acme Corp").await.unwrap();
    assert_eq!(tenant.default_locale, None);
    assert_eq!(tenant.default_timezone, None);

    let (user, _) = id
        .create_user_with_membership("usr-1", "alice@acme.io", "hash", "Alice", "acme", "owner")
        .await
        .unwrap();
    assert_eq!(user.preferred_locale, None);
    assert_eq!(user.preferred_timezone, None);

    // Tenant preference update + partial update + clear.
    let updated_tenant = id
        .update_tenant_preferences("acme", Some(Some("zh_cn")), Some(Some("Asia/Shanghai")))
        .await
        .unwrap();
    assert_eq!(updated_tenant.default_locale.as_deref(), Some("zh-CN"));
    assert_eq!(
        updated_tenant.default_timezone.as_deref(),
        Some("Asia/Shanghai")
    );

    // Partial update: clear default_locale while keeping default_timezone intact.
    let cleared_locale_tenant = id
        .update_tenant_preferences("acme", Some(None), None)
        .await
        .unwrap();
    assert_eq!(cleared_locale_tenant.default_locale, None);
    assert_eq!(
        cleared_locale_tenant.default_timezone.as_deref(),
        Some("Asia/Shanghai")
    );

    // User preference update + invalid input rejection.
    let updated_user = id
        .update_user_preferences("usr-1", Some(Some("en_us")), Some(Some("America/New_York")))
        .await
        .unwrap();
    assert_eq!(updated_user.preferred_locale.as_deref(), Some("en-US"));
    assert_eq!(
        updated_user.preferred_timezone.as_deref(),
        Some("America/New_York")
    );

    assert!(id
        .update_user_preferences("usr-1", Some(Some("not a valid locale!")), None)
        .await
        .is_err());
    assert!(id
        .update_user_preferences("usr-1", None, Some(Some("Mars/Olympus_Mons")))
        .await
        .is_err());

    teardown(&store, &schema).await;
}
