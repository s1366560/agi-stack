//! Multi-replica Cloud plugin cluster convergence wire contracts (`ts-rs`)
//! and single-call aggregation helper (RFC 0001 §6.4).

use agistack_plugins::cluster_backend::{
    ClusterReplicaStateRecord, ClusterSyncSummary, PluginManagementMode,
};
use agistack_plugins::PluginManager;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct PluginReplicaSyncDto {
    pub replica_id: String,
    #[ts(type = "number")]
    pub applied_revision: u64,
    pub sync_phase: String,
    #[ts(type = "number")]
    pub last_sync_ms: i64,
    #[ts(optional)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

impl From<ClusterReplicaStateRecord> for PluginReplicaSyncDto {
    fn from(r: ClusterReplicaStateRecord) -> Self {
        Self {
            replica_id: r.replica_id,
            applied_revision: r.applied_revision.max(0) as u64,
            sync_phase: r.sync_phase.as_str().to_string(),
            last_sync_ms: r.last_sync_ms,
            last_error: r.last_error,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct PluginClusterSyncDto {
    #[ts(type = "number")]
    pub desired_revision: u64,
    #[ts(type = "number")]
    pub active_replicas: usize,
    #[ts(type = "number")]
    pub synced_replicas: usize,
    #[ts(type = "number")]
    pub syncing_replicas: usize,
    #[ts(type = "number")]
    pub degraded_replicas: usize,
    pub status: String,
    #[ts(optional)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub management_mode: Option<String>,
    pub replicas: Vec<PluginReplicaSyncDto>,
}

impl PluginClusterSyncDto {
    pub fn from_summary(summary: ClusterSyncSummary, mode: PluginManagementMode) -> Self {
        Self {
            desired_revision: summary.desired_revision.max(0) as u64,
            active_replicas: summary.active_replicas,
            synced_replicas: summary.synced_replicas,
            syncing_replicas: summary.syncing_replicas,
            degraded_replicas: summary.degraded_replicas,
            status: summary.status.as_str().to_string(),
            management_mode: Some(mode.as_str().to_string()),
            replicas: summary.replicas.into_iter().map(Into::into).collect(),
        }
    }

    pub fn unknown(desired_revision: u64, mode: PluginManagementMode) -> Self {
        Self {
            desired_revision,
            active_replicas: 0,
            synced_replicas: 0,
            syncing_replicas: 0,
            degraded_replicas: 0,
            status: "unknown".to_string(),
            management_mode: Some(mode.as_str().to_string()),
            replicas: Vec::new(),
        }
    }
}

/// Resolve the cluster convergence snapshot once per HTTP handler invocation.
/// Returns `None` in single-node modes so `cluster_sync` is omitted from JSON;
/// returns `Some(status="unknown")` if PostgreSQL aggregation fails in cluster mode
/// so the Web UI pauses write actions fail-closed (RFC 0001 §6.4 rule 4).
pub(crate) async fn resolve_cluster_sync(pm: &PluginManager) -> Option<PluginClusterSyncDto> {
    if !pm.is_cluster_mode() {
        return None;
    }
    let mode = pm.management_mode();
    match pm.aggregate_cluster_sync().await {
        Ok(summary) => Some(PluginClusterSyncDto::from_summary(summary, mode)),
        Err(err) => {
            tracing::warn!(
                error = %err,
                "failed to aggregate plugin cluster sync status; returning unknown"
            );
            let desired_revision = pm
                .cluster_readiness()
                .map(|r| r.desired_revision.max(0) as u64)
                .unwrap_or(0);
            Some(PluginClusterSyncDto::unknown(desired_revision, mode))
        }
    }
}

/// Resolve `cluster_sync` and `tasks` for `GET /api/v1/plugins`.
/// On a full PostgreSQL outage in cluster mode where `list_tasks_cluster` also fails,
/// degrades cleanly to `tasks = []` and `cluster_sync.status = "unknown"` so the endpoint
/// still returns HTTP 200 and the Web UI pauses write actions fail-closed (RFC 0001 §6.4).
pub(crate) async fn resolve_overview_cluster_sync_and_tasks(
    pm: &PluginManager,
    fallback_revision: u64,
) -> Result<(Option<PluginClusterSyncDto>, Vec<super::PluginTaskDto>), String> {
    let mut cluster_sync = resolve_cluster_sync(pm).await;
    match pm.list_tasks_cluster().await {
        Ok(raw_tasks) => {
            let tasks = raw_tasks
                .into_iter()
                .map(|t| super::PluginTaskDto::from(t).with_cluster_sync(cluster_sync.clone()))
                .collect();
            Ok((cluster_sync, tasks))
        }
        Err(err) if pm.is_cluster_mode() => {
            tracing::warn!(
                error = %err,
                "failed to list cluster plugin tasks during overview; degrading cluster_sync to unknown"
            );
            let desired_revision = pm
                .cluster_readiness()
                .map(|r| r.desired_revision.max(0) as u64)
                .unwrap_or(fallback_revision);
            cluster_sync = Some(PluginClusterSyncDto::unknown(
                desired_revision,
                pm.management_mode(),
            ));
            Ok((cluster_sync, Vec::new()))
        }
        Err(err) => Err(err),
    }
}
