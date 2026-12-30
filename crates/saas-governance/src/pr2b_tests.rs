//! Unit tests for PR-2B governance fixes and PG/InMemory parity invariants.

use agistack_admin_contracts::{
    AdminApiKeyDto, AdminApiKeyStatus, AdminTenantStatus, ExternalProviderKind,
    ExternalTemplateDto, FreshnessState, PlatformAuditAccessKind, PlatformAuditOutcome,
    PlatformRoleDto, SandboxAttributionStatus,
};
use serde_json::json;

use crate::{
    default_capabilities_for_kind, default_limitations_note, now_ms, AuditQueryFilter,
    ExternalResourceStore, GovernanceError, InMemoryExternalResourceStore,
    InMemoryPlatformAuditStore, InMemoryPlatformAuthStore, NewAuditEvent, PlatformAuditStore,
    PlatformAuthStore, RecordWebhookInput, UpsertProviderInput, UpsertSandboxInstanceInput,
};

fn make_api_key(id: &str, tenant_id: &str, user_id: &str, now: i64) -> AdminApiKeyDto {
    AdminApiKeyDto {
        id: id.into(),
        tenant_id: tenant_id.into(),
        user_id: user_id.into(),
        name: id.into(),
        key_prefix: "as_sk_test".into(),
        role: "member".into(),
        token_kind: "api_key".into(),
        device_id: None,
        created_at_ms: now,
        last_used_at_ms: None,
        expires_at_ms: None,
        revoked_at_ms: None,
        active: true,
        status: AdminApiKeyStatus::Active,
    }
}

fn provider_input(id: &str, name: &str, url: &str) -> UpsertProviderInput {
    UpsertProviderInput {
        provider_id: id.into(),
        kind: ExternalProviderKind::CubeSandbox,
        display_name: name.into(),
        endpoint_url: url.into(),
        domain: None,
        secret_record_key: None,
        operator_cr_ref: None,
        enabled: true,
        capabilities: default_capabilities_for_kind(ExternalProviderKind::CubeSandbox),
        limitations_note: default_limitations_note(ExternalProviderKind::CubeSandbox).into(),
    }
}

#[tokio::test]
async fn in_memory_audit_query_matches_action_literally_without_wildcards() {
    let audit = InMemoryPlatformAuditStore::new();
    for action in [
        "admin.tenant_suspend",
        "admin.tenantXsuspend",
        "quota.100%_alert",
        "quota.100000_alert",
        r"path.a\b",
        "path.ab",
    ] {
        audit
            .record(NewAuditEvent {
                trace_id: "tr-lit".into(),
                actor_user_id: "usr-1".into(),
                actor_role: "superadmin".into(),
                actor_tenant_id: "tenant-a".into(),
                target_tenant_id: Some("tenant-a".into()),
                action: action.into(),
                resource_type: "tenant".into(),
                resource_id: "tenant-a".into(),
                access_kind: PlatformAuditAccessKind::Write,
                outcome: PlatformAuditOutcome::Allowed,
                reason: None,
                summary: json!({}),
            })
            .await
            .unwrap();
    }

    let (rows, total) = audit
        .query(&AuditQueryFilter {
            action: Some("tenant_suspend".into()),
            limit: 50,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(total, 1);
    assert_eq!(rows[0].action, "admin.tenant_suspend");

    let (rows_pct, total_pct) = audit
        .query(&AuditQueryFilter {
            action: Some("100%".into()),
            limit: 50,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(total_pct, 1);
    assert_eq!(rows_pct[0].action, "quota.100%_alert");

    let (rows_bs, total_bs) = audit
        .query(&AuditQueryFilter {
            action: Some(r"a\b".into()),
            limit: 50,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(total_bs, 1);
    assert_eq!(rows_bs[0].action, r"path.a\b");
}

#[tokio::test]
async fn in_memory_list_users_scoped_hides_cross_tenant_memberships_and_preserves_platform_role() {
    let auth = InMemoryPlatformAuthStore::new();
    auth.create_tenant("tenant-a", "Tenant A", "standard")
        .await
        .unwrap();
    auth.create_tenant("tenant-b", "Tenant B", "standard")
        .await
        .unwrap();

    // User is legacy superadmin in tenant-b and regular member in tenant-a.
    let user = auth
        .create_user(
            "dual@example.test",
            "Dual User",
            "StrongPass123!",
            "tenant-b",
            "superadmin",
        )
        .await
        .unwrap();
    auth.assign_membership("tenant-a", &user.id, "member")
        .await
        .unwrap();

    // Scoped listing for tenant-a MUST NOT leak tenant-b membership, while still reporting PlatformSuperadmin.
    let scoped = auth.list_users(Some("tenant-a")).await.unwrap();
    assert_eq!(scoped.len(), 1);
    assert_eq!(scoped[0].memberships.len(), 1);
    assert_eq!(scoped[0].memberships[0].tenant_id, "tenant-a");
    assert_eq!(scoped[0].memberships[0].role, "member");
    assert_eq!(
        scoped[0].platform_role,
        Some(PlatformRoleDto::PlatformSuperadmin)
    );

    // Revoking platform role clears platform_role even when scoped.
    assert!(auth.revoke_platform_role(&user.id).await.unwrap());
    let scoped_after = auth.list_users(Some("tenant-a")).await.unwrap();
    assert_eq!(scoped_after[0].memberships.len(), 1);
    assert_eq!(scoped_after[0].platform_role, None);

    // Unscoped listing still shows both memberships.
    let all = auth.list_users(None).await.unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].memberships.len(), 2);
}

#[tokio::test]
async fn in_memory_remove_membership_revokes_tenant_sessions_and_api_keys_atomically() {
    let auth = InMemoryPlatformAuthStore::new();
    auth.create_tenant("tenant-a", "Tenant A", "standard")
        .await
        .unwrap();
    auth.create_tenant("tenant-b", "Tenant B", "standard")
        .await
        .unwrap();
    let user = auth
        .create_user(
            "member@example.test",
            "Member",
            "StrongPass123!",
            "tenant-a",
            "member",
        )
        .await
        .unwrap();
    auth.assign_membership("tenant-b", &user.id, "member")
        .await
        .unwrap();

    let now = now_ms();
    let sess_a = auth
        .create_session(&user.id, "tenant-a", "hash-a", now + 60_000)
        .await
        .unwrap();
    let sess_b = auth
        .create_session(&user.id, "tenant-b", "hash-b", now + 60_000)
        .await
        .unwrap();
    auth.seed_api_key(make_api_key("key-a-1", "tenant-a", &user.id, now));
    auth.seed_api_key(make_api_key("key-b-1", "tenant-b", &user.id, now));

    assert!(auth.remove_membership("tenant-a", &user.id).await.unwrap());
    assert!(!auth.remove_membership("tenant-a", &user.id).await.unwrap());

    // Tenant A session and API key must BOTH be revoked.
    assert!(!auth.is_session_active(&sess_a.session_id).await.unwrap());
    let keys_a = auth.list_api_keys("tenant-a").await.unwrap();
    assert_eq!(keys_a.len(), 1);
    assert_eq!(keys_a[0].status, AdminApiKeyStatus::Revoked);
    assert!(!keys_a[0].active);
    assert!(keys_a[0].revoked_at_ms.is_some());

    // Tenant B session and API key must remain active.
    assert!(auth.is_session_active(&sess_b.session_id).await.unwrap());
    let keys_b = auth.list_api_keys("tenant-b").await.unwrap();
    assert_eq!(keys_b.len(), 1);
    assert_eq!(keys_b[0].status, AdminApiKeyStatus::Active);
    assert!(keys_b[0].active);
}

#[tokio::test]
async fn in_memory_tenant_suspended_at_preserves_original_timestamp_and_clears_on_reactivate() {
    let auth = InMemoryPlatformAuthStore::new();
    let created = auth
        .create_tenant("tenant-sus", "Sus", "standard")
        .await
        .unwrap();
    assert_eq!(created.suspended_at_ms, None);

    let suspended = auth
        .update_tenant("tenant-sus", None, None, Some(AdminTenantStatus::Suspended))
        .await
        .unwrap();
    let first_ts = suspended
        .suspended_at_ms
        .expect("suspended_at_ms set on suspend");

    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let deprov = auth
        .update_tenant(
            "tenant-sus",
            Some("Sus Renamed"),
            None,
            Some(AdminTenantStatus::Deprovisioning),
        )
        .await
        .unwrap();
    assert_eq!(
        deprov.suspended_at_ms,
        Some(first_ts),
        "transitioning Suspended -> Deprovisioning must preserve original suspended_at_ms"
    );

    let active = auth
        .update_tenant("tenant-sus", None, None, Some(AdminTenantStatus::Active))
        .await
        .unwrap();
    assert_eq!(active.suspended_at_ms, None);
}

#[tokio::test]
async fn in_memory_external_resources_validation_freshness_stale_and_cascade_delete() {
    let ext = InMemoryExternalResourceStore::new();

    // Validation on upsert_provider: empty display_name & invalid URL must fail.
    assert!(matches!(
        ext.upsert_provider(provider_input("", "Cube", "https://cube.internal"))
            .await,
        Err(GovernanceError::Validation(_))
    ));
    assert!(matches!(
        ext.upsert_provider(provider_input("cube-1", "   ", "https://cube.internal"))
            .await,
        Err(GovernanceError::Validation(_))
    ));
    assert!(matches!(
        ext.upsert_provider(provider_input("cube-1", "Cube", "ftp://bad.internal"))
            .await,
        Err(GovernanceError::Validation(_))
    ));
    assert!(matches!(
        ext.upsert_provider(provider_input("cube-1", "Cube", "not-a-url"))
            .await,
        Err(GovernanceError::Validation(_))
    ));

    let created = ext
        .upsert_provider(provider_input(
            "cube-1",
            "Cube",
            "https://cube.internal:3000",
        ))
        .await
        .unwrap();
    assert_eq!(created.freshness, FreshnessState::Unknown);

    // Recent health check -> Fresh.
    let now = now_ms();
    let fresh = ext
        .update_provider_health("cube-1", "healthy", now)
        .await
        .unwrap();
    assert_eq!(fresh.freshness, FreshnessState::Fresh);

    // Old health check beyond stale threshold -> Stale on both update & read.
    let stale_ts = now - (10 * 60 * 1000);
    let stale = ext
        .update_provider_health("cube-1", "healthy", stale_ts)
        .await
        .unwrap();
    assert_eq!(stale.freshness, FreshnessState::Stale);
    let fetched = ext.get_provider("cube-1").await.unwrap().unwrap();
    assert_eq!(fetched.freshness, FreshnessState::Stale);

    // upsert_templates rejects empty template_id.
    assert!(matches!(
        ext.upsert_templates(
            "cube-1",
            vec![ExternalTemplateDto {
                provider_id: "cube-1".into(),
                template_id: "   ".into(),
                alias: None,
                status: "ready".into(),
                vcpu_millis: None,
                memory_mb: None,
                disk_mb: None,
                allowed_tenants: vec![],
                synced_at_ms: now,
            }]
        )
        .await,
        Err(GovernanceError::Validation(_))
    ));

    // upsert_instance rejects empty external_sandbox_id or empty template_id on new instance.
    assert!(matches!(
        ext.upsert_instance(UpsertSandboxInstanceInput {
            provider_id: "cube-1".into(),
            external_sandbox_id: "".into(),
            tenant_id: None,
            user_id: None,
            session_id: None,
            template_id: "base".into(),
            state: "running".into(),
            attribution: SandboxAttributionStatus::Orphan,
            vcpu_millis: None,
            memory_mb: None,
            encrypted_envd_token: None,
            expires_at_ms: None,
        })
        .await,
        Err(GovernanceError::Validation(_))
    ));
    assert!(matches!(
        ext.upsert_instance(UpsertSandboxInstanceInput {
            provider_id: "cube-1".into(),
            external_sandbox_id: "sbx-new".into(),
            tenant_id: None,
            user_id: None,
            session_id: None,
            template_id: "  ".into(),
            state: "running".into(),
            attribution: SandboxAttributionStatus::Orphan,
            vcpu_millis: None,
            memory_mb: None,
            encrypted_envd_token: None,
            expires_at_ms: None,
        })
        .await,
        Err(GovernanceError::Validation(_))
    ));

    // record_webhook_receipt rejects empty delivery_id / event_type / external_resource_id.
    assert!(matches!(
        ext.record_webhook_receipt(RecordWebhookInput {
            provider_id: "cube-1".into(),
            delivery_id: "".into(),
            event_type: "sandbox.killed".into(),
            external_resource_id: "sbx-1".into(),
            tenant_id: None,
            payload: json!({}),
            processed_status: "processed".into(),
        })
        .await,
        Err(GovernanceError::Validation(_))
    ));
    assert!(matches!(
        ext.record_webhook_receipt(RecordWebhookInput {
            provider_id: "cube-1".into(),
            delivery_id: "del-1".into(),
            event_type: "".into(),
            external_resource_id: "sbx-1".into(),
            tenant_id: None,
            payload: json!({}),
            processed_status: "processed".into(),
        })
        .await,
        Err(GovernanceError::Validation(_))
    ));

    // Valid webhook receipt is cascade-deleted when provider is deleted (matching PG FK CASCADE).
    ext.record_webhook_receipt(RecordWebhookInput {
        provider_id: "cube-1".into(),
        delivery_id: "del-cascade".into(),
        event_type: "sandbox.killed".into(),
        external_resource_id: "sbx-1".into(),
        tenant_id: None,
        payload: json!({}),
        processed_status: "processed".into(),
    })
    .await
    .unwrap();
    assert_eq!(
        ext.list_webhook_receipts(Some("cube-1"), None, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(ext.delete_provider("cube-1").await.unwrap());
    assert!(ext
        .list_webhook_receipts(Some("cube-1"), None, 10)
        .await
        .unwrap()
        .is_empty());
}

#[test]
fn redact_audit_json_normalizes_hyphenated_and_auth_secret_keys() {
    let input = json!({
        "x-api-key": "KEY-HYPHEN-SECRET",
        "private-key": "PRIV-HYPHEN-SECRET",
        "access-key": "ACCESS-HYPHEN-SECRET",
        "bearer": "BEARER-SECRET",
        "passphrase": "PASS-PHRASE-SECRET",
        "nested": {
            "X-API-KEY": "UPPER-HYPHEN-SECRET",
            "display-name": "safe-value"
        }
    });
    let redacted = crate::redact_audit_json(&input);
    let dumped = serde_json::to_string(&redacted).unwrap();
    for secret in [
        "KEY-HYPHEN-SECRET",
        "PRIV-HYPHEN-SECRET",
        "ACCESS-HYPHEN-SECRET",
        "BEARER-SECRET",
        "PASS-PHRASE-SECRET",
        "UPPER-HYPHEN-SECRET",
    ] {
        assert!(
            !dumped.contains(secret),
            "redact_audit_json failed to scrub '{secret}': {dumped}"
        );
    }
    assert_eq!(redacted["x-api-key"], "[REDACTED]");
    assert_eq!(redacted["private-key"], "[REDACTED]");
    assert_eq!(redacted["access-key"], "[REDACTED]");
    assert_eq!(redacted["bearer"], "[REDACTED]");
    assert_eq!(redacted["passphrase"], "[REDACTED]");
    assert_eq!(redacted["nested"]["X-API-KEY"], "[REDACTED]");
    assert_eq!(redacted["nested"]["display-name"], "safe-value");
}
