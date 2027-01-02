use super::*;

#[test]
fn literal_registration_excludes_wildcards_templates_and_other_authority() {
    assert!(literal_route_grant("route:register:/reports/daily-export"));
    for grant in [
        "route:register:/",
        "route:register:/x/*",
        "route:register:/x/{id}",
        "route:register:/x/:id",
        "route:register:/x/../y",
        "route:register:/x//y",
        "event:request:/reports",
        "llm:use",
        "route:register:*",
    ] {
        assert!(!literal_route_grant(grant), "{grant}");
    }
}

#[test]
fn fail_closed_plugin_capability_and_wildcard_matching() {
    let table = PermissionGrantTable::new();
    assert!(table
        .check_plugin_capability("demo", "default", "event:publish:foo.bar")
        .is_err());

    table.set_plugin_grants(
        "demo",
        vec![
            "event:publish:plan.*".to_string(),
            "storage:kv:self".to_string(),
        ],
    );
    assert!(table
        .check_plugin_capability("demo", "default", "event:publish:plan.updated")
        .is_ok());
    assert!(table
        .check_plugin_capability("demo", "default", "event:publish:other.updated")
        .is_err());
    assert!(!table.audit_log(10).is_empty());
}

#[test]
fn declared_plugin_permissions_unregister_on_effect_dispose() {
    let table = PermissionGrantTable::new();
    let effects = EffectStack::new();
    table.register_declared_permissions(
        "agistack.plan-todo",
        &[DeclaredPermission {
            id: "agistack.plan-todo:write".into(),
            description: "Write plans".into(),
            default_roles: vec!["owner".into(), "admin".into(), "member".into()],
        }],
        &effects,
    );

    let member = PrincipalContext {
        tenant_id: "t1".into(),
        user_id: "u1".into(),
        email: "u1@example.com".into(),
        role: "member".into(),
        permissions: BTreeSet::new(),
        auth_method: "jwt".into(),
    };
    assert!(table
        .check_principal_permission(&member, "agistack.plan-todo:write")
        .is_ok());
    assert!(table
        .check_principal_permission(&member, HOST_PERM_TENANTS_ADMIN)
        .is_err());

    futures::executor::block_on(effects.dispose());
    assert!(table
        .check_principal_permission(&member, "agistack.plan-todo:write")
        .is_err());
}

#[test]
fn platform_superadmin_and_global_plugin_permission_defaults() {
    let table = PermissionGrantTable::new();
    let desktop = PrincipalContext::local_desktop();
    assert_eq!(desktop.auth_method, "local_ipc");
    assert!(desktop.is_platform_superadmin());
    assert!(PrincipalContext::system().is_platform_superadmin());
    assert!(!PrincipalContext::anonymous("default").is_platform_superadmin());

    let cloud_superadmin = PrincipalContext {
        tenant_id: "default".into(),
        user_id: "usr-root".into(),
        email: "root@cloud.test".into(),
        role: "superadmin".into(),
        permissions: table.effective_permissions_for_role("superadmin"),
        auth_method: "jwt".into(),
    };
    assert!(cloud_superadmin.is_platform_superadmin());
    assert!(cloud_superadmin.permissions.contains("*"));
    assert!(table
        .check_principal_permission(&cloud_superadmin, HOST_PERM_PLUGINS_MANAGE)
        .is_ok());
    assert!(table
        .check_principal_permission(&cloud_superadmin, HOST_PERM_PLUGINS_INSPECT)
        .is_ok());
    assert!(table
        .check_principal_permission(&cloud_superadmin, HOST_PERM_PERMISSIONS_MANAGE)
        .is_ok());
    assert!(table
        .check_principal_permission(&cloud_superadmin, "custom.plugin:action")
        .is_ok());

    for role in ["owner", "admin", "member", "viewer"] {
        let p = PrincipalContext {
            tenant_id: "acme".into(),
            user_id: format!("usr-{role}"),
            email: format!("{role}@acme.test"),
            role: role.into(),
            permissions: table.effective_permissions_for_role(role),
            auth_method: "jwt".into(),
        };
        assert!(
            !p.is_platform_superadmin(),
            "cloud tenant role '{role}' must never be platform superadmin"
        );
    }

    let effects = EffectStack::new();
    table.register_declared_permissions(
        "agistack.demo",
        &[DeclaredPermission {
            id: "agistack.demo:write".into(),
            description: "Demo write".into(),
            default_roles: vec!["owner".into(), "admin".into(), "member".into()],
        }],
        &effects,
    );

    let cloud_owner = PrincipalContext {
        tenant_id: "acme".into(),
        user_id: "usr-owner".into(),
        email: "owner@acme.test".into(),
        role: "owner".into(),
        permissions: table.effective_permissions_for_role("owner"),
        auth_method: "jwt".into(),
    };
    assert!(
        !cloud_owner.permissions.contains("*"),
        "cloud tenant owner must NOT receive wildcard '*'"
    );
    for superadmin_only in [
        HOST_PERM_PLUGINS_MANAGE,
        HOST_PERM_PLUGINS_INSPECT,
        HOST_PERM_PERMISSIONS_MANAGE,
        HOST_PERM_EVENTS_PUBLISH,
    ] {
        assert!(
            table
                .check_principal_permission(&cloud_owner, superadmin_only)
                .is_err(),
            "cloud tenant owner must be denied {superadmin_only}"
        );
    }
    for allowed in [
        HOST_PERM_TENANTS_ADMIN,
        HOST_PERM_USERS_MANAGE,
        HOST_PERM_EVENTS_INSPECT,
        HOST_PERM_ROUTES_INSPECT,
        "agistack.demo:write",
    ] {
        assert!(
            table
                .check_principal_permission(&cloud_owner, allowed)
                .is_ok(),
            "cloud tenant owner must be allowed {allowed}"
        );
    }

    let admin_perms = table.effective_permissions_for_role("admin");
    assert!(!admin_perms.contains("*"));
    assert!(!admin_perms.contains(HOST_PERM_PLUGINS_MANAGE));
    assert!(!admin_perms.contains(HOST_PERM_PLUGINS_INSPECT));
    assert!(!admin_perms.contains(HOST_PERM_PERMISSIONS_MANAGE));
    assert!(!admin_perms.contains(HOST_PERM_EVENTS_PUBLISH));
    assert!(admin_perms.contains(HOST_PERM_USERS_MANAGE));
    assert!(admin_perms.contains(HOST_PERM_TENANTS_ADMIN));
    assert!(admin_perms.contains(HOST_PERM_EVENTS_INSPECT));
    assert!(admin_perms.contains(HOST_PERM_ROUTES_INSPECT));

    for role in ["member", "viewer"] {
        let perms = table.effective_permissions_for_role(role);
        assert!(
            !perms.contains(HOST_PERM_EVENTS_INSPECT),
            "{role} must NOT receive {HOST_PERM_EVENTS_INSPECT}"
        );
        assert!(
            !perms.contains(HOST_PERM_ROUTES_INSPECT),
            "{role} must NOT receive {HOST_PERM_ROUTES_INSPECT}"
        );
        let principal = PrincipalContext {
            tenant_id: "acme".into(),
            user_id: format!("usr-{role}"),
            email: format!("{role}@acme.test"),
            role: role.into(),
            permissions: perms,
            auth_method: "jwt".into(),
        };
        assert!(table
            .check_principal_permission(&principal, HOST_PERM_EVENTS_INSPECT)
            .is_err());
        assert!(table
            .check_principal_permission(&principal, HOST_PERM_ROUTES_INSPECT)
            .is_err());
    }
    assert!(table
        .check_principal_permission(&PrincipalContext::local_desktop(), HOST_PERM_EVENTS_INSPECT)
        .is_ok());
    assert!(table
        .check_principal_permission(&PrincipalContext::local_desktop(), HOST_PERM_ROUTES_INSPECT)
        .is_ok());
}

#[test]
fn default_permissions_for_role_matches_effective_permissions_and_includes_plugin_grants() {
    let table = PermissionGrantTable::new();
    let effects = EffectStack::new();
    table.register_declared_permissions(
        "agistack.demo",
        &[DeclaredPermission {
            id: "agistack.demo:read".into(),
            description: "Read demo".into(),
            default_roles: vec!["owner".into(), "admin".into(), "member".into()],
        }],
        &effects,
    );

    for role in ["superadmin", "owner", "admin", "member", "viewer"] {
        let expected: Vec<String> = table
            .effective_permissions_for_role(role)
            .into_iter()
            .collect();
        assert_eq!(table.default_permissions_for_role(role), expected);
    }
    assert_eq!(
        table.default_permissions_for_role("superadmin"),
        vec!["*".to_string()]
    );
    assert!(table
        .default_permissions_for_role("member")
        .contains(&"agistack.demo:read".to_string()));
    assert!(!table
        .default_permissions_for_role("member")
        .contains(&HOST_PERM_TENANTS_ADMIN.to_string()));
}

#[test]
fn apply_effective_platform_superadmin_downgrades_revoked_and_promotes_bound() {
    let table = PermissionGrantTable::new();
    let effects = EffectStack::new();
    table.register_declared_permissions(
        "agistack.demo",
        &[DeclaredPermission {
            id: "agistack.demo:read".into(),
            description: "Read demo".into(),
            default_roles: vec!["member".into()],
        }],
        &effects,
    );
    let member_perms = table.default_permissions_for_role("member");
    let super_perms = table.default_permissions_for_role("superadmin");

    // 1. Revoked bootstrap superadmin is downgraded to member and stripped of `*`/admin perms.
    let mut revoked_bootstrap = PrincipalContext {
        tenant_id: "default".into(),
        user_id: "usr-boot".into(),
        email: "boot@cloud.test".into(),
        role: "superadmin".into(),
        permissions: BTreeSet::from(["*".to_string(), HOST_PERM_PLUGINS_MANAGE.to_string()]),
        auth_method: "jwt".into(),
    };
    revoked_bootstrap.apply_effective_platform_superadmin(
        false,
        member_perms.clone(),
        super_perms.clone(),
    );
    assert_eq!(revoked_bootstrap.role, "member");
    assert!(!revoked_bootstrap.is_platform_superadmin());
    assert!(!revoked_bootstrap.permissions.contains("*"));
    assert!(!revoked_bootstrap
        .permissions
        .contains(HOST_PERM_PLUGINS_MANAGE));
    assert!(revoked_bootstrap.permissions.contains("agistack.demo:read"));

    // 2. Promoted member gains superadmin role and merged deduplicated superadmin permissions.
    let mut promoted = PrincipalContext {
        tenant_id: "acme".into(),
        user_id: "usr-prom".into(),
        email: "prom@acme.test".into(),
        role: "member".into(),
        permissions: BTreeSet::from(["agistack.demo:read".to_string()]),
        auth_method: "jwt".into(),
    };
    promoted.apply_effective_platform_superadmin(
        true,
        member_perms.clone(),
        vec!["*".into(), "agistack.demo:read".into(), "*".into()],
    );
    assert_eq!(promoted.role, "superadmin");
    assert!(promoted.is_platform_superadmin());
    assert!(promoted.permissions.contains("*"));
    assert!(promoted.permissions.contains("agistack.demo:read"));
    assert_eq!(promoted.permissions.len(), 2);

    // 3. Regular owner with is_platform_superadmin=false keeps owner role and permissions.
    let mut owner = PrincipalContext {
        tenant_id: "acme".into(),
        user_id: "usr-owner".into(),
        email: "owner@acme.test".into(),
        role: "owner".into(),
        permissions: table.effective_permissions_for_role("owner"),
        auth_method: "jwt".into(),
    };
    let owner_before = owner.clone();
    owner.apply_effective_platform_superadmin(false, member_perms, super_perms);
    assert_eq!(owner, owner_before);
}
