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
    pub template_id: String,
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

/// Destroy a newly created remote sandbox and verify its absence on the provider before
/// allowing DurableVolume single-writer fencing or pending intents to be cleared.
pub(crate) async fn confirm_remote_sandbox_destroyed(
    provider: &Arc<dyn CloudSandboxProvider>,
    sandbox_id: &str,
) -> bool {
    let destroyed = match provider.destroy_sandbox(sandbox_id).await {
        Ok(()) | Err(crate::provider::SandboxProviderError::NotFound(_)) => true,
        Err(_) => false,
    };
    if !destroyed {
        return false;
    }
    match provider.list_remote_sandboxes().await {
        Ok(remote) => remote.iter().all(|s| s.sandbox_id != sandbox_id),
        Err(crate::provider::SandboxProviderError::Unsupported(_, _)) => {
            matches!(provider.get_sandbox(sandbox_id).await, Ok(None))
        }
        Err(_) => false,
    }
}

fn build_sandbox_instance_record(
    created: &SandboxInstance,
    vcpu_millis: u64,
    memory_mb: u64,
) -> SandboxInstanceRecord {
    let template_id = if created.template_id.trim().is_empty() {
        "default".to_string()
    } else {
        created.template_id.clone()
    };
    SandboxInstanceRecord {
        provider_id: created.provider_id.clone(),
        external_sandbox_id: created.sandbox_id.clone(),
        tenant_id: created.tenant_id.clone(),
        session_id: created.session_id.clone(),
        template_id,
        vcpu_millis,
        memory_mb,
        state: "running".to_string(),
    }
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

    /// Commit a created sandbox's quota reservations without performing remote destroy; on
    /// error, releases the pending quota reservations so the caller can perform verified
    /// remote cleanup (used by DurableVolume mode to preserve single-writer fencing).
    pub(crate) async fn commit_created_sandbox_only(
        &self,
        created: &SandboxInstance,
        reserved: Option<(SandboxQuotaLease, u64, u64)>,
    ) -> SandboxProviderResult<()> {
        let Some((lease, vcpu_millis, memory_mb)) = reserved else {
            return Ok(());
        };
        let Some(port) = self.quota_port() else {
            return Ok(());
        };
        let record = build_sandbox_instance_record(created, vcpu_millis, memory_mb);
        if let Err(err) = port.commit_sandbox_created(lease.clone(), record).await {
            port.release_sandbox_reservation(lease).await;
            return Err(err);
        }
        Ok(())
    }

    pub(crate) async fn commit_or_rollback_created_sandbox(
        &self,
        provider: &Arc<dyn CloudSandboxProvider>,
        created: &SandboxInstance,
        reserved: Option<(SandboxQuotaLease, u64, u64)>,
    ) -> SandboxProviderResult<()> {
        if let Err(err) = self.commit_created_sandbox_only(created, reserved).await {
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                provider.destroy_sandbox(&created.sandbox_id),
            )
            .await;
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

    /// Sync local lease state to `Unknown` and mark the remote sandbox `"stopped"` in the
    /// authoritative quota table whenever remote disappearance (`NotFound` / `Ok(None)`) is seen.
    pub(crate) async fn mark_lease_missing(
        &self,
        key: &(String, String),
        provider_id: &str,
        sandbox_id: &str,
    ) {
        self.sync_lease_state(key, sandbox_id, crate::provider::SandboxState::Unknown);
        self.clear_coordinated_sandbox_after_termination(key, sandbox_id, false)
            .await;
        self.notify_quota_sandbox_state(provider_id, sandbox_id, "stopped")
            .await;
    }

    pub(crate) async fn destroy_superseded_lease(
        &self,
        superseded: Option<crate::session_fallback::SessionSandboxLease>,
    ) {
        let Some(old) = superseded else {
            return;
        };
        if let Some(provider) = self.registry.get(&old.provider_id) {
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                provider.destroy_sandbox(&old.sandbox_id),
            )
            .await;
        }
        self.notify_quota_sandbox_state(&old.provider_id, &old.sandbox_id, "stopped")
            .await;
    }

    pub(crate) fn release_pre_intent_volumes(
        &self,
        key: &(String, String),
        newly_reserved: &[String],
    ) {
        if self.leases.read().is_ok_and(|g| !g.contains_key(key)) {
            self.release_unused_writable_volumes_for_session(key, &[]);
        } else {
            self.rollback_writable_volume_reservations(key, newly_reserved);
        }
    }

    pub(crate) fn clear_pending_and_release_volumes_if_idle(
        &self,
        key: &(String, String),
        intent_id: &str,
    ) {
        if let Ok(mut guard) = self.pending_durable_creates.write() {
            if guard
                .get(key)
                .is_some_and(|p| p.intent.intent_id == intent_id)
            {
                guard.remove(key);
            }
        }
        if self.leases.read().is_ok_and(|g| !g.contains_key(key)) {
            self.release_unused_writable_volumes_for_session(key, &[]);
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
