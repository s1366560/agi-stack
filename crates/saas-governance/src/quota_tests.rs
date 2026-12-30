use super::*;
use crate::confirm_store::ConfirmRedemptionStore;
use crate::error::{now_ms, GovernanceError};
use agistack_admin_contracts::QuotaReservationState;

fn token_event(tenant: &str, delta: i64, key: &str) -> RecordUsageInput {
    RecordUsageInput {
        tenant_id: tenant.into(),
        user_id: None,
        session_id: None,
        dimension: QuotaDimension::MonthlyModelTokens,
        delta,
        unit: "tokens".into(),
        provider_id: None,
        model_id: None,
        resource_ref: key.into(),
        idempotency_key: key.into(),
    }
}

fn monthly_tokens_used(summary: &TenantUsageSummaryDto) -> Option<u64> {
    summary
        .items
        .iter()
        .find(|i| i.dimension == QuotaDimension::MonthlyModelTokens)
        .and_then(|i| i.used)
}

#[tokio::test]
async fn negative_token_deltas_adjust_usage_and_admission_with_pg_parity() {
    let ledger = InMemoryQuotaLedger::new();
    ledger
        .upsert_policy(
            "t-signed",
            0,
            "enforce",
            TenantQuotaLimitsDto {
                max_monthly_model_tokens: Some(100),
                ..Default::default()
            },
            "admin",
        )
        .await
        .unwrap();

    ledger
        .record_usage(token_event("t-signed", 100, "k1"))
        .await
        .unwrap();
    ledger
        .record_usage(token_event("t-signed", -20, "k2"))
        .await
        .unwrap();
    // Idempotent replay of negative correction must not subtract twice.
    ledger
        .record_usage(token_event("t-signed", -20, "k2"))
        .await
        .unwrap();
    let sum = ledger.summarize_usage("t-signed").await.unwrap();
    assert_eq!(monthly_tokens_used(&sum), Some(80));

    // Admission sees 80 used and allows reserving 20 up to limit 100.
    let res = ledger
        .reserve(ReserveQuotaInput {
            tenant_id: "t-signed".into(),
            dimension: QuotaDimension::MonthlyModelTokens,
            amount: 20,
            resource_ref: "turn-ok".into(),
            idempotency_key: "res-20".into(),
            ttl_ms: 60_000,
        })
        .await
        .unwrap();
    assert!(matches!(res, ReserveOutcome::Reserved(_)));

    // Negative-first then positive preserves signed net total (-50 + 100 = 50), flooring display at 0.
    ledger
        .record_usage(token_event("t-neg-first", -50, "nf1"))
        .await
        .unwrap();
    assert_eq!(
        monthly_tokens_used(&ledger.summarize_usage("t-neg-first").await.unwrap()),
        Some(0)
    );
    ledger
        .record_usage(token_event("t-neg-first", 100, "nf2"))
        .await
        .unwrap();
    assert_eq!(
        monthly_tokens_used(&ledger.summarize_usage("t-neg-first").await.unwrap()),
        Some(50)
    );
}

#[tokio::test]
async fn monthly_token_usage_expires_outside_rolling_30_day_window() {
    let ledger = InMemoryQuotaLedger::new();
    ledger
        .upsert_policy(
            "t-expiry",
            0,
            "enforce",
            TenantQuotaLimitsDto {
                max_monthly_model_tokens: Some(100),
                ..Default::default()
            },
            "admin",
        )
        .await
        .unwrap();

    // Record an event that exhausts the 100-token monthly limit, plus a recent 40-token event.
    ledger
        .record_usage(token_event("t-expiry", 100, "old-full"))
        .await
        .unwrap();
    ledger
        .record_usage(token_event("t-expiry", 40, "recent-ok"))
        .await
        .unwrap();

    // Age `old-full` past the 30-day rolling cutoff while keeping `recent-ok` inside the window.
    {
        let mut guard = ledger.state.lock().unwrap();
        let now = now_ms();
        for ev in &mut guard.ledger {
            if ev.idempotency_key == "old-full" {
                ev.recorded_at_ms = now - THIRTY_DAYS_MS - 60_000;
            } else if ev.idempotency_key == "recent-ok" {
                ev.recorded_at_ms = now - THIRTY_DAYS_MS + 60_000;
            }
        }
    }

    // Expired 100-token event is excluded from summary; only the 40-token in-window event counts.
    let summary = ledger.summarize_usage("t-expiry").await.unwrap();
    assert_eq!(monthly_tokens_used(&summary), Some(40));

    // Admission allows reserving 60 (40 + 60 == 100) and rejects 61 (40 + 61 > 100).
    let over = ledger
        .reserve(ReserveQuotaInput {
            tenant_id: "t-expiry".into(),
            dimension: QuotaDimension::MonthlyModelTokens,
            amount: 61,
            resource_ref: "turn-over".into(),
            idempotency_key: "exp-over".into(),
            ttl_ms: 60_000,
        })
        .await;
    assert!(matches!(
        over,
        Err(GovernanceError::QuotaExceeded {
            current: 40,
            limit: 100,
            ..
        })
    ));

    let ok = ledger
        .reserve(ReserveQuotaInput {
            tenant_id: "t-expiry".into(),
            dimension: QuotaDimension::MonthlyModelTokens,
            amount: 60,
            resource_ref: "turn-fit".into(),
            idempotency_key: "exp-fit".into(),
            ttl_ms: 60_000,
        })
        .await
        .unwrap();
    assert!(matches!(ok, ReserveOutcome::Reserved(_)));
}

#[tokio::test]
async fn renew_reservation_extends_active_lease_and_rejects_settled_expired_or_missing() {
    let ledger = InMemoryQuotaLedger::new();
    let ReserveOutcome::Reserved(res) = ledger
        .reserve(ReserveQuotaInput {
            tenant_id: "t-renew".into(),
            dimension: QuotaDimension::ConcurrentTurns,
            amount: 1,
            resource_ref: "session/s1".into(),
            idempotency_key: "renew-key-1".into(),
            ttl_ms: 1_000,
        })
        .await
        .unwrap()
    else {
        panic!("expected Reserved");
    };

    // Active reservation extends its lease cleanly.
    let renewed = ledger
        .renew_reservation(&res.reservation_id, 60_000)
        .await
        .unwrap();
    assert_eq!(renewed.state, QuotaReservationState::Active);
    assert!(renewed.lease_expires_at_ms > res.lease_expires_at_ms);

    // Released reservation cannot be renewed.
    ledger
        .release_reservation(&res.reservation_id)
        .await
        .unwrap();
    assert!(matches!(
        ledger.renew_reservation(&res.reservation_id, 60_000).await,
        Err(GovernanceError::Conflict(_))
    ));

    // Expired reservation transitions to Expired and cannot be renewed.
    let ReserveOutcome::Reserved(short) = ledger
        .reserve(ReserveQuotaInput {
            tenant_id: "t-renew".into(),
            dimension: QuotaDimension::ConcurrentTurns,
            amount: 1,
            resource_ref: "session/s2".into(),
            idempotency_key: "renew-key-2".into(),
            ttl_ms: 100,
        })
        .await
        .unwrap()
    else {
        panic!("expected Reserved");
    };
    {
        let mut guard = ledger.state.lock().unwrap();
        guard
            .reservations
            .get_mut(&short.reservation_id)
            .unwrap()
            .lease_expires_at_ms = now_ms() - 1;
    }
    assert!(matches!(
        ledger
            .renew_reservation(&short.reservation_id, 60_000)
            .await,
        Err(GovernanceError::Conflict(_))
    ));
    let listed = ledger.list_reservations("t-renew", false).await.unwrap();
    let expired = listed
        .iter()
        .find(|r| r.reservation_id == short.reservation_id)
        .unwrap();
    assert_eq!(expired.state, QuotaReservationState::Expired);

    // Unknown reservation returns NotFound.
    assert!(matches!(
        ledger.renew_reservation("qres_nonexistent", 60_000).await,
        Err(GovernanceError::NotFound(_))
    ));
}

#[tokio::test]
async fn ui_leases_enforces_256_platform_cap_and_hardened_reservation_state_machine() {
    let ledger = InMemoryQuotaLedger::new();

    // 1. Default policy caps UiLeases at 256 even when max_ui_leases is None or > 256.
    assert_eq!(
        limit_for_dimension(&TenantQuotaLimitsDto::default(), QuotaDimension::UiLeases),
        Some(DEFAULT_UI_LEASE_CAP)
    );
    assert_eq!(
        limit_for_dimension(
            &TenantQuotaLimitsDto {
                max_ui_leases: Some(999),
                ..Default::default()
            },
            QuotaDimension::UiLeases
        ),
        Some(DEFAULT_UI_LEASE_CAP)
    );
    assert_eq!(
        limit_for_dimension(
            &TenantQuotaLimitsDto {
                max_ui_leases: Some(12),
                ..Default::default()
            },
            QuotaDimension::UiLeases
        ),
        Some(12)
    );

    ledger.set_counters(
        "t-ui-cap",
        AuthoritativeCounters {
            ui_leases: 256,
            ..Default::default()
        },
    );
    let over_default = ledger
        .reserve(ReserveQuotaInput {
            tenant_id: "t-ui-cap".into(),
            dimension: QuotaDimension::UiLeases,
            amount: 1,
            resource_ref: "lease-257".into(),
            idempotency_key: "ui-cap-257".into(),
            ttl_ms: DEFAULT_SHORT_RESERVATION_TTL_MS,
        })
        .await;
    assert!(matches!(
        over_default,
        Err(GovernanceError::QuotaExceeded {
            current: 256,
            limit: 256,
            ..
        })
    ));

    // 2. Reservation amount > i64::MAX is rejected with Validation.
    let overflow = ledger
        .reserve(ReserveQuotaInput {
            tenant_id: "t-ui-cap".into(),
            dimension: QuotaDimension::StorageBytes,
            amount: (i64::MAX as u64) + 1,
            resource_ref: "huge".into(),
            idempotency_key: "overflow-key".into(),
            ttl_ms: DEFAULT_SHORT_RESERVATION_TTL_MS,
        })
        .await;
    assert!(matches!(overflow, Err(GovernanceError::Validation(_))));

    // 3. commit_reservation succeeds for active unexpired row, is idempotent on committed,
    //    and rejects released or expired rows with Conflict.
    let ReserveOutcome::Reserved(r1) = ledger
        .reserve(ReserveQuotaInput {
            tenant_id: "t-sm".into(),
            dimension: QuotaDimension::Sessions,
            amount: 1,
            resource_ref: "s1".into(),
            idempotency_key: "sm-k1".into(),
            ttl_ms: 60_000,
        })
        .await
        .unwrap()
    else {
        panic!("expected Reserved");
    };
    let committed = ledger.commit_reservation(&r1.reservation_id).await.unwrap();
    assert_eq!(committed.state, QuotaReservationState::Committed);
    // Idempotent re-commit on already-committed row succeeds.
    assert_eq!(
        ledger
            .commit_reservation(&r1.reservation_id)
            .await
            .unwrap()
            .state,
        QuotaReservationState::Committed
    );
    // Replaying a committed idempotency key fails closed with Conflict.
    assert!(matches!(
        ledger
            .reserve(ReserveQuotaInput {
                tenant_id: "t-sm".into(),
                dimension: QuotaDimension::Sessions,
                amount: 1,
                resource_ref: "s1".into(),
                idempotency_key: "sm-k1".into(),
                ttl_ms: 60_000,
            })
            .await,
        Err(GovernanceError::Conflict(_))
    ));

    // Released row cannot be committed.
    let ReserveOutcome::Reserved(r2) = ledger
        .reserve(ReserveQuotaInput {
            tenant_id: "t-sm".into(),
            dimension: QuotaDimension::Sessions,
            amount: 1,
            resource_ref: "s2".into(),
            idempotency_key: "sm-k2".into(),
            ttl_ms: 60_000,
        })
        .await
        .unwrap()
    else {
        panic!("expected Reserved");
    };
    ledger
        .release_reservation(&r2.reservation_id)
        .await
        .unwrap();
    assert!(matches!(
        ledger.commit_reservation(&r2.reservation_id).await,
        Err(GovernanceError::Conflict(_))
    ));

    // Expired row cannot be committed and transitions to Expired.
    let ReserveOutcome::Reserved(r3) = ledger
        .reserve(ReserveQuotaInput {
            tenant_id: "t-sm".into(),
            dimension: QuotaDimension::Sessions,
            amount: 1,
            resource_ref: "s3".into(),
            idempotency_key: "sm-k3".into(),
            ttl_ms: 60_000,
        })
        .await
        .unwrap()
    else {
        panic!("expected Reserved");
    };
    {
        let mut guard = ledger.state.lock().unwrap();
        guard
            .reservations
            .get_mut(&r3.reservation_id)
            .unwrap()
            .lease_expires_at_ms = crate::error::now_ms() - 1;
    }
    assert!(matches!(
        ledger.commit_reservation(&r3.reservation_id).await,
        Err(GovernanceError::Conflict(_))
    ));
}

#[tokio::test]
async fn double_confirm_enforces_32_byte_secret_and_blocks_jti_and_idempotency_replay() {
    use agistack_admin_contracts::ConfirmSubmissionDto;
    use serde_json::json;

    // Secret < 32 bytes is rejected.
    assert!(matches!(
        crate::DoubleConfirmService::new(b"too-short-secret-31-bytes-only!"),
        Err(crate::GovernanceError::Validation(_))
    ));

    let svc = crate::DoubleConfirmService::new(b"0123456789abcdef0123456789abcdef")
        .expect("32-byte secret accepted")
        .with_ttl_ms(60_000);
    let store = crate::InMemoryConfirmRedemptionStore::new();
    let payload = json!({ "tenant_id": "t-1", "action": "suspend" });
    let ch1 = svc
        .issue_challenge_at(
            crate::ConfirmChallengeInput {
                actor_user_id: "u-root",
                actor_session_id: Some("sess-1"),
                actor_platform_role: "platform_superadmin",
                action: "tenant_suspend",
                target_ref: "t-1",
                payload: &payload,
                impact_summary: "Suspend tenant".into(),
                affected_tenants: vec!["t-1".into()],
                rollback_guidance: "Reactivate tenant".into(),
            },
            1_000_000,
        )
        .unwrap();
    let ch2 = svc
        .issue_challenge_at(
            crate::ConfirmChallengeInput {
                actor_user_id: "u-root",
                actor_session_id: Some("sess-1"),
                actor_platform_role: "platform_superadmin",
                action: "tenant_suspend",
                target_ref: "t-1",
                payload: &payload,
                impact_summary: "Suspend tenant".into(),
                affected_tenants: vec!["t-1".into()],
                rollback_guidance: "Reactivate tenant".into(),
            },
            1_000_000,
        )
        .unwrap();
    assert_ne!(
        ch1.confirm_token, ch2.confirm_token,
        "distinct jti per issue"
    );

    let verify_ctx = crate::ConfirmVerifyInput {
        actor_user_id: "u-root",
        actor_session_id: Some("sess-1"),
        actor_platform_role: "platform_superadmin",
        action: "tenant_suspend",
        target_ref: "t-1",
        payload: &payload,
    };
    let sub1 = ConfirmSubmissionDto {
        confirm_token: ch1.confirm_token.clone(),
        confirm_phrase: ch1.required_phrase.clone(),
        idempotency_key: "idem-confirm-1".into(),
    };
    // First redemption succeeds.
    svc.verify_and_redeem_at(&store, &verify_ctx, &sub1, 1_010_000)
        .await
        .expect("first redeem");

    // Replaying exact same token with a DIFFERENT idempotency_key is blocked (same jti).
    let replay_jti = ConfirmSubmissionDto {
        confirm_token: ch1.confirm_token.clone(),
        confirm_phrase: ch1.required_phrase.clone(),
        idempotency_key: "idem-confirm-2".into(),
    };
    assert!(matches!(
        svc.verify_and_redeem_at(&store, &verify_ctx, &replay_jti, 1_010_000)
            .await,
        Err(crate::GovernanceError::ConfirmationInvalid(_))
    ));

    // Using a FRESH token with the SAME idempotency_key is also blocked.
    let replay_idem = ConfirmSubmissionDto {
        confirm_token: ch2.confirm_token.clone(),
        confirm_phrase: ch2.required_phrase.clone(),
        idempotency_key: "idem-confirm-1".into(),
    };
    assert!(matches!(
        svc.verify_and_redeem_at(&store, &verify_ctx, &replay_idem, 1_010_000)
            .await,
        Err(crate::GovernanceError::ConfirmationInvalid(_))
    ));

    // Pruning after expiry removes expired records.
    assert_eq!(store.prune_expired(1_070_000).await.unwrap(), 1);
}
