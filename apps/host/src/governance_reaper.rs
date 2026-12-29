//! Background governance reservation reaper and periodic retention cleanup for Cloud PG mode
//! (P1-S5), plus Cloud PG API governance wiring helper keeping `apps/host/src/main.rs` compact.

use std::time::Duration;

use agistack_api::state::{ApiState, ShutdownSignal};
use agistack_saas_governance::{run_governance_retention_once, PgQuotaLedger, QuotaLedger};
use agistack_storage_pg::PgStore;
use tokio::time::{Instant, MissedTickBehavior};

const REAP_INTERVAL_SECS: u64 = 30;
const RETENTION_INTERVAL_SECS: u64 = 3_600;

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Spawn the Cloud PG governance background reaper:
/// - Every 30s: transitions expired active `quota_reservations` to `'expired'`.
/// - Every 3600s: prunes expired UI leases, expired confirm token redemptions,
///   7d-old expired/revoked `user_sessions`, and 7d-old terminal `quota_reservations`.
///
/// Exits cleanly as soon as `shutdown` is signaled.
pub fn spawn_governance_reaper(
    pg: PgStore,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let pool = pg.pool().clone();
        let ledger = PgQuotaLedger::new(pool.clone());
        let reap_period = Duration::from_secs(REAP_INTERVAL_SECS);
        let retention_period = Duration::from_secs(RETENTION_INTERVAL_SECS);
        let mut reap_tick = tokio::time::interval_at(Instant::now() + reap_period, reap_period);
        reap_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut retention_tick =
            tokio::time::interval_at(Instant::now() + retention_period, retention_period);
        retention_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
                _ = reap_tick.tick() => {
                    match ledger.reap_expired_reservations(now_ms()).await {
                        Ok(0) => {}
                        Ok(count) => {
                            tracing::info!(
                                expired_reservations = count,
                                "reaped expired governance quota reservations"
                            );
                        }
                        Err(err) => {
                            tracing::warn!(
                                error = %err,
                                "failed to reap expired governance quota reservations"
                            );
                        }
                    }
                }
                _ = retention_tick.tick() => {
                    match run_governance_retention_once(&pool, now_ms()).await {
                        Ok(stats) => {
                            if stats.total_pruned() > 0 {
                                tracing::info!(
                                    pruned_reservations = stats.terminal_reservations,
                                    pruned_sessions = stats.expired_sessions,
                                    pruned_ui_leases = stats.expired_ui_leases,
                                    pruned_confirm_tokens = stats.expired_confirm_redemptions,
                                    "completed periodic governance retention pruning"
                                );
                            }
                        }
                        Err(err) => {
                            tracing::warn!(
                                error = %err,
                                "periodic governance retention cleanup failed"
                            );
                        }
                    }
                }
            }
        }
    })
}

/// Attach Cloud PG governance state onto `ApiState` and spawn the governance background reaper.
pub fn attach_cloud_pg_governance(
    state: ApiState,
    pg: &PgStore,
    skip_first_boot: bool,
    shutdown: &ShutdownSignal,
) -> (ApiState, tokio::task::JoinHandle<()>) {
    let state = state
        .with_deterministic_plugin_generations(true)
        .with_require_plugin_bootstrap_ready(!skip_first_boot)
        .with_governance_guard(crate::governance_wiring::PgTenantGovernanceGuard::from_pg(
            pg,
        ));
    let handle = spawn_governance_reaper(pg.clone(), shutdown.subscribe());
    (state, handle)
}
