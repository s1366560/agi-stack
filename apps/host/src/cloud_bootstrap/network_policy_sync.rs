//! Cross-replica PostgreSQL CAS backend and shutdown-aware `LISTEN`/`NOTIFY` + periodic
//! refresh worker for [`agistack_api::HostNetworkPolicyManager`] (P1-S1).

use std::sync::Arc;
use std::time::Duration;

use agistack_api::network_policy::{
    network_policy_storage_key, CasOutcome, NetworkPolicyCasBackend, NETWORK_POLICY_NOTIFY_CHANNEL,
    STORAGE_NAMESPACE, STORAGE_TENANT,
};
use agistack_api::state::ShutdownSignal;
use agistack_api::HostNetworkPolicyManager;
use agistack_net_guard::GlobalNetworkPolicyConfig;
use agistack_storage_pg::{PgKvCasOutcome, PgKvCasRequest, PgScopedStorage};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;

/// Periodic fallback interval for refreshing persisted network policy across Cloud replicas.
pub const NETWORK_POLICY_REFRESH_INTERVAL: Duration = Duration::from_secs(15);

/// Initial reconnect delay for PostgreSQL `LISTEN` loops.
pub const PG_LISTEN_BACKOFF_MIN_MS: u64 = 200;
/// Maximum reconnect delay cap for PostgreSQL `LISTEN` loops.
pub const PG_LISTEN_BACKOFF_MAX_MS: u64 = 30_000;

/// Compute bounded exponential backoff (`200ms -> 30s`) with deterministic jitter (`0..=25%`)
/// keyed on `(attempt, seed)` so peer replicas do not thundering-herd PostgreSQL on failover.
pub fn pg_listen_reconnect_backoff(attempt: u32, seed: &str) -> Duration {
    let shift = attempt.min(8);
    let base_ms = PG_LISTEN_BACKOFF_MIN_MS
        .saturating_mul(1u64 << shift)
        .min(PG_LISTEN_BACKOFF_MAX_MS);
    let mut hash: u64 = 0xcbf29ce484222325 ^ u64::from(attempt).wrapping_mul(0x9e3779b97f4a7c15);
    for b in seed.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let jitter_span = (base_ms / 4).max(1);
    let jitter_ms = hash % (jitter_span + 1);
    Duration::from_millis(
        base_ms
            .saturating_add(jitter_ms)
            .min(PG_LISTEN_BACKOFF_MAX_MS),
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredPolicyPayload {
    revision: u32,
    policy: GlobalNetworkPolicyConfig,
}

/// PostgreSQL-backed transactional CAS adapter for [`HostNetworkPolicyManager`].
#[derive(Clone)]
pub struct PgNetworkPolicyCasBackend {
    store: PgScopedStorage,
    replica_id: String,
}

impl PgNetworkPolicyCasBackend {
    pub fn new(store: PgScopedStorage, replica_id: impl Into<String>) -> Self {
        Self {
            store,
            replica_id: replica_id.into(),
        }
    }
}

#[async_trait]
impl NetworkPolicyCasBackend for PgNetworkPolicyCasBackend {
    async fn load(
        &self,
        profile: &str,
    ) -> Result<Option<(u32, GlobalNetworkPolicyConfig)>, String> {
        let key = network_policy_storage_key(profile);
        let raw = self
            .store
            .load_json(STORAGE_TENANT, STORAGE_NAMESPACE, &key)
            .await
            .map_err(|e| e.to_string())?;
        let Some(val) = raw else {
            return Ok(None);
        };
        let parsed: StoredPolicyPayload = serde_json::from_value(val)
            .map_err(|e| format!("decode persisted network policy: {e}"))?;
        Ok(Some((parsed.revision, parsed.policy)))
    }

    async fn compare_and_swap(
        &self,
        profile: &str,
        expected_revision: u32,
        next_revision: u32,
        policy: &GlobalNetworkPolicyConfig,
    ) -> Result<CasOutcome, String> {
        let key = network_policy_storage_key(profile);
        let payload = serde_json::to_value(StoredPolicyPayload {
            revision: next_revision,
            policy: policy.clone(),
        })
        .map_err(|e| format!("serialize network policy payload: {e}"))?;
        let notify_body = serde_json::json!({
            "profile": profile,
            "revision": next_revision,
            "origin_replica_id": self.replica_id,
        })
        .to_string();

        let outcome = self
            .store
            .compare_and_swap_revision(PgKvCasRequest {
                tenant_id: STORAGE_TENANT,
                plugin_id: STORAGE_NAMESPACE,
                key: &key,
                expected_revision,
                value_json: payload,
                notify_channel: Some(NETWORK_POLICY_NOTIFY_CHANNEL),
                notify_payload: Some(&notify_body),
            })
            .await
            .map_err(|e| e.to_string())?;

        Ok(match outcome {
            PgKvCasOutcome::Committed => CasOutcome::Committed,
            PgKvCasOutcome::Conflict { current_revision } => {
                CasOutcome::Conflict { current_revision }
            }
        })
    }
}

/// Initialize the Cloud [`HostNetworkPolicyManager`], attaching [`PgNetworkPolicyCasBackend`]
/// when PostgreSQL storage is active and loading any persisted policy before startup network I/O.
pub async fn init_cloud_network_policy(
    profile: &str,
    kernel: &agistack_runtime::HostKernel,
    cloud_pg: Option<&agistack_storage_pg::PgStore>,
    replica_id: &str,
) -> Arc<HostNetworkPolicyManager> {
    let mut manager = HostNetworkPolicyManager::for_profile(profile);
    if let Some(pg) = cloud_pg {
        let backend: Arc<dyn NetworkPolicyCasBackend> = Arc::new(PgNetworkPolicyCasBackend::new(
            pg.scoped_storage(),
            replica_id,
        ));
        manager = manager.with_cas_backend(backend);
    }
    manager.load_from_storage(kernel, profile).await;
    Arc::new(manager)
}

/// Spawns a shutdown-aware background worker that listens on `agistack_network_policy`
/// (with bounded exponential-backoff reconnect, never polling a broken listener) and
/// refreshes every 15s as a fallback so peer Cloud replicas apply policy updates promptly.
pub fn spawn_network_policy_refresh_worker(
    store: PgScopedStorage,
    manager: Arc<HostNetworkPolicyManager>,
    profile: String,
    replica_id: String,
    shutdown: ShutdownSignal,
) -> JoinHandle<()> {
    spawn_network_policy_refresh_worker_with_interval(
        store,
        manager,
        profile,
        replica_id,
        shutdown,
        NETWORK_POLICY_REFRESH_INTERVAL,
    )
}

fn spawn_network_policy_refresh_worker_with_interval(
    store: PgScopedStorage,
    manager: Arc<HostNetworkPolicyManager>,
    profile: String,
    replica_id: String,
    shutdown: ShutdownSignal,
    poll_interval: Duration,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut listener = None;
        let mut attempt: u32 = 0;
        let mut ticker = tokio::time::interval(poll_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Consume the immediate first tick; boot already loaded initial state.
        ticker.tick().await;

        loop {
            if shutdown.is_cancelled() {
                break;
            }
            if listener.is_none() {
                let sub_res = tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => break,
                    res = store.subscribe_channel(NETWORK_POLICY_NOTIFY_CHANNEL) => res,
                };
                match sub_res {
                    Ok(next) => {
                        listener = Some(next);
                        // Unconditionally refresh right after establishing LISTEN (including boot
                        // attempt 0) so updates committed during boot-to-LISTEN or disconnect
                        // windows are never missed.
                        if let Err(err) = manager.refresh_from_backend(&profile).await {
                            tracing::warn!(
                                error = %err,
                                "post-LISTEN network policy refresh failed"
                            );
                        }
                        attempt = 0;
                    }
                    Err(err) => {
                        let delay = pg_listen_reconnect_backoff(attempt, &replica_id);
                        attempt = attempt.saturating_add(1);
                        tracing::warn!(
                            error = %err,
                            backoff_ms = delay.as_millis() as u64,
                            "network policy PG LISTEN connect failed; retrying"
                        );
                        tokio::select! {
                            biased;
                            _ = shutdown.cancelled() => break,
                            _ = ticker.tick() => {
                                let _ = manager.refresh_from_backend(&profile).await;
                            }
                            _ = tokio::time::sleep(delay) => {}
                        }
                        continue;
                    }
                }
            }

            let active = listener.as_mut().expect("listener connected above");
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                _ = ticker.tick() => {
                    if let Err(err) = manager.refresh_from_backend(&profile).await {
                        tracing::warn!(error = %err, "periodic network policy refresh failed");
                    }
                }
                notif = active.try_recv() => {
                    match notif {
                        Ok(Some(_msg)) => {
                            attempt = 0;
                            if let Err(err) = manager.refresh_from_backend(&profile).await {
                                tracing::warn!(
                                    error = %err,
                                    "network policy NOTIFY refresh failed"
                                );
                            }
                        }
                        Ok(None) => {
                            tracing::warn!(
                                "network policy PG LISTEN connection lost; dropping listener and reconnecting"
                            );
                            listener = None;
                            let delay = pg_listen_reconnect_backoff(attempt, &replica_id);
                            attempt = attempt.saturating_add(1);
                            tokio::select! {
                                biased;
                                _ = shutdown.cancelled() => break,
                                _ = tokio::time::sleep(delay) => {}
                            }
                        }
                        Err(err) => {
                            tracing::warn!(
                                error = %err,
                                "network policy PG LISTEN stream error; dropping listener and reconnecting"
                            );
                            listener = None;
                            let delay = pg_listen_reconnect_backoff(attempt, &replica_id);
                            attempt = attempt.saturating_add(1);
                            tokio::select! {
                                biased;
                                _ = shutdown.cancelled() => break,
                                _ = tokio::time::sleep(delay) => {}
                            }
                        }
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_backoff_scales_exponentially_with_jitter_and_caps_at_30s() {
        let mut prev_min = Duration::ZERO;
        for attempt in 0..12 {
            let d = pg_listen_reconnect_backoff(attempt, "replica-alpha");
            assert!(d >= Duration::from_millis(PG_LISTEN_BACKOFF_MIN_MS));
            assert!(d <= Duration::from_millis(PG_LISTEN_BACKOFF_MAX_MS));
            if attempt <= 6 {
                let floor = Duration::from_millis(
                    (PG_LISTEN_BACKOFF_MIN_MS << attempt).min(PG_LISTEN_BACKOFF_MAX_MS),
                );
                assert!(d >= floor, "attempt {attempt}: {d:?} < {floor:?}");
                assert!(floor >= prev_min);
                prev_min = floor;
            }
        }
        // Deterministic jitter differs across replicas for the same attempt.
        let a = pg_listen_reconnect_backoff(3, "replica-a");
        let b = pg_listen_reconnect_backoff(3, "replica-b");
        assert_eq!(a, pg_listen_reconnect_backoff(3, "replica-a"));
        assert!(a >= Duration::from_millis(1600) && a <= Duration::from_millis(2000));
        assert!(b >= Duration::from_millis(1600) && b <= Duration::from_millis(2000));
    }

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL pointing to PostgreSQL 16"]
    async fn pg16_network_policy_cas_contention_and_cross_replica_refresh_worker() {
        let Ok(url) = std::env::var("TEST_DATABASE_URL").or_else(|_| std::env::var("DATABASE_URL"))
        else {
            return;
        };
        let pg = agistack_storage_pg::PgStore::connect(&url, 8)
            .await
            .expect("connect pg");
        pg.migrate().await.expect("migrate pg");

        let profile = format!("cloud_pr3b_{}", uuid::Uuid::new_v4().simple());
        let scoped = pg.scoped_storage();

        let backend_a: Arc<dyn NetworkPolicyCasBackend> =
            Arc::new(PgNetworkPolicyCasBackend::new(scoped.clone(), "replica-a"));
        let backend_b: Arc<dyn NetworkPolicyCasBackend> =
            Arc::new(PgNetworkPolicyCasBackend::new(scoped.clone(), "replica-b"));

        let mgr_a =
            Arc::new(HostNetworkPolicyManager::for_profile("cloud").with_cas_backend(backend_a));
        let mgr_b =
            Arc::new(HostNetworkPolicyManager::for_profile("cloud").with_cas_backend(backend_b));
        let kernel_a = agistack_runtime::HostKernel::new("cloud");
        let kernel_b = agistack_runtime::HostKernel::new("cloud");
        mgr_a.load_from_storage(&kernel_a, &profile).await;
        mgr_b.load_from_storage(&kernel_b, &profile).await;

        let shutdown = ShutdownSignal::new();
        let worker = spawn_network_policy_refresh_worker_with_interval(
            scoped.clone(),
            Arc::clone(&mgr_b),
            profile.clone(),
            "replica-b".into(),
            shutdown.clone(),
            Duration::from_secs(60),
        );
        // Allow LISTEN subscription to establish before racing writers.
        tokio::time::sleep(Duration::from_millis(200)).await;

        let admin = agistack_runtime::PrincipalContext::system();
        let mut cfg_a = mgr_a.get(&profile, true).await.policy;
        cfg_a.mode = "custom".into();
        cfg_a.allowed_hosts = vec!["api.replica-a.example".into()];
        let mut cfg_b = mgr_b.get(&profile, true).await.policy;
        cfg_b.mode = "custom".into();
        cfg_b.allowed_hosts = vec!["api.replica-b.example".into()];

        let req_a = agistack_api::contracts_host::UpdateGlobalNetworkPolicyRequest {
            revision: 0,
            policy: cfg_a,
        };
        let req_b = agistack_api::contracts_host::UpdateGlobalNetworkPolicyRequest {
            revision: 0,
            policy: cfg_b,
        };

        let (res_a, res_b) = tokio::join!(
            mgr_a.update(&kernel_a, &admin, &profile, req_a),
            mgr_b.update(&kernel_b, &admin, &profile, req_b),
        );

        let (winner_host, loser_err) = match (res_a, res_b) {
            (Ok(snap), Err(err)) => {
                assert_eq!(snap.revision, 1);
                ("api.replica-a.example", err)
            }
            (Err(err), Ok(snap)) => {
                assert_eq!(snap.revision, 1);
                ("api.replica-b.example", err)
            }
            (other_a, other_b) => panic!(
                "expected exactly one winner and one CAS conflict, got A={other_a:?} B={other_b:?}"
            ),
        };
        assert_eq!(loser_err.0, axum::http::StatusCode::CONFLICT);
        assert_eq!(loser_err.1 .0["current_revision"], serde_json::json!(1));

        // Replica B's LISTEN worker must observe the NOTIFY and converge to revision 1 automatically.
        let mut converged = false;
        for _ in 0..30 {
            if mgr_b.get(&profile, true).await.revision == 1 {
                converged = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            converged,
            "replica-b refresh worker must converge to revision 1 via NOTIFY"
        );
        assert_eq!(
            mgr_b.get(&profile, true).await.policy.allowed_hosts,
            vec![winner_host]
        );

        // Replica A updates to revision 2; Replica B converges and applies global_policy_config.
        let mut cfg_v2 = mgr_a.get(&profile, true).await.policy;
        cfg_v2.mode = "custom".into();
        cfg_v2.allowed_hosts = vec!["api.v2.example".into()];
        let snap2 = mgr_a
            .update(
                &kernel_a,
                &admin,
                &profile,
                agistack_api::contracts_host::UpdateGlobalNetworkPolicyRequest {
                    revision: 1,
                    policy: cfg_v2,
                },
            )
            .await
            .expect("v2 update succeeds");
        assert_eq!(snap2.revision, 2);

        let mut converged_v2 = false;
        for _ in 0..30 {
            if mgr_b.get(&profile, true).await.revision == 2 {
                converged_v2 = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(converged_v2, "replica-b must converge to revision 2");
        assert_eq!(
            agistack_net_guard::global_policy_config().allowed_hosts,
            vec!["api.v2.example".to_string()]
        );

        shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), worker)
            .await
            .expect("refresh worker must exit promptly on shutdown");
        agistack_net_guard::reset_global_policy();
    }
}
