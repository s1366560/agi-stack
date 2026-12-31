//! Disposable PostgreSQL 16 integration tests for PR-2A governance hardening:
//! 1. `client_ui_leases.tenant_id` attribution accurately meters per-tenant `ui_leases` quota (`P0-Q1`).
//! 2. Dimension-scoped `PgQuotaLedger::reserve`, `commit_reservation` expiry/released guards,
//!    and `amount > i64::MAX` validation (`P1-S5`).
//! 3. `run_governance_retention_once` prunes old terminal reservations, expired/revoked sessions,
//!    expired UI leases, and expired confirm redemptions while preserving active/recent rows.
//! 4. `PgConfirmRedemptionStore` + `DoubleConfirmService::verify_and_redeem` blocks replay by
//!    both `jti` and `idempotency_key` (`P1-S7`).

use agistack_admin_contracts::{
    ConfirmSubmissionDto, QuotaDimension, QuotaReservationState, TenantQuotaLimitsDto,
};
use agistack_saas_governance::{
    now_ms, run_governance_retention_once, ConfirmChallengeInput, ConfirmVerifyInput,
    DoubleConfirmService, GovernanceError, PgConfirmRedemptionStore, PgPlatformAuthStore,
    PgQuotaLedger, PlatformAuthStore, QuotaLedger, ReserveOutcome, ReserveQuotaInput,
    DEFAULT_SHORT_RESERVATION_TTL_MS, GOVERNANCE_RETENTION_WINDOW_MS,
};
use serde_json::json;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use uuid::Uuid;

const ALL_MIGRATIONS: &[&str] = &[
    include_str!("../../storage-pg/migrations/0001_initial_schema.sql"),
    include_str!("../../storage-pg/migrations/0002_tenant_isolation_and_checkpoints.sql"),
    include_str!("../../storage-pg/migrations/0003_scoped_journal.sql"),
    include_str!("../../storage-pg/migrations/0004_session_visibility.sql"),
    include_str!("../../storage-pg/migrations/0005_peer_approval_due.sql"),
    include_str!("../../storage-pg/migrations/0006_session_workspace_binding.sql"),
    include_str!("../../storage-pg/migrations/0007_session_documents.sql"),
    include_str!("../../storage-pg/migrations/0008_session_document_bindings.sql"),
    include_str!("../../storage-pg/migrations/0009_workflow_policy_admission.sql"),
    include_str!("../../storage-pg/migrations/0010_policy_publication.sql"),
    include_str!("../../storage-pg/migrations/0011_durable_inbox.sql"),
    include_str!("../../storage-pg/migrations/0012_cloud_shared_state.sql"),
    include_str!("../../storage-pg/migrations/0013_cloud_multi_replica_state.sql"),
    include_str!("../../storage-pg/migrations/0014_saas_admin_governance.sql"),
    include_str!("../../storage-pg/migrations/0015_external_resources.sql"),
    include_str!("../../storage-pg/migrations/0016_cloud_plugin_registry.sql"),
    include_str!("../../storage-pg/migrations/0017_cloud_seed_installations.sql"),
    include_str!("../../storage-pg/migrations/0018_saas_governance_hardening.sql"),
    include_str!("../../storage-pg/migrations/0019_cloud_agent_workspaces.sql"),
    include_str!("../../storage-pg/migrations/0020_saas_i18n_preferences.sql"),
];

async fn isolated_pool(base_url: &str, schema: &str) -> PgPool {
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect(base_url)
        .await
        .expect("connect base TEST_DATABASE_URL");
    sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .execute(&admin)
        .await
        .expect("drop schema");
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .expect("create schema");
    admin.close().await;

    let schema_owned = schema.to_string();
    let pool = PgPoolOptions::new()
        .max_connections(6)
        .after_connect(move |conn, _meta| {
            let s = schema_owned.clone();
            Box::pin(async move {
                sqlx::query(&format!("SET search_path TO {s}, public"))
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(base_url)
        .await
        .expect("connect schema pool");
    for sql in ALL_MIGRATIONS {
        sqlx::raw_sql(sql)
            .execute(&pool)
            .await
            .expect("apply migration");
    }
    pool
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_pr2a_ui_leases_quota_state_machine_retention_and_confirm_replay() {
    let base_url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    let schema = format!("pr2a_gov_{}", &Uuid::new_v4().simple().to_string()[..10]);
    let pool = isolated_pool(&base_url, &schema).await;

    let auth = PgPlatformAuthStore::new(pool.clone());
    let ledger = PgQuotaLedger::new(pool.clone());
    let now = now_ms();

    auth.create_tenant("tenant-a", "Tenant A", "standard")
        .await
        .unwrap();
    auth.create_tenant("tenant-b", "Tenant B", "standard")
        .await
        .unwrap();

    // 1. P0-Q1: client_ui_leases counted by plaintext tenant_id (never hashed owner_tenant).
    for (lid, owner_hash, tid, exp) in [
        ("l-a-1", "sha256_hash_a", "tenant-a", now + 60_000),
        ("l-a-2", "sha256_hash_a", "tenant-a", now + 60_000),
        ("l-a-expired", "sha256_hash_a", "tenant-a", now - 5_000),
        ("l-b-1", "sha256_hash_b", "tenant-b", now + 60_000),
    ] {
        sqlx::query(
            "INSERT INTO client_ui_leases \
             (lease_id, project_id, owner_tenant, tenant_id, owner_user, plugin_id, payload_json, expires_at_ms) \
             VALUES ($1, 'proj-1', $2, $3, 'acct-hash', 'agistack.panel', '{}'::jsonb, $4)",
        )
        .bind(lid)
        .bind(owner_hash)
        .bind(tid)
        .bind(exp)
        .execute(&pool)
        .await
        .unwrap();
    }

    ledger
        .upsert_policy(
            "tenant-a",
            0,
            "enforce",
            TenantQuotaLimitsDto {
                max_ui_leases: Some(2),
                max_concurrent_turns: Some(1),
                ..Default::default()
            },
            "superadmin",
        )
        .await
        .unwrap();

    let summary_a = ledger.summarize_usage("tenant-a").await.unwrap();
    let ui_item_a = summary_a
        .items
        .iter()
        .find(|i| i.dimension == QuotaDimension::UiLeases)
        .unwrap();
    assert_eq!(ui_item_a.used, Some(2));
    assert_eq!(ui_item_a.limit, Some(2));

    let over_ui = ledger
        .reserve(ReserveQuotaInput {
            tenant_id: "tenant-a".into(),
            dimension: QuotaDimension::UiLeases,
            amount: 1,
            resource_ref: "lease-3".into(),
            idempotency_key: "ui-res-over".into(),
            ttl_ms: DEFAULT_SHORT_RESERVATION_TTL_MS,
        })
        .await;
    assert!(matches!(
        over_ui,
        Err(GovernanceError::QuotaExceeded {
            current: 2,
            limit: 2,
            ..
        })
    ));

    // 2. P1-S5: Dimension-scoped ConcurrentTurns reserve + commit_reservation state machine + overflow validation.
    let overflow = ledger
        .reserve(ReserveQuotaInput {
            tenant_id: "tenant-a".into(),
            dimension: QuotaDimension::StorageBytes,
            amount: (i64::MAX as u64) + 1,
            resource_ref: "huge".into(),
            idempotency_key: "pg-overflow".into(),
            ttl_ms: DEFAULT_SHORT_RESERVATION_TTL_MS,
        })
        .await;
    assert!(matches!(overflow, Err(GovernanceError::Validation(_))));

    let ReserveOutcome::Reserved(turn_res) = ledger
        .reserve(ReserveQuotaInput {
            tenant_id: "tenant-a".into(),
            dimension: QuotaDimension::ConcurrentTurns,
            amount: 1,
            resource_ref: "sess/s1".into(),
            idempotency_key: "pg-turn-1".into(),
            ttl_ms: DEFAULT_SHORT_RESERVATION_TTL_MS,
        })
        .await
        .unwrap()
    else {
        panic!("expected Reserved");
    };
    let committed = ledger
        .commit_reservation(&turn_res.reservation_id)
        .await
        .unwrap();
    assert_eq!(committed.state, QuotaReservationState::Committed);

    // Replaying a committed idempotency key fails closed with Conflict.
    assert!(matches!(
        ledger
            .reserve(ReserveQuotaInput {
                tenant_id: "tenant-a".into(),
                dimension: QuotaDimension::ConcurrentTurns,
                amount: 1,
                resource_ref: "sess/s1".into(),
                idempotency_key: "pg-turn-1".into(),
                ttl_ms: DEFAULT_SHORT_RESERVATION_TTL_MS,
            })
            .await,
        Err(GovernanceError::Conflict(_))
    ));

    // Expired active row cannot be committed.
    let ReserveOutcome::Reserved(exp_res) = ledger
        .reserve(ReserveQuotaInput {
            tenant_id: "tenant-a".into(),
            dimension: QuotaDimension::ConcurrentTurns,
            amount: 1,
            resource_ref: "sess/s2".into(),
            idempotency_key: "pg-turn-exp".into(),
            ttl_ms: DEFAULT_SHORT_RESERVATION_TTL_MS,
        })
        .await
        .unwrap()
    else {
        panic!("expected Reserved");
    };
    sqlx::query("UPDATE quota_reservations SET lease_expires_at_ms = $2 WHERE reservation_id = $1")
        .bind(&exp_res.reservation_id)
        .bind(now - 10)
        .execute(&pool)
        .await
        .unwrap();
    assert!(matches!(
        ledger.commit_reservation(&exp_res.reservation_id).await,
        Err(GovernanceError::Conflict(_))
    ));

    // Released row cannot be committed.
    let ReserveOutcome::Reserved(rel_res) = ledger
        .reserve(ReserveQuotaInput {
            tenant_id: "tenant-a".into(),
            dimension: QuotaDimension::ConcurrentTurns,
            amount: 1,
            resource_ref: "sess/s3".into(),
            idempotency_key: "pg-turn-rel".into(),
            ttl_ms: DEFAULT_SHORT_RESERVATION_TTL_MS,
        })
        .await
        .unwrap()
    else {
        panic!("expected Reserved");
    };
    ledger
        .release_reservation(&rel_res.reservation_id)
        .await
        .unwrap();
    assert!(matches!(
        ledger.commit_reservation(&rel_res.reservation_id).await,
        Err(GovernanceError::Conflict(_))
    ));

    // 3. P1-S7: PgConfirmRedemptionStore blocks replay by both jti and idempotency_key.
    assert!(matches!(
        DoubleConfirmService::new(b"short-key"),
        Err(GovernanceError::Validation(_))
    ));
    let confirm_svc = DoubleConfirmService::new(b"pg-confirm-secret-32-bytes-minimum!!")
        .unwrap()
        .with_ttl_ms(60_000);
    let confirm_store = PgConfirmRedemptionStore::new(pool.clone());
    let payload = json!({ "target": "tenant-a" });
    let ch_a = confirm_svc
        .issue_challenge_at(
            ConfirmChallengeInput {
                actor_user_id: "u-admin",
                actor_session_id: Some("auth-sess-1"),
                actor_platform_role: "platform_superadmin",
                action: "tenant_suspend",
                target_ref: "tenant-a",
                payload: &payload,
                impact_summary: "Suspend".into(),
                affected_tenants: vec!["tenant-a".into()],
                rollback_guidance: "Resume".into(),
            },
            now,
        )
        .unwrap();
    let ch_b = confirm_svc
        .issue_challenge_at(
            ConfirmChallengeInput {
                actor_user_id: "u-admin",
                actor_session_id: Some("auth-sess-1"),
                actor_platform_role: "platform_superadmin",
                action: "tenant_suspend",
                target_ref: "tenant-a",
                payload: &payload,
                impact_summary: "Suspend".into(),
                affected_tenants: vec!["tenant-a".into()],
                rollback_guidance: "Resume".into(),
            },
            now,
        )
        .unwrap();

    let ctx = ConfirmVerifyInput {
        actor_user_id: "u-admin",
        actor_session_id: Some("auth-sess-1"),
        actor_platform_role: "platform_superadmin",
        action: "tenant_suspend",
        target_ref: "tenant-a",
        payload: &payload,
    };
    let sub_a = ConfirmSubmissionDto {
        confirm_token: ch_a.confirm_token.clone(),
        confirm_phrase: ch_a.required_phrase.clone(),
        idempotency_key: "pg-confirm-idem-1".into(),
    };

    // Wrong session or wrong platform role rejected before redemption.
    assert!(matches!(
        confirm_svc
            .verify_and_redeem_at(
                &confirm_store,
                &ConfirmVerifyInput {
                    actor_session_id: Some("wrong-sess"),
                    ..ctx
                },
                &sub_a,
                now + 1_000,
            )
            .await,
        Err(GovernanceError::ConfirmationInvalid(_))
    ));
    assert!(matches!(
        confirm_svc
            .verify_and_redeem_at(
                &confirm_store,
                &ConfirmVerifyInput {
                    actor_platform_role: "platform_auditor",
                    ..ctx
                },
                &sub_a,
                now + 1_000,
            )
            .await,
        Err(GovernanceError::ConfirmationInvalid(_))
    ));

    // First valid redemption succeeds.
    confirm_svc
        .verify_and_redeem_at(&confirm_store, &ctx, &sub_a, now + 1_000)
        .await
        .expect("first PG confirm redeem");

    // Replay with same jti + new idempotency key fails closed.
    assert!(matches!(
        confirm_svc
            .verify_and_redeem_at(
                &confirm_store,
                &ctx,
                &ConfirmSubmissionDto {
                    confirm_token: ch_a.confirm_token.clone(),
                    confirm_phrase: ch_a.required_phrase.clone(),
                    idempotency_key: "pg-confirm-idem-2".into(),
                },
                now + 1_000,
            )
            .await,
        Err(GovernanceError::ConfirmationInvalid(_))
    ));

    // Replay with fresh jti + same idempotency key fails closed.
    assert!(matches!(
        confirm_svc
            .verify_and_redeem_at(
                &confirm_store,
                &ctx,
                &ConfirmSubmissionDto {
                    confirm_token: ch_b.confirm_token.clone(),
                    confirm_phrase: ch_b.required_phrase.clone(),
                    idempotency_key: "pg-confirm-idem-1".into(),
                },
                now + 1_000,
            )
            .await,
        Err(GovernanceError::ConfirmationInvalid(_))
    ));

    // 4. Retention cleanup prunes old terminal reservations, old expired/revoked sessions,
    //    expired UI leases, and expired confirm redemptions while keeping active/recent rows.
    let user = auth
        .create_user(
            "ret@tenant-a.test",
            "Ret User",
            "StrongPass123!",
            "tenant-a",
            "member",
        )
        .await
        .unwrap();
    let old_ts = now - GOVERNANCE_RETENTION_WINDOW_MS - 10_000;
    let recent_ts = now - 60_000;
    auth.create_session_with_id("sess-old-exp", &user.id, "tenant-a", "h1", old_ts)
        .await
        .unwrap();
    auth.create_session_with_id("sess-active", &user.id, "tenant-a", "h2", now + 60_000)
        .await
        .unwrap();
    auth.create_session_with_id("sess-old-rev", &user.id, "tenant-a", "h3", now + 60_000)
        .await
        .unwrap();
    sqlx::query("UPDATE user_sessions SET revoked_at_ms = $1 WHERE id = 'sess-old-rev'")
        .bind(old_ts)
        .execute(&pool)
        .await
        .unwrap();
    auth.create_session_with_id("sess-recent-rev", &user.id, "tenant-a", "h4", now + 60_000)
        .await
        .unwrap();
    sqlx::query("UPDATE user_sessions SET revoked_at_ms = $1 WHERE id = 'sess-recent-rev'")
        .bind(recent_ts)
        .execute(&pool)
        .await
        .unwrap();

    // Age `rel_res` past 7 days; keep `committed` and a fresh active reservation.
    sqlx::query("UPDATE quota_reservations SET updated_at_ms = $2 WHERE reservation_id = $1")
        .bind(&rel_res.reservation_id)
        .bind(old_ts)
        .execute(&pool)
        .await
        .unwrap();
    let ReserveOutcome::Reserved(keep_active) = ledger
        .reserve(ReserveQuotaInput {
            tenant_id: "tenant-a".into(),
            dimension: QuotaDimension::ConcurrentTurns,
            amount: 1,
            resource_ref: "sess/keep".into(),
            idempotency_key: "pg-turn-keep".into(),
            ttl_ms: 60_000,
        })
        .await
        .unwrap()
    else {
        panic!("expected Reserved");
    };
    // Even if an active reservation has an old updated_at_ms, retention must NOT delete active rows.
    sqlx::query("UPDATE quota_reservations SET updated_at_ms = $2 WHERE reservation_id = $1")
        .bind(&keep_active.reservation_id)
        .bind(old_ts)
        .execute(&pool)
        .await
        .unwrap();

    // Insert an expired confirm redemption row alongside our active one.
    sqlx::query(
        "INSERT INTO confirm_token_redemptions \
         (jti, idempotency_key, action, actor_user_id, consumed_at_ms, expires_at_ms) \
         VALUES ('jti-expired', 'idem-expired', 'tenant_suspend', 'u-admin', $1, $1)",
    )
    .bind(now - 1_000)
    .execute(&pool)
    .await
    .unwrap();

    let stats = run_governance_retention_once(&pool, now).await.unwrap();
    assert_eq!(stats.terminal_reservations, 1);
    assert_eq!(stats.expired_sessions, 2);
    assert_eq!(stats.expired_ui_leases, 1);
    assert_eq!(stats.expired_confirm_redemptions, 1);

    // Active/recent rows remain intact.
    let active_res_left: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM quota_reservations WHERE reservation_id = $1")
            .bind(&keep_active.reservation_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(active_res_left, 1);
    let sess_left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user_sessions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(sess_left, 2); // sess-active + sess-recent-rev
    let confirm_left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM confirm_token_redemptions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(confirm_left, 1);

    sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .execute(&pool)
        .await
        .unwrap();
}
