use super::*;
use agistack_admin_contracts::TenantQuotaLimitsDto;
use agistack_api::ApiQuotaDimension;
use agistack_harness::runtime::ModelTokenUsageRecord;
use agistack_saas_governance::PlatformAuthStore;

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL or DATABASE_URL pointing to PostgreSQL"]
async fn pg_tenant_governance_guard_enforces_renewable_turn_quota_and_rejects_settled_replay() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL").or_else(|_| std::env::var("DATABASE_URL"))
    else {
        return;
    };
    let pg = PgStore::connect(&url, 4).await.expect("connect pg");
    pg.migrate().await.expect("migrate pg");
    let guard = PgTenantGovernanceGuard::new(&pg);
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let tid = format!("tenant-gw-{suffix}");
    guard
        .auth
        .create_tenant(&tid, "GW Test", "standard")
        .await
        .unwrap();
    guard
        .quota
        .upsert_policy(
            &tid,
            0,
            "enforce",
            TenantQuotaLimitsDto {
                max_concurrent_turns: Some(1),
                ..Default::default()
            },
            "test-admin",
        )
        .await
        .unwrap();

    let key = format!("turn:{tid}:s1:a1:seg-0");
    let lease = guard
        .reserve_turn(&tid, "session/s1", &key, 2_000)
        .await
        .unwrap();
    let renewed = guard
        .renew_turn_reservation(&tid, &lease.reservation_id, 60_000)
        .await
        .unwrap();
    assert!(renewed.lease_expires_at_ms > lease.lease_expires_at_ms);

    // Concurrency cap 1 blocks a second distinct turn while first is active.
    let over = guard
        .reserve_turn(
            &tid,
            "session/s2",
            &format!("turn:{tid}:s2:a2:seg-0"),
            2_000,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        over,
        TurnQuotaRejection::QuotaExceeded { limit: 1, .. }
    ));

    // Release and verify historical settled receipt replay is REJECTED (never treated as active).
    guard.release_turn_reservation(&lease.reservation_id).await;
    let stale_replay = guard
        .reserve_turn(&tid, "session/s1", &key, 2_000)
        .await
        .unwrap_err();
    assert!(matches!(stale_replay, TurnQuotaRejection::LeaseLost(_)));

    // Suspending tenant blocks both reserve_turn and renew_turn_reservation.
    let fresh = guard
        .reserve_turn(
            &tid,
            "session/s1",
            &format!("turn:{tid}:s1:a1:seg-1"),
            5_000,
        )
        .await
        .unwrap();
    guard
        .auth
        .update_tenant(&tid, None, None, Some(AdminTenantStatus::Suspended))
        .await
        .unwrap();
    assert!(matches!(
        guard
            .renew_turn_reservation(&tid, &fresh.reservation_id, 5_000)
            .await,
        Err(TurnQuotaRejection::TenantSuspended(_))
    ));
    assert!(matches!(
        guard
            .reserve_turn(
                &tid,
                "session/s1",
                &format!("turn:{tid}:s1:a1:seg-2"),
                5_000
            )
            .await,
        Err(TurnQuotaRejection::TenantSuspended(_))
    ));
    guard.release_turn_reservation(&fresh.reservation_id).await;
    assert_eq!(
        guard
            .quota
            .list_reservations(&tid, true)
            .await
            .unwrap()
            .len(),
        0
    );
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL or DATABASE_URL pointing to PostgreSQL"]
async fn pg_tenant_governance_guard_enforces_pr1a_session_user_role_and_status_revocation() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL").or_else(|_| std::env::var("DATABASE_URL"))
    else {
        return;
    };
    let pg = PgStore::connect(&url, 4).await.expect("connect pg");
    pg.migrate().await.expect("migrate pg");
    let guard = PgTenantGovernanceGuard::new(&pg);
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let tid = format!("tenant-pr1a-{suffix}");
    guard
        .auth
        .create_tenant(&tid, "PR1A Wiring", "standard")
        .await
        .unwrap();

    let email = format!("u-{suffix}@pr1a.local");
    let created = guard
        .auth
        .create_user(&email, "User", "Pass1234!", &tid, "superadmin")
        .await
        .unwrap();
    let uid = created.id;
    let now = now_ms();

    let principal = PrincipalContext {
        tenant_id: tid.clone(),
        user_id: uid.clone(),
        email: email.clone(),
        role: "superadmin".into(),
        permissions: Default::default(),
        auth_method: "jwt".into(),
    };

    assert!(matches!(
        guard
            .verify_principal_access(&principal, Some("auth-missing"))
            .await,
        Err(GovernanceDenial::SessionRevoked(_))
    ));

    let sid = format!("auth-{suffix}");
    guard
        .record_login_session(&sid, &uid, &tid, "tokhash", now + 60_000)
        .await
        .unwrap();
    let ok = guard
        .verify_principal_access(&principal, Some(&sid))
        .await
        .unwrap();
    assert!(ok.is_platform_superadmin);

    let delegated_key = PrincipalContext {
        role: "member".into(),
        auth_method: "api_key".into(),
        ..principal.clone()
    };
    assert!(
        !guard
            .verify_principal_access(&delegated_key, None)
            .await
            .unwrap()
            .is_platform_superadmin
    );
    let delegated_dev = PrincipalContext {
        role: "member".into(),
        auth_method: "device_token".into(),
        ..principal.clone()
    };
    assert!(
        !guard
            .verify_principal_access(&delegated_dev, None)
            .await
            .unwrap()
            .is_platform_superadmin
    );

    guard
        .auth
        .set_platform_role(
            &uid,
            agistack_admin_contracts::PlatformRoleDto::PlatformSuperadmin,
            vec![],
            "test-admin",
        )
        .await
        .unwrap();
    assert!(guard.auth.revoke_platform_role(&uid).await.unwrap());
    let downgraded = guard
        .verify_principal_access(&principal, Some(&sid))
        .await
        .unwrap();
    assert!(!downgraded.is_platform_superadmin);

    assert!(guard.revoke_login_session(&sid).await.unwrap());
    assert!(!guard.revoke_login_session(&sid).await.unwrap());
    assert!(matches!(
        guard.verify_principal_access(&principal, Some(&sid)).await,
        Err(GovernanceDenial::SessionRevoked(_))
    ));

    guard
        .auth
        .update_user(&uid, None, Some(false))
        .await
        .unwrap();
    let api_key_principal = PrincipalContext {
        auth_method: "api_key".into(),
        ..principal.clone()
    };
    assert!(matches!(
        guard
            .verify_principal_access(&api_key_principal, None)
            .await,
        Err(GovernanceDenial::UserInactive(_))
    ));
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL or DATABASE_URL pointing to PostgreSQL"]
async fn pg_tenant_governance_guard_enforces_api_sessions_and_monthly_tokens_d4() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL").or_else(|_| std::env::var("DATABASE_URL"))
    else {
        return;
    };
    let pg = PgStore::connect(&url, 4).await.expect("connect pg");
    pg.migrate().await.expect("migrate pg");
    let guard = PgTenantGovernanceGuard::new(&pg);
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let tid = format!("tenant-pr2a-{suffix}");
    guard
        .auth
        .create_tenant(&tid, "PR2A Wiring", "standard")
        .await
        .unwrap();
    guard
        .quota
        .upsert_policy(
            &tid,
            0,
            "enforce",
            TenantQuotaLimitsDto {
                max_members: Some(1),
                max_api_keys: Some(1),
                max_ui_leases: Some(1),
                max_sessions: Some(1),
                max_monthly_model_tokens: Some(100),
                ..Default::default()
            },
            "test-admin",
        )
        .await
        .unwrap();

    // 1. API quotas (`Members`, `ApiKeys`, `UiLeases`) reserve and enforce limits.
    for (dim, prefix) in [
        (ApiQuotaDimension::Members, "m"),
        (ApiQuotaDimension::ApiKeys, "k"),
        (ApiQuotaDimension::UiLeases, "u"),
    ] {
        let r1 = guard
            .reserve_api_quota(&tid, dim, 1, "ref1", &format!("{prefix}-1-{suffix}"))
            .await
            .unwrap()
            .expect("reservation");
        let over = guard
            .reserve_api_quota(&tid, dim, 1, "ref2", &format!("{prefix}-2-{suffix}"))
            .await
            .unwrap_err();
        assert!(matches!(over, GovernanceDenial::QuotaExceeded(_)));
        guard.release_api_quota(&r1).await;
    }

    // 2. Sessions quota enforces cap and releases cleanly.
    let s1 = guard
        .reserve_session(&tid, "sess-1", &format!("sess-1-{suffix}"))
        .await
        .unwrap()
        .expect("session res");
    let s_over = guard
        .reserve_session(&tid, "sess-2", &format!("sess-2-{suffix}"))
        .await
        .unwrap_err();
    assert!(matches!(
        s_over,
        TurnQuotaRejection::QuotaExceeded { limit: 1, .. }
    ));
    guard.release_quota_reservation(&s1).await;

    // 3. MonthlyModelTokens (D-4): default `count_cache_tokens = false` bills input + output only.
    guard.check_monthly_token_budget(&tid).await.unwrap();
    guard
        .record_model_token_usage(ModelTokenUsageRecord {
            tenant_id: tid.clone(),
            user_id: None,
            session_id: "sess-1".into(),
            provider_id: "anthropic".into(),
            model_id: "claude-sonnet".into(),
            resource_ref: "session/sess-1/turn/1/step/1".into(),
            idempotency_key: format!("tok-1-{suffix}"),
            input_tokens: 30,
            output_tokens: 50,
            cache_read_tokens: 100,
            cache_creation_tokens: 20,
        })
        .await
        .unwrap();
    // 30 + 50 = 80 < 100 -> still allowed!
    guard.check_monthly_token_budget(&tid).await.unwrap();

    // With `count_cache_tokens = true`, a step with cache tokens pushes over 100.
    let cache_billing_guard = guard.with_count_cache_tokens(true);
    cache_billing_guard
        .record_model_token_usage(ModelTokenUsageRecord {
            tenant_id: tid.clone(),
            user_id: None,
            session_id: "sess-1".into(),
            provider_id: "anthropic".into(),
            model_id: "claude-sonnet".into(),
            resource_ref: "session/sess-1/turn/1/step/2".into(),
            idempotency_key: format!("tok-2-{suffix}"),
            input_tokens: 5,
            output_tokens: 5,
            cache_read_tokens: 10,
            cache_creation_tokens: 5,
        })
        .await
        .unwrap();
    // 80 + 25 = 105 >= 100 -> blocked!
    let tok_over = cache_billing_guard
        .check_monthly_token_budget(&tid)
        .await
        .unwrap_err();
    assert!(matches!(
        tok_over,
        TurnQuotaRejection::QuotaExceeded { limit: 100, .. }
    ));

    // In `audit_only` mode, monthly token budget logs warning and allows!
    guard
        .quota
        .upsert_policy(
            &tid,
            1,
            "audit_only",
            TenantQuotaLimitsDto {
                max_monthly_model_tokens: Some(100),
                ..Default::default()
            },
            "test-admin",
        )
        .await
        .unwrap();
    cache_billing_guard
        .check_monthly_token_budget(&tid)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL or DATABASE_URL pointing to PostgreSQL"]
async fn pg_host_platform_audit_sink_persists_redacted_events_and_escapes_like_queries() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL").or_else(|_| std::env::var("DATABASE_URL"))
    else {
        return;
    };
    let pg = PgStore::connect(&url, 4).await.expect("connect pg");
    pg.migrate().await.expect("migrate pg");
    let sink = PgHostPlatformAuditSink::from_pg(&pg);
    let store = PgPlatformAuditStore::new(pg.pool().clone());
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let tid = format!("tenant-aud-{suffix}");
    let exact_action = format!("auth.api_key_create_{suffix}");
    let decoy_action = format!("auth.apiXkeyXcreateX{suffix}");

    for action in [&exact_action, &decoy_action] {
        sink.record(HostPlatformAuditEvent {
            trace_id: format!("tr-{suffix}"),
            actor_user_id: "usr-super".into(),
            actor_role: "superadmin".into(),
            actor_tenant_id: "default".into(),
            target_tenant_id: Some(tid.clone()),
            action: action.clone(),
            resource_type: "api_key".into(),
            resource_id: "key-1".into(),
            access_kind: HostAuditAccessKind::Write,
            outcome: HostAuditOutcome::Allowed,
            reason: None,
            summary: serde_json::json!({
                "label": "ci-key",
                "plaintext": "as_sk_NEVER_STORE",
                "password": "NEVER_STORE_PASSWORD",
            }),
        })
        .await
        .unwrap();
    }

    let (rows, total) = store
        .query(&agistack_saas_governance::AuditQueryFilter {
            target_tenant_id: Some(tid),
            action: Some(exact_action.clone()),
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(total, 1);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].action, exact_action);
    let serialized = serde_json::to_string(&rows[0].summary).unwrap();
    assert!(!serialized.contains("as_sk_NEVER_STORE"));
    assert!(!serialized.contains("NEVER_STORE_PASSWORD"));
    assert!(serialized.contains("[REDACTED]"));
}
