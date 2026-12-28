use super::{setup_dual_replica_stores, teardown_schema};

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn login_choices_match_current_memberships_on_another_connection() {
    let Some((writer, reader, schema)) = setup_dual_replica_stores().await else {
        return;
    };
    let accounts = writer.identity_store();
    let login = reader.identity_store();
    for id in ["north", "south", "other"] {
        accounts.ensure_tenant(id, "Studio").await.unwrap();
    }
    accounts
        .create_user_with_membership(
            "u1",
            "one@example.invalid",
            "fixture",
            "One",
            "north",
            "admin",
        )
        .await
        .unwrap();
    accounts
        .create_user_with_membership(
            "u2",
            "two@example.invalid",
            "fixture",
            "Two",
            "other",
            "member",
        )
        .await
        .unwrap();
    accounts
        .upsert_membership("south", "u1", "member")
        .await
        .unwrap();

    let north = ("north".into(), "Studio".into(), "admin".into());
    let south = ("south".into(), "Studio".into(), "member".into());
    assert_eq!(
        login.login_memberships("u1", "fixture").await.unwrap(),
        vec![north.clone(), south]
    );
    sqlx::query("UPDATE tenants SET status = 'suspended' WHERE id = 'south'")
        .execute(writer.pool())
        .await
        .unwrap();
    assert_eq!(
        login.login_memberships("u1", "fixture").await.unwrap(),
        vec![north]
    );
    assert!(login
        .login_memberships("u1", "stale")
        .await
        .unwrap()
        .is_empty());

    sqlx::query("UPDATE users SET is_active = false WHERE id = 'u1'")
        .execute(writer.pool())
        .await
        .unwrap();
    assert!(login
        .login_memberships("u1", "fixture")
        .await
        .unwrap()
        .is_empty());
    teardown_schema(&writer, &schema).await;
}
