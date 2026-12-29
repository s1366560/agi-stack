//! Authoritative sandbox quota admission port (`ConcurrentSandboxes`, `SandboxVcpuMillis`,
//! `SandboxMemoryMb`) implementing Engineering Call #2 (reserve-then-commit into
//! `external_sandbox_instances` with rollback on failure and lifecycle state transitions).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use crate::provider::{
    CloudSandboxProvider, SandboxCreateSpec, SandboxInstance, SandboxProviderResult,
};
use crate::session_manager::SessionSandboxManager;

/// Short-lived reservation TTL (45s) covering only the `reserve -> create_sandbox -> commit` window.
pub const DEFAULT_SANDBOX_QUOTA_TTL_MS: i64 = 45_000;

/// Default vCPU allocation (1.0 vCPU = 1000 millicores) when a spec omits `vcpu_millis`.
pub const DEFAULT_SANDBOX_VCPU_MILLIS: u64 = 1_000;

/// Default memory allocation (512 MiB) when a spec omits `memory_mb`.
pub const DEFAULT_SANDBOX_MEMORY_MB: u64 = 512;

/// Input request for reserving sandbox capacity across all 3 sandbox dimensions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxQuotaReserveRequest {
    pub tenant_id: String,
    pub session_id: String,
    pub provider_id: String,
    pub vcpu_millis: u64,
    pub memory_mb: u64,
    pub idempotency_prefix: String,
    pub ttl_ms: i64,
}

/// Active quota reservation handle returned by [`SandboxQuotaPort::reserve_sandbox`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxQuotaLease {
    pub reservation_ids: Vec<String>,
}

/// Authoritative external sandbox instance record persisted upon successful creation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxInstanceRecord {
    pub provider_id: String,
    pub external_sandbox_id: String,
    pub tenant_id: String,
    pub session_id: String,
    pub vcpu_millis: u64,
    pub memory_mb: u64,
    pub state: String,
}

/// Pluggable quota & lifecycle persistence port wired by `apps/host` in Cloud PostgreSQL mode.
#[async_trait]
pub trait SandboxQuotaPort: Send + Sync {
    /// Atomically reserve `ConcurrentSandboxes(1)`, `SandboxVcpuMillis`, and `SandboxMemoryMb`
    /// with a short reservation TTL before calling the infrastructure provider.
    /// Returns `Ok(Some(lease))` when enforced, or `Ok(None)` when quota enforcement is inactive.
    async fn reserve_sandbox(
        &self,
        req: SandboxQuotaReserveRequest,
    ) -> SandboxProviderResult<Option<SandboxQuotaLease>>;

    /// Upsert the newly created sandbox into `external_sandbox_instances (state='running')`
    /// and commit all reservations in `lease` so live sandboxes never expire via the 45s reaper
    /// and are never double-counted.
    async fn commit_sandbox_created(
        &self,
        lease: SandboxQuotaLease,
        instance: SandboxInstanceRecord,
    ) -> SandboxProviderResult<()>;

    /// Release all reservations in `lease` when `create_sandbox` fails or rolls back.
    async fn release_sandbox_reservation(&self, lease: SandboxQuotaLease);

    /// Update the persisted sandbox lifecycle state (`"running"`, `"paused"`, `"stopped"`).
    async fn mark_sandbox_state(&self, provider_id: &str, external_sandbox_id: &str, state: &str);
}

impl SessionSandboxManager {
    /// Builder attaching an optional [`SandboxQuotaPort`] before wrapping in `Arc`.
    pub fn with_quota_port(self, port: Arc<dyn SandboxQuotaPort>) -> Self {
        self.set_quota_port(Some(port));
        self
    }

    /// Attach or replace the active [`SandboxQuotaPort`] on a live manager.
    pub fn set_quota_port(&self, port: Option<Arc<dyn SandboxQuotaPort>>) {
        if let Ok(mut guard) = self.quota_port.write() {
            *guard = port;
        }
    }

    /// Return the currently configured [`SandboxQuotaPort`], if any.
    pub fn quota_port(&self) -> Option<Arc<dyn SandboxQuotaPort>> {
        self.quota_port
            .read()
            .ok()
            .and_then(|guard| guard.as_ref().map(Arc::clone))
    }

    pub(crate) async fn reserve_sandbox_quota_for_spec(
        &self,
        provider_id: &str,
        spec: &SandboxCreateSpec,
    ) -> SandboxProviderResult<Option<(SandboxQuotaLease, u64, u64)>> {
        let Some(port) = self.quota_port() else {
            return Ok(None);
        };
        let vcpu_millis = spec
            .vcpu_millis
            .filter(|&v| v > 0)
            .unwrap_or(DEFAULT_SANDBOX_VCPU_MILLIS);
        let memory_mb = spec
            .memory_mb
            .filter(|&v| v > 0)
            .unwrap_or(DEFAULT_SANDBOX_MEMORY_MB);
        let req = SandboxQuotaReserveRequest {
            tenant_id: spec.tenant_id.clone(),
            session_id: spec.session_id.clone(),
            provider_id: provider_id.to_string(),
            vcpu_millis,
            memory_mb,
            idempotency_prefix: format!(
                "sbx:{}:{}:{}",
                spec.tenant_id,
                spec.session_id,
                uuid::Uuid::new_v4().simple()
            ),
            ttl_ms: DEFAULT_SANDBOX_QUOTA_TTL_MS,
        };
        let lease = port.reserve_sandbox(req).await?;
        Ok(lease.map(|l| (l, vcpu_millis, memory_mb)))
    }

    pub(crate) async fn commit_or_rollback_created_sandbox(
        &self,
        provider: &Arc<dyn CloudSandboxProvider>,
        created: &SandboxInstance,
        reserved: Option<(SandboxQuotaLease, u64, u64)>,
    ) -> SandboxProviderResult<()> {
        let Some((lease, vcpu_millis, memory_mb)) = reserved else {
            return Ok(());
        };
        let Some(port) = self.quota_port() else {
            return Ok(());
        };
        let record = SandboxInstanceRecord {
            provider_id: created.provider_id.clone(),
            external_sandbox_id: created.sandbox_id.clone(),
            tenant_id: created.tenant_id.clone(),
            session_id: created.session_id.clone(),
            vcpu_millis,
            memory_mb,
            state: "running".to_string(),
        };
        if let Err(err) = port.commit_sandbox_created(lease.clone(), record).await {
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                provider.destroy_sandbox(&created.sandbox_id),
            )
            .await;
            port.release_sandbox_reservation(lease).await;
            return Err(err);
        }
        Ok(())
    }

    pub(crate) async fn release_sandbox_quota(
        &self,
        reserved: Option<(SandboxQuotaLease, u64, u64)>,
    ) {
        if let (Some(port), Some((lease, _, _))) = (self.quota_port(), reserved) {
            port.release_sandbox_reservation(lease).await;
        }
    }

    pub(crate) async fn notify_quota_sandbox_state(
        &self,
        provider_id: &str,
        sandbox_id: &str,
        state: &str,
    ) {
        if let Some(port) = self.quota_port() {
            port.mark_sandbox_state(provider_id, sandbox_id, state)
                .await;
        }
    }

    pub(crate) async fn create_sandbox_with_quota(
        &self,
        provider: &Arc<dyn CloudSandboxProvider>,
        spec: SandboxCreateSpec,
    ) -> SandboxProviderResult<SandboxInstance> {
        let reserved = self
            .reserve_sandbox_quota_for_spec(provider.provider_id(), &spec)
            .await?;
        let created = match provider.create_sandbox(spec).await {
            Ok(inst) => inst,
            Err(err) => {
                self.release_sandbox_quota(reserved).await;
                return Err(err);
            }
        };
        self.commit_or_rollback_created_sandbox(provider, &created, reserved)
            .await?;
        Ok(created)
    }
}

#[cfg(test)]
#[path = "quota_port_tests.rs"]
mod tests;
