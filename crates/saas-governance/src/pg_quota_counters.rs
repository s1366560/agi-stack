//! Dimension-scoped PostgreSQL quota counter queries and row mappers for [`crate::PgQuotaLedger`].

use agistack_admin_contracts::{
    ClusterIsolationMode, QuotaDimension, QuotaReservationDto, QuotaReservationState,
    TenantQuotaLimitsDto, TenantQuotaPolicyDto, UsageLedgerEventDto,
};
use sqlx::{Postgres, Row, Transaction};

use crate::error::{GovernanceError, GovernanceResult};
use crate::quota::{AuthoritativeCounters, THIRTY_DAYS_MS};

pub(crate) const HOUR_MS: i64 = 60 * 60 * 1000;

fn pg_err(ctx: &str, err: sqlx::Error) -> GovernanceError {
    crate::error::map_pg_err(ctx, err)
}

/// Returns `(window_start_ms, full_buckets_start_ms)` for a rolling 30-day window ending at `now_ms`.
/// Events in `[window_start_ms, full_buckets_start_ms)` live inside a partial cutoff hour bucket
/// and must be summed by exact `recorded_at_ms`; buckets with `bucket_start_ms >= full_buckets_start_ms`
/// lie wholly inside the window and are summed from `usage_rollups_hourly`.
pub(crate) fn rolling_30d_window_bounds(now_ms: i64) -> (i64, i64) {
    let window_start = now_ms.saturating_sub(THIRTY_DAYS_MS);
    let rem = window_start.rem_euclid(HOUR_MS);
    let full_buckets_start = if rem == 0 {
        window_start
    } else {
        window_start.saturating_add(HOUR_MS - rem)
    };
    (window_start, full_buckets_start)
}

async fn count_members_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: &str,
) -> GovernanceResult<u64> {
    let v: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM memberships WHERE tenant_id = $1")
        .bind(tenant_id)
        .fetch_one(&mut **tx)
        .await
        .map_err(|e| pg_err("count memberships", e))?;
    Ok(v.max(0) as u64)
}

async fn count_api_keys_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: &str,
    now: i64,
) -> GovernanceResult<u64> {
    let v: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM api_keys \
         WHERE tenant_id = $1 AND revoked_at_ms IS NULL \
           AND (expires_at_ms IS NULL OR expires_at_ms > $2)",
    )
    .bind(tenant_id)
    .bind(now)
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| pg_err("count api_keys", e))?;
    Ok(v.max(0) as u64)
}

async fn count_sessions_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: &str,
) -> GovernanceResult<u64> {
    let v: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM session_headers WHERE tenant_id = $1")
        .bind(tenant_id)
        .fetch_one(&mut **tx)
        .await
        .map_err(|e| pg_err("count session_headers", e))?;
    Ok(v.max(0) as u64)
}

async fn count_ui_leases_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: &str,
    now: i64,
) -> GovernanceResult<u64> {
    let v: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM client_ui_leases WHERE tenant_id = $1 AND expires_at_ms > $2",
    )
    .bind(tenant_id)
    .bind(now)
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| pg_err("count ui_leases", e))?;
    Ok(v.max(0) as u64)
}

async fn sum_spill_bytes_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: &str,
) -> GovernanceResult<u64> {
    let v: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(byte_len), 0)::BIGINT FROM spill_reservations WHERE tenant_id = $1",
    )
    .bind(tenant_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| pg_err("sum spill_reservations", e))?;
    Ok(v.max(0) as u64)
}

async fn sum_attachment_bytes_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: &str,
) -> GovernanceResult<u64> {
    let v: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(a.byte_size), 0)::BIGINT \
         FROM attachments a \
         LEFT JOIN ( \
             SELECT project_id, session_id, MIN(tenant_id) AS tenant_id \
             FROM session_headers \
             GROUP BY project_id, session_id \
             HAVING COUNT(DISTINCT tenant_id) = 1 \
         ) sh ON a.tenant_id IS NULL \
             AND a.project_id = sh.project_id \
             AND a.session_id = sh.session_id \
         WHERE COALESCE(a.tenant_id, sh.tenant_id) = $1",
    )
    .bind(tenant_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| pg_err("sum attachments", e))?;
    Ok(v.max(0) as u64)
}

async fn sum_active_sandboxes_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: &str,
) -> GovernanceResult<(u64, u64, u64)> {
    let sbx_row = sqlx::query(
        "SELECT COUNT(*)::BIGINT AS cnt, \
                COALESCE(SUM(vcpu_millis), 0)::BIGINT AS vcpu, \
                COALESCE(SUM(memory_mb), 0)::BIGINT AS mem \
         FROM external_sandbox_instances \
         WHERE tenant_id = $1 AND state IN ('starting', 'running', 'paused')",
    )
    .bind(tenant_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| pg_err("sum active sandboxes", e))?;
    Ok((
        sbx_row.get::<i64, _>("cnt").max(0) as u64,
        sbx_row.get::<i64, _>("vcpu").max(0) as u64,
        sbx_row.get::<i64, _>("mem").max(0) as u64,
    ))
}

async fn sum_monthly_tokens_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: &str,
    now: i64,
) -> GovernanceResult<u64> {
    let (window_start, full_buckets_start) = rolling_30d_window_bounds(now);
    let v: i64 = sqlx::query_scalar(
        "SELECT ( \
             COALESCE(( \
                 SELECT SUM(total_delta) FROM usage_rollups_hourly \
                 WHERE tenant_id = $1 AND dimension = 'monthly_model_tokens' \
                   AND bucket_start_ms >= $3 \
             ), 0) \
             + COALESCE(( \
                 SELECT SUM(delta) FROM usage_ledger_events \
                 WHERE tenant_id = $1 AND dimension = 'monthly_model_tokens' \
                   AND recorded_at_ms >= $2 AND recorded_at_ms < $3 \
             ), 0) \
         )::BIGINT",
    )
    .bind(tenant_id)
    .bind(window_start)
    .bind(full_buckets_start)
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| pg_err("sum monthly tokens", e))?;
    Ok(v.max(0) as u64)
}

/// Dimension-scoped counter query executed inside `PgQuotaLedger::reserve` under the tenant
/// advisory lock so hot paths (especially `ConcurrentTurns`) never scan unrelated tables (`P1-S5`).
pub(crate) async fn fetch_counter_for_dimension_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: &str,
    dimension: QuotaDimension,
    now: i64,
) -> GovernanceResult<u64> {
    match dimension {
        // ConcurrentTurns is governed strictly by active rows in quota_reservations: zero table scans.
        QuotaDimension::ConcurrentTurns => Ok(0),
        QuotaDimension::Members => count_members_tx(tx, tenant_id).await,
        QuotaDimension::ApiKeys => count_api_keys_tx(tx, tenant_id, now).await,
        QuotaDimension::Sessions => count_sessions_tx(tx, tenant_id).await,
        QuotaDimension::UiLeases => count_ui_leases_tx(tx, tenant_id, now).await,
        QuotaDimension::StorageBytes => {
            let spill = sum_spill_bytes_tx(tx, tenant_id).await?;
            let att = sum_attachment_bytes_tx(tx, tenant_id).await?;
            Ok(spill.saturating_add(att))
        }
        QuotaDimension::ConcurrentSandboxes => {
            let (cnt, _, _) = sum_active_sandboxes_tx(tx, tenant_id).await?;
            Ok(cnt)
        }
        QuotaDimension::SandboxVcpuMillis => {
            let (_, vcpu, _) = sum_active_sandboxes_tx(tx, tenant_id).await?;
            Ok(vcpu)
        }
        QuotaDimension::SandboxMemoryMb => {
            let (_, _, mem) = sum_active_sandboxes_tx(tx, tenant_id).await?;
            Ok(mem)
        }
        QuotaDimension::MonthlyModelTokens => sum_monthly_tokens_tx(tx, tenant_id, now).await,
        QuotaDimension::ModelCostUsd
        | QuotaDimension::TenantClusterCpuMillis
        | QuotaDimension::TenantClusterMemoryMb => Ok(0),
    }
}

/// Full multi-table authoritative counter snapshot used exclusively for `summarize_usage_at`.
pub(crate) async fn fetch_counters_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: &str,
    now: i64,
) -> GovernanceResult<AuthoritativeCounters> {
    let members = count_members_tx(tx, tenant_id).await?;
    let api_keys = count_api_keys_tx(tx, tenant_id, now).await?;
    let sessions = count_sessions_tx(tx, tenant_id).await?;
    let ui_leases = count_ui_leases_tx(tx, tenant_id, now).await?;
    let spill_bytes = sum_spill_bytes_tx(tx, tenant_id).await?;
    let attachment_bytes = sum_attachment_bytes_tx(tx, tenant_id).await?;
    let (active_sandboxes, sandbox_vcpu_millis, sandbox_memory_mb) =
        sum_active_sandboxes_tx(tx, tenant_id).await?;
    let monthly_model_tokens = sum_monthly_tokens_tx(tx, tenant_id, now).await?;
    let iso_raw: Option<String> = sqlx::query_scalar(
        "SELECT isolation_mode FROM tenant_cluster_bindings WHERE tenant_id = $1",
    )
    .bind(tenant_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| pg_err("lookup isolation_mode", e))?;

    Ok(AuthoritativeCounters {
        members,
        api_keys,
        sessions,
        ui_leases,
        spill_bytes,
        attachment_bytes,
        active_sandboxes,
        sandbox_vcpu_millis,
        sandbox_memory_mb,
        monthly_model_tokens,
        isolation_mode: iso_raw.as_deref().and_then(ClusterIsolationMode::parse),
    })
}

pub(crate) fn row_to_policy(r: sqlx::postgres::PgRow) -> TenantQuotaPolicyDto {
    let limits_json: serde_json::Value = r.get("limits_json");
    let limits: TenantQuotaLimitsDto = serde_json::from_value(limits_json).unwrap_or_default();
    TenantQuotaPolicyDto {
        tenant_id: r.get("tenant_id"),
        revision: r.get::<i64, _>("revision").max(0) as u64,
        enforcement_mode: r.get("enforcement_mode"),
        limits,
        updated_by: r.get("updated_by"),
        updated_at_ms: r.get("updated_at_ms"),
    }
}

pub(crate) fn row_to_reservation(r: sqlx::postgres::PgRow) -> QuotaReservationDto {
    let state = match r.get::<String, _>("state").as_str() {
        "committed" => QuotaReservationState::Committed,
        "released" => QuotaReservationState::Released,
        "expired" => QuotaReservationState::Expired,
        _ => QuotaReservationState::Active,
    };
    QuotaReservationDto {
        reservation_id: r.get("reservation_id"),
        tenant_id: r.get("tenant_id"),
        dimension: QuotaDimension::parse(&r.get::<String, _>("dimension"))
            .unwrap_or(QuotaDimension::ConcurrentTurns),
        amount: r.get::<i64, _>("amount").max(0) as u64,
        resource_ref: r.get("resource_ref"),
        idempotency_key: r.get("idempotency_key"),
        state,
        lease_expires_at_ms: r.get("lease_expires_at_ms"),
        created_at_ms: r.get("created_at_ms"),
    }
}

pub(crate) fn row_to_usage_event(r: sqlx::postgres::PgRow) -> UsageLedgerEventDto {
    UsageLedgerEventDto {
        event_id: r.get("event_id"),
        tenant_id: r.get("tenant_id"),
        user_id: r.get("user_id"),
        session_id: r.get("session_id"),
        dimension: QuotaDimension::parse(&r.get::<String, _>("dimension"))
            .unwrap_or(QuotaDimension::MonthlyModelTokens),
        delta: r.get("delta"),
        unit: r.get("unit"),
        provider_id: r.get("provider_id"),
        model_id: r.get("model_id"),
        resource_ref: r.get("resource_ref"),
        idempotency_key: r.get("idempotency_key"),
        recorded_at_ms: r.get("recorded_at_ms"),
    }
}
