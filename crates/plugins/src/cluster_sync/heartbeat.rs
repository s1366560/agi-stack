//! Per-replica heartbeat telemetry (`plugin_replica_state`) and draining transitions.

use std::sync::Arc;

use agistack_runtime::FiberState;
use serde_json::{json, Value};

use crate::cluster_backend::{ClusterSyncPhase, ClusterUpsertReplicaStateInput};
use crate::manager::PluginManager;

impl PluginManager {
    /// Build a strictly secret-free snapshot of mounted plugins on this replica for
    /// `plugin_replica_state.plugins_json`.
    pub(crate) fn build_replica_plugins_telemetry(&self) -> Value {
        let mut items = Vec::new();
        let all = self.all_known_manifests();
        let registry = self.kernel.context().plugin_registry();
        let ledger = self.ledger.read().ok().map(|l| l.clone());
        let mounted = self
            .cluster_runtime()
            .and_then(|rt| rt.mounted_packages.read().ok().map(|m| m.clone()))
            .unwrap_or_default();

        for (row_id, manifest, is_disk) in all {
            let fiber = registry.get(&row_id);
            let state = fiber
                .as_ref()
                .map(|f| f.state)
                .unwrap_or(FiberState::Disposed);
            let enabled = state == FiberState::Active;
            let last_error = fiber.and_then(|f| f.last_error);
            let pkg_id = self
                .instance_package(&row_id)
                .unwrap_or_else(|| row_id.clone());
            let dir_sha256 = if is_disk {
                ledger
                    .as_ref()
                    .and_then(|l| l.packages.get(&pkg_id))
                    .map(|r| r.sha256.clone())
                    .filter(|s| !s.is_empty())
                    .or_else(|| self.installed_artifact_digest(&pkg_id))
            } else {
                None
            };
            let archive_sha256 = mounted.get(&pkg_id).map(|p| &p.archive_sha256);
            let generation = ledger
                .as_ref()
                .and_then(|l| l.parallel.get(&pkg_id))
                .map(|r| r.revision)
                .unwrap_or(0);
            let execution = if enabled && manifest.runtime.is_process() {
                self.process_diagnostics.snapshot(&row_id)
            } else {
                None
            };
            items.push(json!({
                "row_id": row_id,
                "plugin_id": pkg_id,
                "version": manifest.version,
                "dir_sha256": dir_sha256,
                "archive_sha256": archive_sha256,
                "generation": generation,
                "enabled": enabled,
                "state": format!("{state:?}").to_ascii_lowercase(),
                "execution": execution,
                "last_error": last_error,
            }));
        }
        Value::Array(items)
    }

    /// Upsert this replica's observed state & lease into PostgreSQL once.
    pub async fn push_cluster_heartbeat_once(&self) -> Result<(), String> {
        let Some(rt) = self.cluster_runtime() else {
            return Ok(());
        };
        let readiness = rt.readiness_snapshot();
        let plugins_json = self.build_replica_plugins_telemetry();
        rt.backend
            .state
            .upsert_replica_state(&ClusterUpsertReplicaStateInput {
                replica_id: rt.backend.replica_id.clone(),
                boot_id: rt.backend.boot_id.clone(),
                host_version: self.host_version().to_string(),
                applied_revision: readiness.applied_revision,
                applied_trust_generation: readiness.applied_trust_generation,
                sync_phase: readiness.phase,
                plugins_json,
                last_error: readiness.last_error,
                last_sync_ms: readiness.last_sync_ms,
                lease_ttl_ms: rt.backend.config.heartbeat_lease_ttl_ms,
            })
            .await?;
        Ok(())
    }

    /// Mark this replica as `draining` during graceful shutdown so it leaves the active
    /// cluster convergence denominator immediately.
    pub async fn mark_cluster_draining(&self) -> Result<(), String> {
        let Some(rt) = self.cluster_runtime() else {
            return Ok(());
        };
        rt.update_readiness(|r| {
            r.phase = ClusterSyncPhase::Draining;
        });
        let _ = rt.shutdown.send(true);
        let _ = rt
            .backend
            .state
            .mark_replica_draining(&rt.backend.replica_id, &rt.backend.boot_id)
            .await?;
        Ok(())
    }
}

pub(super) async fn run_heartbeat_loop(pm: Arc<PluginManager>) {
    let Some(rt) = pm.cluster_runtime() else {
        return;
    };
    let interval = rt
        .backend
        .config
        .heartbeat_interval
        .max(std::time::Duration::from_millis(50));
    let mut shutdown_rx = rt.shutdown.subscribe();
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                if *shutdown_rx.borrow() {
                    break;
                }
                if let Err(err) = pm.push_cluster_heartbeat_once().await {
                    tracing::warn!(error = %err, "cluster plugin replica heartbeat failed");
                }
            }
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
}
