use super::*;

#[test]
fn inactive_user_is_denied_on_membership_api_key_device_token_and_login() {
    let store = TenantUserStore::open_in_memory().unwrap();
    store.ensure_tenant("acme", "Acme").unwrap();
    let (alice, _) = store
        .create_user(
            "alice@acme.io",
            "Alice",
            "StrongPass123!",
            "acme",
            TenantRole::Admin,
        )
        .unwrap();
    let (_, api_key) = store
        .mint_tenant_api_key("acme", &alice.id, "ci", TenantRole::Admin)
        .unwrap();
    let (_, dev_tok) = store
        .mint_device_token("acme", &alice.id, "dev-1", "Laptop", TenantRole::Member)
        .unwrap();

    // Active user succeeds across all credential paths.
    assert_eq!(
        store.get_membership_role("acme", &alice.id).unwrap(),
        Some(TenantRole::Admin)
    );
    assert!(store.verify_api_key(&api_key.plaintext_once).is_some());
    assert!(store.verify_device_token(&dev_tok.plaintext_once).is_some());
    assert!(store
        .authenticate_user("alice@acme.io", "StrongPass123!", Some("acme"))
        .is_ok());

    // Deactivating user immediately blocks membership lookup, API key, device token, and login.
    assert!(store.set_user_active(&alice.id, false).unwrap());
    assert_eq!(store.get_membership_role("acme", &alice.id).unwrap(), None);
    assert!(store.verify_api_key(&api_key.plaintext_once).is_none());
    assert!(store.verify_device_token(&dev_tok.plaintext_once).is_none());
    assert!(matches!(
        store.authenticate_user("alice@acme.io", "StrongPass123!", Some("acme")),
        Err(LoginError::Denied)
    ));

    // Re-activating restores access.
    assert!(store.set_user_active(&alice.id, true).unwrap());
    assert_eq!(
        store.get_membership_role("acme", &alice.id).unwrap(),
        Some(TenantRole::Admin)
    );
    assert!(store.verify_api_key(&api_key.plaintext_once).is_some());
    assert!(store.verify_device_token(&dev_tok.plaintext_once).is_some());
}

#[test]
fn list_api_keys_and_device_tokens_exclude_expired_rows() {
    let store = TenantUserStore::open_in_memory().unwrap();
    store.ensure_tenant("acme", "Acme").unwrap();
    let (alice, _) = store
        .create_user(
            "alice@acme.io",
            "Alice",
            "StrongPass123!",
            "acme",
            TenantRole::Admin,
        )
        .unwrap();
    let (active_key, _) = store
        .mint_tenant_api_key("acme", &alice.id, "active", TenantRole::Member)
        .unwrap();
    let (expired_key, _) = store
        .mint_tenant_api_key("acme", &alice.id, "expired", TenantRole::Member)
        .unwrap();
    let (active_dev, _) = store
        .mint_device_token("acme", &alice.id, "dev-live", "Live", TenantRole::Member)
        .unwrap();
    let (expired_dev, _) = store
        .mint_device_token("acme", &alice.id, "dev-old", "Old", TenantRole::Member)
        .unwrap();

    // Mark one API key and one device token as expired in the past.
    let past = now_ms() - 60_000;
    let future = now_ms() + 600_000;
    if let IdentityBacking::Sqlite(ref conn) = store.backing {
        let conn = conn.lock().unwrap();
        conn.execute(
            "UPDATE host_api_keys SET expires_at_ms = ?1 WHERE id IN (?2, ?3)",
            params![past, expired_key.id, expired_dev.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE host_api_keys SET expires_at_ms = ?1 WHERE id IN (?2, ?3)",
            params![future, active_key.id, active_dev.id],
        )
        .unwrap();
    } else {
        panic!("expected sqlite backing");
    }

    let listed_keys = store.list_api_keys("acme").unwrap();
    let key_ids: Vec<&str> = listed_keys.iter().map(|k| k.id.as_str()).collect();
    assert_eq!(key_ids, vec![active_key.id.as_str()]);

    let listed_devs = store
        .list_device_tokens_for_user("acme", &alice.id)
        .unwrap();
    let dev_ids: Vec<&str> = listed_devs.iter().map(|k| k.id.as_str()).collect();
    assert_eq!(dev_ids, vec![active_dev.id.as_str()]);
}

#[test]
fn password_policy_requires_at_least_eight_non_whitespace_chars() {
    let store = TenantUserStore::open_in_memory().unwrap();
    for short in ["", "   ", "abcd", "1234567", "  1234567  "] {
        assert!(
            store
                .bootstrap_admin_if_empty(
                    "root@acme.io",
                    "Root",
                    short,
                    "default",
                    TenantRole::Superadmin,
                )
                .is_err(),
            "bootstrap_admin_if_empty must reject short password '{short}'"
        );
        assert!(
            store
                .create_user("u@acme.io", "User", short, "default", TenantRole::Member)
                .is_err(),
            "create_user must reject short password '{short}'"
        );
    }

    assert!(store
        .bootstrap_admin_if_empty(
            "root@acme.io",
            "Root",
            "12345678",
            "default",
            TenantRole::Superadmin,
        )
        .unwrap());
    assert!(store
        .create_user(
            "member@acme.io",
            "Member",
            "abcdefgh",
            "default",
            TenantRole::Member,
        )
        .is_ok());
}
