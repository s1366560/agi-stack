//! Periodic PostgreSQL governance table retention pruning (`P1-S5`, migration `0018`).

use sqlx::PgPool;

use crate::error::{map_pg_err, GovernanceResult};

/// Default retention window (7 days) for terminal quota reservations and expired/revoked sessions.
pub const GOVERNANCE_RETENTION_WINDOW_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// Counts of rows deleted by a single [`run_governance_retention_once`] pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GovernanceRetentionStats {
    pub terminal_reservations: u64,
    pub expired_sessions: u64,
    pub expired_ui_leases: u64,
    pub expired_confirm_redemptions: u64,
}

impl GovernanceRetentionStats {
    pub fn total_pruned(self) -> u64 {
        self.terminal_reservations
            .saturating_add(self.expired_sessions)
            .saturating_add(self.expired_ui_leases)
            .saturating_add(self.expired_confirm_redemptions)
    }
}

/// Prune historical terminal reservations (>7d), expired/revoked user sessions (>7d),
/// expired UI leases, and expired double-confirm redemption records while preserving
/// active and recent rows.
pub async fn run_governance_retention_once(
    pool: &PgPool,
    now_ms: i64,
) -> GovernanceResult<GovernanceRetentionStats> {
    let cutoff_7d = now_ms.saturating_sub(GOVERNANCE_RETENTION_WINDOW_MS);

    let terminal_reservations = sqlx::query(
        "DELETE FROM quota_reservations \
         WHERE state <> 'active' AND updated_at_ms < $1",
    )
    .bind(cutoff_7d)
    .execute(pool)
    .await
    .map_err(|e| map_pg_err("prune terminal quota_reservations", e))?
    .rows_affected();

    let expired_sessions = sqlx::query(
        "DELETE FROM user_sessions \
         WHERE expires_at_ms < $1 OR (revoked_at_ms IS NOT NULL AND revoked_at_ms < $1)",
    )
    .bind(cutoff_7d)
    .execute(pool)
    .await
    .map_err(|e| map_pg_err("prune expired user_sessions", e))?
    .rows_affected();

    let expired_ui_leases = sqlx::query("DELETE FROM client_ui_leases WHERE expires_at_ms < $1")
        .bind(now_ms)
        .execute(pool)
        .await
        .map_err(|e| map_pg_err("prune expired client_ui_leases", e))?
        .rows_affected();

    let expired_confirm_redemptions =
        sqlx::query("DELETE FROM confirm_token_redemptions WHERE expires_at_ms < $1")
            .bind(now_ms)
            .execute(pool)
            .await
            .map_err(|e| map_pg_err("prune expired confirm_token_redemptions", e))?
            .rows_affected();

    Ok(GovernanceRetentionStats {
        terminal_reservations,
        expired_sessions,
        expired_ui_leases,
        expired_confirm_redemptions,
    })
}
