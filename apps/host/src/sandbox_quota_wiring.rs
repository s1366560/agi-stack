//! PostgreSQL-backed [`SandboxQuotaPort`] adapter implementing Engineering Call #2:
//! short-lived (45s) reserve-then-commit across `ConcurrentSandboxes`, `SandboxVcpuMillis`,
//! and `SandboxMemoryMb` backed by `external_sandbox_instances` for live resource ownership.

use std::sync::Arc;

use agistack_admin_contracts::{
    AdminTenantStatus, ExternalProviderKind, QuotaDimension, SandboxAttributionStatus,
};
use agistack_api::metrics::{
    GovernanceDenialReason, HostMetrics, QuotaDimensionLabel, SandboxOpLabel, SandboxResultLabel,
};
use agistack_saas_governance::{
    ExternalResourceStore, GovernanceError, PgExternalResourceStore, PgPlatformAuthStore,
    PgQuotaLedger, PlatformAuthStore, QuotaLedger, ReserveOutcome, ReserveQuotaInput,
    UpsertSandboxInstanceInput, DEFAULT_SHORT_RESERVATION_TTL_MS,
};
use agistack_sandbox_provider::{
    SandboxInstanceRecord, SandboxProviderError, SandboxProviderResult, SandboxQuotaLease,
    SandboxQuotaPort, SandboxQuotaReserveRequest,
};
use agistack_storage_pg::PgStore;
use async_trait::async_trait;

fn provider_kind_for_id(provider_id: &str) -> ExternalProviderKind {
    match provider_id.trim().to_ascii_lowercase().as_str() {
        "cubesandbox" | "cube" => ExternalProviderKind::CubeSandbox,
        "e2b" | "e2b_compat" => ExternalProviderKind::E2bCompat,
        "docker" => ExternalProviderKind::Docker,
        _ => ExternalProviderKind::Custom,
    }
}

fn map_sandbox_quota_dimension(dim: QuotaDimension) -> QuotaDimensionLabel {
    QuotaDimensionLabel::from_str_lossy(dim.as_str())
}

fn map_reserve_error(err: GovernanceError) -> SandboxProviderError {
    match err {
        GovernanceError::QuotaExceeded {
            tenant_id,
            dimension,
            current,
            requested,
            limit,
        } => SandboxProviderError::QuotaExceeded(format!(
            "tenant '{tenant_id}' exceeded '{}' quota (current={current}, requested={requested}, limit={limit})",
            dimension.as_str()
        )),
        GovernanceError::NotFound(msg) => SandboxProviderError::Conflict(msg),
        other => SandboxProviderError::Unavailable("quota".into(), other.to_string()),
    }
}

/// Authoritative Cloud PG sandbox quota & instance attribution adapter.
#[derive(Clone)]
pub struct PgSandboxQuotaAdapter {
    auth: PgPlatformAuthStore,
    quota: PgQuotaLedger,
    external: PgExternalResourceStore,
    metrics: Option<Arc<HostMetrics>>,
}

impl PgSandboxQuotaAdapter {
    #[cfg(test)]
    pub fn new(pg: &PgStore) -> Arc<Self> {
        let pool = pg.pool().clone();
        Arc::new(Self {
            auth: PgPlatformAuthStore::new(pool.clone()),
            quota: PgQuotaLedger::new(pool.clone()),
            external: PgExternalResourceStore::new(pool),
            metrics: None,
        })
    }

    pub fn from_pg_with_metrics(
        pg: &PgStore,
        metrics: Option<Arc<HostMetrics>>,
    ) -> Arc<dyn SandboxQuotaPort> {
        let pool = pg.pool().clone();
        Arc::new(Self {
            auth: PgPlatformAuthStore::new(pool.clone()),
            quota: PgQuotaLedger::new(pool.clone()),
            external: PgExternalResourceStore::new(pool),
            metrics,
        })
    }

    async fn check_tenant_active(&self, tenant_id: &str) -> SandboxProviderResult<()> {
        match self.auth.get_tenant(tenant_id).await {
            Ok(Some(t)) if t.status == AdminTenantStatus::Active => Ok(()),
            Ok(Some(t)) => {
                if let Some(ref m) = self.metrics {
                    m.record_governance_denial(GovernanceDenialReason::TenantSuspended);
                }
                Err(SandboxProviderError::Conflict(format!(
                    "tenant '{tenant_id}' is {}",
                    t.status.as_str()
                )))
            }
            Ok(None) => {
                if let Some(ref m) = self.metrics {
                    m.record_governance_denial(GovernanceDenialReason::TenantSuspended);
                }
                Err(SandboxProviderError::Conflict(format!(
                    "tenant '{tenant_id}' is unavailable"
                )))
            }
            Err(err) => {
                if let Some(ref m) = self.metrics {
                    m.record_governance_denial(GovernanceDenialReason::Unavailable);
                }
                Err(SandboxProviderError::Unavailable(
                    "quota".into(),
                    format!("tenant status check failed: {err}"),
                ))
            }
        }
    }

    async fn release_ids(&self, ids: &[String]) {
        for id in ids {
            let _ = self.quota.release_reservation(id).await;
        }
    }
}

#[async_trait]
impl SandboxQuotaPort for PgSandboxQuotaAdapter {
    async fn reserve_sandbox(
        &self,
        req: SandboxQuotaReserveRequest,
    ) -> SandboxProviderResult<Option<SandboxQuotaLease>> {
        if let Err(err) = self.check_tenant_active(&req.tenant_id).await {
            if let Some(ref m) = self.metrics {
                m.record_sandbox_operation(
                    &req.provider_id,
                    SandboxOpLabel::Create,
                    SandboxResultLabel::Error,
                );
            }
            return Err(err);
        }
        let ttl_ms = if req.ttl_ms <= 0 {
            DEFAULT_SHORT_RESERVATION_TTL_MS
        } else {
            req.ttl_ms
        };
        let resource_ref = format!("sandbox:{}:{}", req.provider_id, req.session_id);
        let specs = [
            (QuotaDimension::ConcurrentSandboxes, 1u64, "sbx"),
            (
                QuotaDimension::SandboxVcpuMillis,
                req.vcpu_millis.max(1),
                "vcpu",
            ),
            (QuotaDimension::SandboxMemoryMb, req.memory_mb.max(1), "mem"),
        ];

        let mut reserved_ids = Vec::with_capacity(specs.len());
        for (dimension, amount, suffix) in specs {
            let input = ReserveQuotaInput {
                tenant_id: req.tenant_id.clone(),
                dimension,
                amount,
                resource_ref: resource_ref.clone(),
                idempotency_key: format!("{}:{suffix}", req.idempotency_prefix),
                ttl_ms,
            };
            match self.quota.reserve(input).await {
                Ok(ReserveOutcome::Reserved(r) | ReserveOutcome::IdempotentReplay(r)) => {
                    reserved_ids.push(r.reservation_id);
                }
                Err(err) => {
                    self.release_ids(&reserved_ids).await;
                    if let Some(ref m) = self.metrics {
                        match &err {
                            GovernanceError::QuotaExceeded { dimension, .. } => {
                                m.record_governance_denial(GovernanceDenialReason::QuotaExceeded);
                                m.record_quota_denial(map_sandbox_quota_dimension(*dimension));
                                m.record_sandbox_operation(
                                    &req.provider_id,
                                    SandboxOpLabel::Create,
                                    SandboxResultLabel::QuotaExceeded,
                                );
                            }
                            _ => {
                                m.record_governance_denial(GovernanceDenialReason::Unavailable);
                                m.record_sandbox_operation(
                                    &req.provider_id,
                                    SandboxOpLabel::Create,
                                    SandboxResultLabel::Error,
                                );
                            }
                        }
                    }
                    return Err(map_reserve_error(err));
                }
            }
        }
        Ok(Some(SandboxQuotaLease {
            reservation_ids: reserved_ids,
        }))
    }

    async fn commit_sandbox_created(
        &self,
        lease: SandboxQuotaLease,
        instance: SandboxInstanceRecord,
    ) -> SandboxProviderResult<()> {
        let kind = provider_kind_for_id(&instance.provider_id);
        if let Err(e) = self
            .external
            .ensure_provider_exists(
                &instance.provider_id,
                kind,
                &instance.provider_id,
                "internal://agistack-host",
            )
            .await
        {
            if let Some(ref m) = self.metrics {
                m.record_sandbox_operation(
                    &instance.provider_id,
                    SandboxOpLabel::Create,
                    SandboxResultLabel::Error,
                );
            }
            return Err(SandboxProviderError::Unavailable(
                "quota".into(),
                e.to_string(),
            ));
        }

        let template_id = if instance.template_id.trim().is_empty() {
            "default".to_string()
        } else {
            instance.template_id.clone()
        };
        if let Err(e) = self
            .external
            .upsert_instance(UpsertSandboxInstanceInput {
                provider_id: instance.provider_id.clone(),
                external_sandbox_id: instance.external_sandbox_id.clone(),
                tenant_id: Some(instance.tenant_id.clone()),
                user_id: None,
                session_id: Some(instance.session_id.clone()),
                template_id,
                state: instance.state.clone(),
                attribution: SandboxAttributionStatus::Attributed,
                vcpu_millis: Some(instance.vcpu_millis),
                memory_mb: Some(instance.memory_mb),
                encrypted_envd_token: None,
                expires_at_ms: None,
            })
            .await
        {
            if let Some(ref m) = self.metrics {
                m.record_sandbox_operation(
                    &instance.provider_id,
                    SandboxOpLabel::Create,
                    SandboxResultLabel::Error,
                );
            }
            return Err(SandboxProviderError::Unavailable(
                "quota".into(),
                e.to_string(),
            ));
        }

        for res_id in &lease.reservation_ids {
            if let Err(err) = self.quota.commit_reservation(res_id).await {
                let _ = self
                    .external
                    .update_instance_state(
                        &instance.provider_id,
                        &instance.external_sandbox_id,
                        "stopped",
                        None,
                    )
                    .await;
                if let Some(ref m) = self.metrics {
                    m.record_sandbox_operation(
                        &instance.provider_id,
                        SandboxOpLabel::Create,
                        SandboxResultLabel::Error,
                    );
                }
                return Err(SandboxProviderError::Unavailable(
                    "quota".into(),
                    format!("commit sandbox quota reservation '{res_id}': {err}"),
                ));
            }
        }
        if let Some(ref m) = self.metrics {
            m.record_sandbox_operation(
                &instance.provider_id,
                SandboxOpLabel::Create,
                SandboxResultLabel::Ok,
            );
        }
        Ok(())
    }

    async fn release_sandbox_reservation(&self, lease: SandboxQuotaLease) {
        self.release_ids(&lease.reservation_ids).await;
    }

    async fn mark_sandbox_state(&self, provider_id: &str, external_sandbox_id: &str, state: &str) {
        let op = match state.trim().to_ascii_lowercase().as_str() {
            "paused" => Some(SandboxOpLabel::Pause),
            "running" => Some(SandboxOpLabel::Resume),
            "stopped" | "destroyed" | "terminated" => Some(SandboxOpLabel::Destroy),
            _ => None,
        };
        match self
            .external
            .update_instance_state(provider_id, external_sandbox_id, state, None)
            .await
        {
            Ok(_) => {
                if let (Some(ref m), Some(op)) = (&self.metrics, op) {
                    m.record_sandbox_operation(provider_id, op, SandboxResultLabel::Ok);
                }
            }
            Err(err) => {
                if let (Some(ref m), Some(op)) = (&self.metrics, op) {
                    m.record_sandbox_operation(provider_id, op, SandboxResultLabel::Error);
                }
                tracing::warn!(
                    provider_id,
                    external_sandbox_id,
                    state,
                    error = %err,
                    "failed to update external_sandbox_instances state"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agistack_admin_contracts::TenantQuotaLimitsDto;

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL or DATABASE_URL pointing to PostgreSQL"]
    async fn pg_sandbox_quota_adapter_reserve_commit_no_double_count_and_stop_releases_quota() {
        let Ok(url) = std::env::var("TEST_DATABASE_URL").or_else(|_| std::env::var("DATABASE_URL"))
        else {
            return;
        };
        let pg = PgStore::connect(&url, 4).await.expect("connect pg");
        pg.migrate().await.expect("migrate pg");
        let adapter = PgSandboxQuotaAdapter::new(&pg);

        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let tid = format!("tenant-sbx-{suffix}");
        let provider_id = format!("mock-prov-{suffix}");
        adapter
            .auth
            .create_tenant(&tid, "Sandbox Quota Test", "standard")
            .await
            .unwrap();
        adapter
            .quota
            .upsert_policy(
                &tid,
                0,
                "enforce",
                TenantQuotaLimitsDto {
                    max_concurrent_sandboxes: Some(1),
                    max_sandbox_vcpu_millis: Some(1_000),
                    max_sandbox_memory_mb: Some(512),
                    ..Default::default()
                },
                "test-admin",
            )
            .await
            .unwrap();

        // 1. Reserve -> commit writes `external_sandbox_instances (state='running')` and commits
        //    all 3 reservations so active reservations drop to 0 (never reaped after 45s!).
        let lease1 = adapter
            .reserve_sandbox(SandboxQuotaReserveRequest {
                tenant_id: tid.clone(),
                session_id: "sess-1".into(),
                provider_id: provider_id.clone(),
                vcpu_millis: 1_000,
                memory_mb: 512,
                idempotency_prefix: format!("sbx-test-{suffix}-1"),
                ttl_ms: 45_000,
            })
            .await
            .unwrap()
            .expect("lease");
        assert_eq!(lease1.reservation_ids.len(), 3);
        let ext_id = format!("ext-{suffix}-1");
        adapter
            .commit_sandbox_created(
                lease1,
                SandboxInstanceRecord {
                    provider_id: provider_id.clone(),
                    external_sandbox_id: ext_id.clone(),
                    tenant_id: tid.clone(),
                    session_id: "sess-1".into(),
                    template_id: "python-3.12".into(),
                    vcpu_millis: 1_000,
                    memory_mb: 512,
                    state: "running".into(),
                },
            )
            .await
            .unwrap();
        let (stored_inst, _) = adapter
            .external
            .get_instance(&provider_id, &ext_id)
            .await
            .unwrap()
            .expect("persisted external sandbox instance");
        assert_eq!(stored_inst.template_id, "python-3.12");
        assert_eq!(
            adapter
                .quota
                .list_reservations(&tid, true)
                .await
                .unwrap()
                .len(),
            0,
            "committed sandbox reservations must not stay active"
        );
        // Running reaper far in the future cannot expire the live running sandbox!
        let _ = adapter
            .quota
            .reap_expired_reservations(chrono::Utc::now().timestamp_millis() + 600_000)
            .await
            .unwrap();
        let summary = adapter.quota.summarize_usage(&tid).await.unwrap();
        let find_used = |dim: QuotaDimension| {
            summary
                .items
                .iter()
                .find(|i| i.dimension == dim)
                .and_then(|i| i.used)
        };
        // Zero double-counting: exactly 1 sandbox, 1000 vcpu_millis, 512 memory_mb!
        assert_eq!(find_used(QuotaDimension::ConcurrentSandboxes), Some(1));
        assert_eq!(find_used(QuotaDimension::SandboxVcpuMillis), Some(1_000));
        assert_eq!(find_used(QuotaDimension::SandboxMemoryMb), Some(512));

        // 2. Second sandbox is blocked by quota (QuotaExceeded) with zero leaked reservations.
        let blocked = adapter
            .reserve_sandbox(SandboxQuotaReserveRequest {
                tenant_id: tid.clone(),
                session_id: "sess-2".into(),
                provider_id: provider_id.clone(),
                vcpu_millis: 1_000,
                memory_mb: 512,
                idempotency_prefix: format!("sbx-test-{suffix}-2"),
                ttl_ms: 45_000,
            })
            .await
            .unwrap_err();
        assert!(matches!(blocked, SandboxProviderError::QuotaExceeded(_)));
        assert_eq!(
            adapter
                .quota
                .list_reservations(&tid, true)
                .await
                .unwrap()
                .len(),
            0
        );

        // 3. Marking instance "stopped" frees quota immediately so a second sandbox succeeds!
        adapter
            .mark_sandbox_state(&provider_id, &format!("ext-{suffix}-1"), "stopped")
            .await;
        let lease2 = adapter
            .reserve_sandbox(SandboxQuotaReserveRequest {
                tenant_id: tid.clone(),
                session_id: "sess-2".into(),
                provider_id: provider_id.clone(),
                vcpu_millis: 1_000,
                memory_mb: 512,
                idempotency_prefix: format!("sbx-test-{suffix}-3"),
                ttl_ms: 45_000,
            })
            .await
            .unwrap()
            .expect("lease2");
        adapter.release_sandbox_reservation(lease2).await;
    }
}
