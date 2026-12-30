use agistack_admin_contracts::{AdminTenantStatus, PlatformRoleDto};

use crate::{DataPlaneAccessVerdict, InMemoryPlatformAuthStore, PlatformAuthStore};

#[tokio::test]
async fn in_memory_update_tenant_suspend_and_deprovisioning_revoke_tenant_sessions_only() {
    let auth = InMemoryPlatformAuthStore::new();
    auth.create_tenant("tenant-alpha", "Alpha", "standard")
        .await
        .unwrap();
    auth.create_tenant("tenant-beta", "Beta", "standard")
        .await
        .unwrap();
    let alpha_u = auth
        .create_user(
            "a@alpha.test",
            "Alpha",
            "StrongPass123!",
            "tenant-alpha",
            "member",
        )
        .await
        .unwrap();
    let beta_u = auth
        .create_user(
            "b@beta.test",
            "Beta",
            "StrongPass123!",
            "tenant-beta",
            "member",
        )
        .await
        .unwrap();

    let exp = crate::now_ms() + 60_000;
    let s_alpha = auth
        .create_session_with_id("auth-alpha-1", &alpha_u.id, "tenant-alpha", "h-a1", exp)
        .await
        .unwrap();
    let s_beta = auth
        .create_session_with_id("auth-beta-1", &beta_u.id, "tenant-beta", "h-b1", exp)
        .await
        .unwrap();
    assert_eq!(s_alpha.session_id, "auth-alpha-1");
    assert!(auth.is_session_active("auth-alpha-1").await.unwrap());
    assert!(auth.is_session_active("auth-beta-1").await.unwrap());

    // Suspending tenant-alpha revokes alpha's sessions while keeping beta's active.
    auth.update_tenant(
        "tenant-alpha",
        None,
        None,
        Some(AdminTenantStatus::Suspended),
    )
    .await
    .unwrap();
    assert!(!auth.is_session_active("auth-alpha-1").await.unwrap());
    assert!(auth.is_session_active(&s_beta.session_id).await.unwrap());

    // Deprovisioning tenant-beta revokes beta's sessions as well.
    auth.update_tenant(
        "tenant-beta",
        None,
        None,
        Some(AdminTenantStatus::Deprovisioning),
    )
    .await
    .unwrap();
    assert!(!auth.is_session_active("auth-beta-1").await.unwrap());
}

#[tokio::test]
async fn in_memory_verify_data_plane_access_enforces_sessions_active_and_d3_roles() {
    let auth = InMemoryPlatformAuthStore::new();
    auth.create_tenant("tenant-alpha", "Alpha", "standard")
        .await
        .unwrap();
    let member = auth
        .create_user(
            "m@alpha.test",
            "Member",
            "StrongPass123!",
            "tenant-alpha",
            "member",
        )
        .await
        .unwrap();
    let boot_super = auth
        .create_user(
            "root@alpha.test",
            "Root",
            "StrongPass123!",
            "tenant-alpha",
            "superadmin",
        )
        .await
        .unwrap();
    let exp = crate::now_ms() + 60_000;
    auth.create_session_with_id("sid-m", &member.id, "tenant-alpha", "hm", exp)
        .await
        .unwrap();
    auth.create_session_with_id("sid-s", &boot_super.id, "tenant-alpha", "hs", exp)
        .await
        .unwrap();

    assert_eq!(
        auth.verify_data_plane_access(
            &member.id,
            "tenant-alpha",
            Some("sid-m"),
            "jwt",
            Some("member")
        )
        .await
        .unwrap(),
        DataPlaneAccessVerdict::Allowed {
            is_platform_superadmin: false
        }
    );
    assert_eq!(
        auth.verify_data_plane_access(
            &boot_super.id,
            "tenant-alpha",
            Some("sid-s"),
            "jwt",
            Some("superadmin")
        )
        .await
        .unwrap(),
        DataPlaneAccessVerdict::Allowed {
            is_platform_superadmin: true
        }
    );
    // Delegated member API key or device_token owned by a superadmin NEVER escalates.
    assert_eq!(
        auth.verify_data_plane_access(
            &boot_super.id,
            "tenant-alpha",
            None,
            "api_key",
            Some("member")
        )
        .await
        .unwrap(),
        DataPlaneAccessVerdict::Allowed {
            is_platform_superadmin: false
        }
    );
    assert_eq!(
        auth.verify_data_plane_access(
            &boot_super.id,
            "tenant-alpha",
            None,
            "device_token",
            Some("member")
        )
        .await
        .unwrap(),
        DataPlaneAccessVerdict::Allowed {
            is_platform_superadmin: false
        }
    );
    assert_eq!(
        auth.verify_data_plane_access(
            &boot_super.id,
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

    // Revoking bootstrap superadmin tombstones them to non-superadmin (even for superadmin API keys).
    assert!(auth.revoke_platform_role(&boot_super.id).await.unwrap());
    assert_eq!(
        auth.verify_data_plane_access(
            &boot_super.id,
            "tenant-alpha",
            Some("sid-s"),
            "jwt",
            Some("superadmin")
        )
        .await
        .unwrap(),
        DataPlaneAccessVerdict::Allowed {
            is_platform_superadmin: false
        }
    );
    assert_eq!(
        auth.verify_data_plane_access(
            &boot_super.id,
            "tenant-alpha",
            None,
            "api_key",
            Some("superadmin")
        )
        .await
        .unwrap(),
        DataPlaneAccessVerdict::Allowed {
            is_platform_superadmin: false
        }
    );

    // Promoting member to PlatformOperator does NOT grant Data Plane superadmin bypass.
    auth.set_platform_role(
        &member.id,
        PlatformRoleDto::PlatformOperator,
        vec![],
        "system",
    )
    .await
    .unwrap();
    assert_eq!(
        auth.verify_data_plane_access(
            &member.id,
            "tenant-alpha",
            Some("sid-m"),
            "jwt",
            Some("member")
        )
        .await
        .unwrap(),
        DataPlaneAccessVerdict::Allowed {
            is_platform_superadmin: false
        }
    );

    // Promoting member to PlatformSuperadmin grants superadmin on full JWT session,
    // but NOT on delegated member API keys or device tokens.
    auth.set_platform_role(
        &member.id,
        PlatformRoleDto::PlatformSuperadmin,
        vec![],
        "system",
    )
    .await
    .unwrap();
    assert_eq!(
        auth.verify_data_plane_access(
            &member.id,
            "tenant-alpha",
            Some("sid-m"),
            "jwt",
            Some("member")
        )
        .await
        .unwrap(),
        DataPlaneAccessVerdict::Allowed {
            is_platform_superadmin: true
        }
    );
    assert_eq!(
        auth.verify_data_plane_access(&member.id, "tenant-alpha", None, "api_key", Some("member"))
            .await
            .unwrap(),
        DataPlaneAccessVerdict::Allowed {
            is_platform_superadmin: false
        }
    );
    assert_eq!(
        auth.verify_data_plane_access(
            &member.id,
            "tenant-alpha",
            None,
            "device_token",
            Some("member")
        )
        .await
        .unwrap(),
        DataPlaneAccessVerdict::Allowed {
            is_platform_superadmin: false
        }
    );

    // Revoking session blocks JWT immediately.
    assert!(auth.revoke_session("sid-m").await.unwrap());
    assert!(matches!(
        auth.verify_data_plane_access(
            &member.id,
            "tenant-alpha",
            Some("sid-m"),
            "jwt",
            Some("member")
        )
        .await
        .unwrap(),
        DataPlaneAccessVerdict::SessionRevoked(_)
    ));

    // Deactivating user blocks both JWT and API key.
    auth.update_user(&member.id, None, Some(false))
        .await
        .unwrap();
    assert!(matches!(
        auth.verify_data_plane_access(&member.id, "tenant-alpha", None, "api_key", Some("member"))
            .await
            .unwrap(),
        DataPlaneAccessVerdict::UserInactive(_)
    ));
}

#[tokio::test]
async fn platform_auth_authenticate_returns_uniform_invalid_credentials_and_enforces_password_policy(
) {
    let auth = InMemoryPlatformAuthStore::new();
    auth.create_tenant("tenant-alpha", "Alpha", "standard")
        .await
        .unwrap();

    // 7-char password rejected; 8-char password accepted.
    assert!(matches!(
        auth.create_user(
            "short@alpha.test",
            "Short",
            "1234567",
            "tenant-alpha",
            "member"
        )
        .await,
        Err(crate::GovernanceError::Validation(_))
    ));
    let user = auth
        .create_user(
            "alice@alpha.test",
            "Alice",
            "12345678",
            "tenant-alpha",
            "member",
        )
        .await
        .unwrap();

    // Active user with valid password succeeds.
    assert!(auth
        .authenticate("alice@alpha.test", "12345678", Some("tenant-alpha"))
        .await
        .is_ok());

    // Missing email and wrong password both return uniform Forbidden("invalid credentials").
    let missing_err = auth
        .authenticate("missing@alpha.test", "12345678", Some("tenant-alpha"))
        .await
        .unwrap_err();
    let wrong_pw_err = auth
        .authenticate("alice@alpha.test", "wrongpass", Some("tenant-alpha"))
        .await
        .unwrap_err();
    assert_eq!(
        missing_err.to_string(),
        "forbidden: invalid credentials",
        "missing email must return uniform invalid credentials"
    );
    assert_eq!(
        wrong_pw_err.to_string(),
        "forbidden: invalid credentials",
        "wrong password must return uniform invalid credentials"
    );

    // Inactive user with the CORRECT password MUST return the exact same uniform error
    // (no user-status enumeration oracle).
    auth.update_user(&user.id, None, Some(false)).await.unwrap();
    let inactive_err = auth
        .authenticate("alice@alpha.test", "12345678", Some("tenant-alpha"))
        .await
        .unwrap_err();
    assert_eq!(
        inactive_err.to_string(),
        "forbidden: invalid credentials",
        "inactive user must return uniform invalid credentials, got: {inactive_err}"
    );
}
