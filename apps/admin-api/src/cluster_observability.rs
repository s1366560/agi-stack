//! Decision D-2 direct read-only shared PostgreSQL aggregation for RFC 0001 plugin sync
//! and RFC 0002 agent workspaces / volume GC queue (never exposes secrets).

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use agistack_admin_contracts::{
    ClusterPluginPackageSummaryDto, ClusterPluginPinSummaryDto, ClusterPluginReplicaSummaryDto,
    ClusterPluginSyncOverviewDto, ClusterPluginTaskSummaryDto, ClusterVolumeGcEntryDto,
    ClusterWorkspaceSummaryDto, ClusterWorkspacesOverviewDto, FreshnessState,
};
use agistack_saas_governance::now_ms;
use async_trait::async_trait;
use sqlx::{PgPool, Row};

use crate::error::{AdminError, AdminResult};

/// Read-only shared-PG observability aggregation port for RFC 0001 and RFC 0002 (Decision D-2).
#[async_trait]
pub trait ClusterObservabilityReader: Send + Sync {
    async fn read_plugin_sync_overview(
        &self,
        cluster_namespace: &str,
        cluster_name: &str,
        project_id: &str,
        profile_name: &str,
    ) -> AdminResult<ClusterPluginSyncOverviewDto>;

    async fn read_workspaces_overview(
        &self,
        cluster_namespace: &str,
        cluster_name: &str,
        project_id: &str,
        tenant_filter: Option<&[String]>,
    ) -> AdminResult<ClusterWorkspacesOverviewDto>;
}

/// Direct read-only PostgreSQL aggregator querying migrations `0016` & `0019`.
#[derive(Clone)]
pub struct PgClusterObservabilityReader {
    pool: PgPool,
}

impl PgClusterObservabilityReader {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl ClusterObservabilityReader for PgClusterObservabilityReader {
    async fn read_plugin_sync_overview(
        &self,
        cluster_namespace: &str,
        cluster_name: &str,
        project_id: &str,
        profile_name: &str,
    ) -> AdminResult<ClusterPluginSyncOverviewDto> {
        let now = now_ms();
        let head = sqlx::query(
            "SELECT desired_revision, bootstrap_status \
             FROM plugin_cluster_head \
             WHERE project_id = $1 AND profile_name = $2",
        )
        .bind(project_id)
        .bind(profile_name)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AdminError::Internal(format!("query plugin_cluster_head: {e}")))?;

        let (desired_revision, bootstrap_status, head_exists) = match head {
            Some(row) => (
                row.get::<i64, _>("desired_revision"),
                row.get::<String, _>("bootstrap_status"),
                true,
            ),
            None => (0_i64, "uninitialized".to_string(), false),
        };

        let pkg_rows = sqlx::query(
            "SELECT p.plugin_id, p.installation_id, p.current_version, p.previous_version, \
                    p.source, p.parallel_revision, p.updated_at_ms, \
                    COALESCE((SELECT BOOL_OR(r.enabled) FROM plugin_desired_rows r \
                              WHERE r.project_id = p.project_id \
                                AND r.profile_name = p.profile_name \
                                AND r.plugin_id = p.plugin_id), TRUE) AS enabled \
             FROM plugin_desired_packages p \
             WHERE p.project_id = $1 AND p.profile_name = $2 \
             ORDER BY p.plugin_id ASC",
        )
        .bind(project_id)
        .bind(profile_name)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AdminError::Internal(format!("query plugin_desired_packages: {e}")))?;

        let packages: Vec<ClusterPluginPackageSummaryDto> = pkg_rows
            .into_iter()
            .map(|row| ClusterPluginPackageSummaryDto {
                plugin_id: row.get("plugin_id"),
                installation_id: row.get("installation_id"),
                current_version: row.get("current_version"),
                previous_version: row.get("previous_version"),
                source: row.get("source"),
                enabled: row.get("enabled"),
                parallel_revision: row.get("parallel_revision"),
                updated_at_ms: row.get("updated_at_ms"),
            })
            .collect();

        let replica_rows = sqlx::query(
            "SELECT replica_id, host_version, applied_revision, sync_phase, last_error, \
                    last_sync_ms, heartbeat_at_ms, lease_expires_at_ms \
             FROM plugin_replica_state \
             WHERE project_id = $1 AND profile_name = $2 \
             ORDER BY replica_id ASC",
        )
        .bind(project_id)
        .bind(profile_name)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AdminError::Internal(format!("query plugin_replica_state: {e}")))?;

        let mut active_replicas = 0_u64;
        let mut synced_replicas = 0_u64;
        let mut syncing_replicas = 0_u64;
        let mut degraded_replicas = 0_u64;
        let mut replicas = Vec::with_capacity(replica_rows.len());
        for row in replica_rows {
            let applied_revision: i64 = row.get("applied_revision");
            let sync_phase: String = row.get("sync_phase");
            let lease_expires_at_ms: i64 = row.get("lease_expires_at_ms");
            if lease_expires_at_ms > now {
                active_replicas += 1;
                if sync_phase == "degraded" {
                    degraded_replicas += 1;
                } else if sync_phase == "synced" && applied_revision >= desired_revision {
                    synced_replicas += 1;
                } else {
                    syncing_replicas += 1;
                }
            }
            replicas.push(ClusterPluginReplicaSummaryDto {
                replica_id: row.get("replica_id"),
                host_version: row.get("host_version"),
                applied_revision,
                sync_phase,
                last_error: row.get("last_error"),
                last_sync_ms: row.get("last_sync_ms"),
                heartbeat_at_ms: row.get("heartbeat_at_ms"),
            });
        }

        let task_rows = sqlx::query(
            "SELECT task_id, plugin_id, operation, status, claimed_by_replica, \
                    attempt_count, error_message, created_at_ms, finished_at_ms \
             FROM plugin_tasks \
             WHERE project_id = $1 AND profile_name = $2 \
             ORDER BY created_at_ms DESC \
             LIMIT 50",
        )
        .bind(project_id)
        .bind(profile_name)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AdminError::Internal(format!("query plugin_tasks: {e}")))?;

        let tasks: Vec<ClusterPluginTaskSummaryDto> = task_rows
            .into_iter()
            .map(|row| ClusterPluginTaskSummaryDto {
                task_id: row.get("task_id"),
                plugin_id: row.get("plugin_id"),
                operation: row.get("operation"),
                status: row.get("status"),
                claimed_by_replica: row.get("claimed_by_replica"),
                attempt_count: row.get("attempt_count"),
                error_message: row.get("error_message"),
                created_at_ms: row.get("created_at_ms"),
                finished_at_ms: row.get("finished_at_ms"),
            })
            .collect();

        let pin_rows = sqlx::query(
            "SELECT pin_id, pin_kind, archive_sha256, holder_id, expires_at_ms \
             FROM plugin_artifact_pins \
             WHERE project_id = $1 AND expires_at_ms > $2 \
             ORDER BY expires_at_ms ASC",
        )
        .bind(project_id)
        .bind(now)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AdminError::Internal(format!("query plugin_artifact_pins: {e}")))?;

        let artifact_pins: Vec<ClusterPluginPinSummaryDto> = pin_rows
            .into_iter()
            .map(|row| ClusterPluginPinSummaryDto {
                pin_id: row.get("pin_id"),
                pin_kind: row.get("pin_kind"),
                archive_sha256: row.get("archive_sha256"),
                holder_id: row.get("holder_id"),
                expires_at_ms: row.get("expires_at_ms"),
            })
            .collect();

        let sync_status = if !head_exists {
            "uninitialized"
        } else if degraded_replicas > 0 {
            "degraded"
        } else if active_replicas > 0 && synced_replicas == active_replicas {
            "synced"
        } else if active_replicas > 0 {
            "syncing"
        } else {
            "no_active_replicas"
        };

        Ok(ClusterPluginSyncOverviewDto {
            cluster_namespace: cluster_namespace.to_string(),
            cluster_name: cluster_name.to_string(),
            project_id: project_id.to_string(),
            profile_name: profile_name.to_string(),
            freshness: FreshnessState::Fresh,
            sync_status: sync_status.to_string(),
            bootstrap_status,
            desired_revision,
            active_replicas,
            synced_replicas,
            syncing_replicas,
            degraded_replicas,
            packages,
            replicas,
            tasks,
            artifact_pins,
            observed_at_ms: now,
            error_detail: None,
        })
    }

    async fn read_workspaces_overview(
        &self,
        cluster_namespace: &str,
        cluster_name: &str,
        project_id: &str,
        tenant_filter: Option<&[String]>,
    ) -> AdminResult<ClusterWorkspacesOverviewDto> {
        let now = now_ms();
        let ws_rows = match tenant_filter {
            Some([]) => Vec::new(),
            Some(tenants) => sqlx::query(
                "SELECT w.tenant_id, w.project_id, w.workspace_id, w.owner_user_id, w.name, \
                        w.visibility, w.provider_id, w.persistence_mode, w.cube_volume_id, \
                        w.volume_driver, w.lifecycle_state, w.persistence_status, \
                        w.active_sandbox_id, w.active_sandbox_state, w.updated_at_ms, \
                        l.lease_owner, COALESCE(l.lease_epoch, 0) AS lease_epoch, \
                        l.lease_expires_at_ms, \
                        COALESCE(l.dirty_exec_in_flight, FALSE) AS dirty_exec_in_flight \
                 FROM agent_workspaces w \
                 LEFT JOIN workspace_leases l \
                   ON l.tenant_id = w.tenant_id \
                  AND l.project_id = w.project_id \
                  AND l.workspace_id = w.workspace_id \
                 WHERE w.project_id = $1 AND w.tenant_id = ANY($2) \
                 ORDER BY w.updated_at_ms DESC \
                 LIMIT 200",
            )
            .bind(project_id)
            .bind(tenants)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AdminError::Internal(format!("query agent_workspaces: {e}")))?,
            None => sqlx::query(
                "SELECT w.tenant_id, w.project_id, w.workspace_id, w.owner_user_id, w.name, \
                        w.visibility, w.provider_id, w.persistence_mode, w.cube_volume_id, \
                        w.volume_driver, w.lifecycle_state, w.persistence_status, \
                        w.active_sandbox_id, w.active_sandbox_state, w.updated_at_ms, \
                        l.lease_owner, COALESCE(l.lease_epoch, 0) AS lease_epoch, \
                        l.lease_expires_at_ms, \
                        COALESCE(l.dirty_exec_in_flight, FALSE) AS dirty_exec_in_flight \
                 FROM agent_workspaces w \
                 LEFT JOIN workspace_leases l \
                   ON l.tenant_id = w.tenant_id \
                  AND l.project_id = w.project_id \
                  AND l.workspace_id = w.workspace_id \
                 WHERE w.project_id = $1 \
                 ORDER BY w.updated_at_ms DESC \
                 LIMIT 200",
            )
            .bind(project_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AdminError::Internal(format!("query agent_workspaces: {e}")))?,
        };

        let workspaces: Vec<ClusterWorkspaceSummaryDto> = ws_rows
            .into_iter()
            .map(|row| ClusterWorkspaceSummaryDto {
                tenant_id: row.get("tenant_id"),
                project_id: row.get("project_id"),
                workspace_id: row.get("workspace_id"),
                owner_user_id: row.get("owner_user_id"),
                name: row.get("name"),
                visibility: row.get("visibility"),
                provider_id: row.get("provider_id"),
                persistence_mode: row.get("persistence_mode"),
                cube_volume_id: row.get("cube_volume_id"),
                volume_driver: row.get("volume_driver"),
                lifecycle_state: row.get("lifecycle_state"),
                persistence_status: row.get("persistence_status"),
                active_sandbox_id: row.get("active_sandbox_id"),
                active_sandbox_state: row.get("active_sandbox_state"),
                lease_owner: row.get("lease_owner"),
                lease_epoch: row.get("lease_epoch"),
                lease_expires_at_ms: row.get("lease_expires_at_ms"),
                dirty_exec_in_flight: row.get("dirty_exec_in_flight"),
                updated_at_ms: row.get("updated_at_ms"),
            })
            .collect();

        let gc_rows = match tenant_filter {
            Some([]) => Vec::new(),
            Some(tenants) => sqlx::query(
                "SELECT tenant_id, project_id, workspace_id, cube_volume_id, reason, \
                        enqueued_at_ms, last_attempt_ms, attempt_count, last_error \
                 FROM workspace_volume_gc_queue \
                 WHERE project_id = $1 AND tenant_id = ANY($2) \
                 ORDER BY enqueued_at_ms ASC \
                 LIMIT 200",
            )
            .bind(project_id)
            .bind(tenants)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AdminError::Internal(format!("query workspace_volume_gc_queue: {e}")))?,
            None => sqlx::query(
                "SELECT tenant_id, project_id, workspace_id, cube_volume_id, reason, \
                        enqueued_at_ms, last_attempt_ms, attempt_count, last_error \
                 FROM workspace_volume_gc_queue \
                 WHERE project_id = $1 \
                 ORDER BY enqueued_at_ms ASC \
                 LIMIT 200",
            )
            .bind(project_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AdminError::Internal(format!("query workspace_volume_gc_queue: {e}")))?,
        };

        let volume_gc_queue: Vec<ClusterVolumeGcEntryDto> = gc_rows
            .into_iter()
            .map(|row| ClusterVolumeGcEntryDto {
                tenant_id: row.get("tenant_id"),
                project_id: row.get("project_id"),
                workspace_id: row.get("workspace_id"),
                cube_volume_id: row.get("cube_volume_id"),
                reason: row.get("reason"),
                enqueued_at_ms: row.get("enqueued_at_ms"),
                last_attempt_ms: row.get("last_attempt_ms"),
                attempt_count: row.get("attempt_count"),
                last_error: row.get("last_error"),
            })
            .collect();

        let reconciling_count = workspaces
            .iter()
            .filter(|w| w.lifecycle_state == "reconciling")
            .count() as u64;

        Ok(ClusterWorkspacesOverviewDto {
            cluster_namespace: cluster_namespace.to_string(),
            cluster_name: cluster_name.to_string(),
            project_id: project_id.to_string(),
            freshness: FreshnessState::Fresh,
            total_workspaces: workspaces.len() as u64,
            reconciling_count,
            pending_gc_count: volume_gc_queue.len() as u64,
            workspaces,
            volume_gc_queue,
            observed_at_ms: now,
            error_detail: None,
        })
    }
}

#[derive(Default)]
struct InMemoryObsState {
    plugins: BTreeMap<(String, String), ClusterPluginSyncOverviewDto>,
    workspaces: BTreeMap<(String, String), ClusterWorkspacesOverviewDto>,
}

/// Offline in-memory [`ClusterObservabilityReader`] for deterministic unit & router tests.
#[derive(Clone, Default)]
pub struct InMemoryClusterObservabilityReader {
    inner: Arc<RwLock<InMemoryObsState>>,
}

impl InMemoryClusterObservabilityReader {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_plugin_overview(&self, ns: &str, name: &str, dto: ClusterPluginSyncOverviewDto) {
        if let Ok(mut g) = self.inner.write() {
            g.plugins.insert((ns.to_string(), name.to_string()), dto);
        }
    }

    pub fn set_workspaces_overview(&self, ns: &str, name: &str, dto: ClusterWorkspacesOverviewDto) {
        if let Ok(mut g) = self.inner.write() {
            g.workspaces.insert((ns.to_string(), name.to_string()), dto);
        }
    }
}

#[async_trait]
impl ClusterObservabilityReader for InMemoryClusterObservabilityReader {
    async fn read_plugin_sync_overview(
        &self,
        cluster_namespace: &str,
        cluster_name: &str,
        project_id: &str,
        profile_name: &str,
    ) -> AdminResult<ClusterPluginSyncOverviewDto> {
        let g = self
            .inner
            .read()
            .map_err(|_| AdminError::Internal("in-memory observability lock poisoned".into()))?;
        if let Some(dto) = g
            .plugins
            .get(&(cluster_namespace.to_string(), cluster_name.to_string()))
        {
            return Ok(dto.clone());
        }
        Ok(ClusterPluginSyncOverviewDto {
            cluster_namespace: cluster_namespace.to_string(),
            cluster_name: cluster_name.to_string(),
            project_id: project_id.to_string(),
            profile_name: profile_name.to_string(),
            freshness: FreshnessState::Fresh,
            sync_status: "synced".into(),
            bootstrap_status: "completed".into(),
            desired_revision: 0,
            active_replicas: 0,
            synced_replicas: 0,
            syncing_replicas: 0,
            degraded_replicas: 0,
            packages: Vec::new(),
            replicas: Vec::new(),
            tasks: Vec::new(),
            artifact_pins: Vec::new(),
            observed_at_ms: now_ms(),
            error_detail: None,
        })
    }

    async fn read_workspaces_overview(
        &self,
        cluster_namespace: &str,
        cluster_name: &str,
        project_id: &str,
        tenant_filter: Option<&[String]>,
    ) -> AdminResult<ClusterWorkspacesOverviewDto> {
        let g = self
            .inner
            .read()
            .map_err(|_| AdminError::Internal("in-memory observability lock poisoned".into()))?;
        if let Some(mut dto) = g
            .workspaces
            .get(&(cluster_namespace.to_string(), cluster_name.to_string()))
            .cloned()
        {
            if let Some(tenants) = tenant_filter {
                dto.workspaces
                    .retain(|w| tenants.iter().any(|t| t == &w.tenant_id));
                dto.volume_gc_queue
                    .retain(|e| tenants.iter().any(|t| t == &e.tenant_id));
                dto.total_workspaces = dto.workspaces.len() as u64;
                dto.reconciling_count = dto
                    .workspaces
                    .iter()
                    .filter(|w| w.lifecycle_state == "reconciling")
                    .count() as u64;
                dto.pending_gc_count = dto.volume_gc_queue.len() as u64;
            }
            return Ok(dto);
        }
        Ok(ClusterWorkspacesOverviewDto {
            cluster_namespace: cluster_namespace.to_string(),
            cluster_name: cluster_name.to_string(),
            project_id: project_id.to_string(),
            freshness: FreshnessState::Fresh,
            total_workspaces: 0,
            reconciling_count: 0,
            pending_gc_count: 0,
            workspaces: Vec::new(),
            volume_gc_queue: Vec::new(),
            observed_at_ms: now_ms(),
            error_detail: None,
        })
    }
}
