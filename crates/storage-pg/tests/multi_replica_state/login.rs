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

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_identity_store_enforces_is_active_expired_key_filtering_and_d3_login_memberships() {
    use agistack_storage_pg::{
        PgNewApiKey, PgNewDeviceToken, TOKEN_KIND_API_KEY, TOKEN_KIND_DEVICE,
    };

    let Some((writer, reader, schema)) = setup_dual_replica_stores().await else {
        return;
    };
    let accounts = writer.identity_store();
    let check = reader.identity_store();

    accounts.ensure_tenant("acme", "Acme").await.unwrap();
    let now_ms = chrono::Utc::now().timestamp_millis();

    for (uid, email, role) in [
        ("u-member", "m@acme.invalid", "member"),
        ("u-boot", "boot@acme.invalid", "superadmin"),
        ("u-prom", "prom@acme.invalid", "member"),
        ("u-op", "op@acme.invalid", "member"),
    ] {
        accounts
            .create_user_with_membership(uid, email, "pw", uid, "acme", role)
            .await
            .unwrap();
    }

    // Mint active + expired API keys and an active device token for u-member.
    accounts
        .mint_api_key(PgNewApiKey {
            id: "k-active",
            tenant_id: "acme",
            user_id: "u-member",
            label: "Active",
            key_prefix: "as_sk_act",
            key_hash: "hash-active-1",
            role: "member",
            scopes: &[],
            expires_at_ms: Some(now_ms + 600_000),
        })
        .await
        .unwrap();
    accounts
        .mint_api_key(PgNewApiKey {
            id: "k-expired",
            tenant_id: "acme",
            user_id: "u-member",
            label: "Expired",
            key_prefix: "as_sk_exp",
            key_hash: "hash-expired-1",
            role: "member",
            scopes: &[],
            expires_at_ms: Some(now_ms - 60_000),
        })
        .await
        .unwrap();
    accounts
        .mint_device_token(PgNewDeviceToken {
            id: "d-active",
            tenant_id: "acme",
            user_id: "u-member",
            device_id: "dev-1",
            label: "Device",
            key_prefix: "as_dev_act",
            key_hash: "hash-dev-active-1",
            role: "member",
            expires_at_ms: None,
        })
        .await
        .unwrap();

    // list_keys_by_kind MUST exclude expired keys.
    let listed = check
        .list_keys_by_kind("acme", None, TOKEN_KIND_API_KEY)
        .await
        .unwrap();
    let listed_ids: Vec<&str> = listed.iter().map(|k| k.id.as_str()).collect();
    assert_eq!(listed_ids, vec!["k-active"]);

    // Deactivating u-member MUST reject get_membership_role and verify_key_by_hash for API key & device token.
    assert_eq!(
        check.get_membership_role("acme", "u-member").await.unwrap(),
        Some("member".to_string())
    );
    assert!(check
        .verify_key_by_hash("hash-active-1", TOKEN_KIND_API_KEY)
        .await
        .unwrap()
        .is_some());
    assert!(check
        .verify_key_by_hash("hash-dev-active-1", TOKEN_KIND_DEVICE)
        .await
        .unwrap()
        .is_some());

    sqlx::query("UPDATE users SET is_active = FALSE WHERE id = 'u-member'")
        .execute(writer.pool())
        .await
        .unwrap();
    assert_eq!(
        check.get_membership_role("acme", "u-member").await.unwrap(),
        None
    );
    assert!(check
        .verify_key_by_hash("hash-active-1", TOKEN_KIND_API_KEY)
        .await
        .unwrap()
        .is_none());
    assert!(check
        .verify_key_by_hash("hash-dev-active-1", TOKEN_KIND_DEVICE)
        .await
        .unwrap()
        .is_none());

    // Suspend tenant acme and test D-3 login_memberships rules:
    // - u-boot (legacy superadmin, no binding row) -> allowed
    // - u-prom (active platform_superadmin binding) -> allowed
    // - u-op (active platform_operator binding) -> denied
    sqlx::query(
        "INSERT INTO platform_role_bindings (user_id, role, scope_json, granted_by, granted_at_ms, revoked_at_ms)
         VALUES ('u-prom', 'platform_superadmin', '{}'::jsonb, 'sys', $1, NULL),
                ('u-op', 'platform_operator', '{}'::jsonb, 'sys', $1, NULL)",
    )
    .bind(now_ms)
    .execute(writer.pool())
    .await
    .unwrap();
    sqlx::query("UPDATE tenants SET status = 'suspended' WHERE id = 'acme'")
        .execute(writer.pool())
        .await
        .unwrap();

    assert_eq!(
        check.login_memberships("u-boot", "pw").await.unwrap().len(),
        1
    );
    assert_eq!(
        check.login_memberships("u-prom", "pw").await.unwrap().len(),
        1
    );
    assert!(check
        .login_memberships("u-op", "pw")
        .await
        .unwrap()
        .is_empty());

    // Tombstoning u-boot's platform role immediately blocks suspended-tenant login.
    sqlx::query(
        "INSERT INTO platform_role_bindings (user_id, role, scope_json, granted_by, granted_at_ms, revoked_at_ms)
         VALUES ('u-boot', 'platform_superadmin', '{}'::jsonb, 'sys', $1, $1)",
    )
    .bind(now_ms)
    .execute(writer.pool())
    .await
    .unwrap();
    assert!(check
        .login_memberships("u-boot", "pw")
        .await
        .unwrap()
        .is_empty());

    teardown_schema(&writer, &schema).await;
}
