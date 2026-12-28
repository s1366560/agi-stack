use super::*;

#[test]
fn defect16_schedule_scope_purge_and_superadmin_filter_defense_in_depth() {
    for ok in ["tenant:tenant-a", "sess-1", "tenant-a"] {
        assert_eq!(validate_schedule_scope(ok).as_deref(), Ok(ok));
    }
    let bad = ["", " sess", "tenant:", "tenant: a", "TENANT:a", "a\nb"];
    for s in bad {
        assert!(validate_schedule_scope(s).is_err(), "{s}");
    }
    assert!(is_tenant_schedule_scope("TENANT:default"));
    assert!(!is_tenant_schedule_scope("中文会话ID"));

    let mk = |o: &str, sc: &str, wide| ScheduleOwnerMeta {
        owner_tenant_id: o.into(),
        owner_user_id: None,
        scope_id: sc.into(),
        purged: false,
        tenant_wide: wide,
        legacy_id: None,
        session_created_at_ms: None,
        prompt_only: false,
    };
    let spoof = mk("tenant-b", "tenant:default", Some(false));
    let legit = mk("tenant-a", "tenant:tenant-a", Some(true));
    let vis = |sc, m, q| superadmin_schedule_visible(sc, Some(m), "default", "tenant:default", q);
    assert!(should_purge_session_schedule(
        &spoof,
        "tenant:default",
        "tenant-b"
    ));
    assert!(!should_purge_session_schedule(
        &legit,
        "tenant:tenant-a",
        "tenant-a"
    ));
    assert!(!vis("tenant:default", &spoof, None));
    assert!(!vis("tenant:default", &spoof, Some("tenant:default")));
    assert!(vis("tenant:tenant-a", &legit, Some("tenant:tenant-a")));
}

#[test]
fn schedule_route_reader_has_no_cloud_administrator_or_write_grant() {
    let p = worker::route_reader("cloud", "default", "local-owner").unwrap();
    assert_eq!(p.user_id, "local-owner");
    assert_eq!(p.role, "member");
    assert!(p.permissions.is_empty());
    assert!(!p.is_platform_superadmin());
    assert!(worker::route_reader("cloud", "default", "").is_none());
    assert!(worker::route_reader("desktop", "other", "local-owner").is_none());
    assert!(worker::route_reader("desktop", "default", "other").is_none());
    assert!(worker::route_reader("desktop", "default", "local-owner").is_some());
}
