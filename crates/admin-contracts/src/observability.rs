//! RFC 0001 cluster plugin sync overview, RFC 0002 cluster workspace & volume-GC
//! read-aggregation DTOs, and PlatformSuperadmin-only Host forwarding DTOs (Decision D-2).

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::infra::FreshnessState;

/// Read-only summary of a desired plugin package in `plugin_desired_packages`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/admin-contracts/src/generated/")]
pub struct ClusterPluginPackageSummaryDto {
    pub plugin_id: String,
    pub installation_id: String,
    pub current_version: String,
    pub previous_version: Option<String>,
    pub source: String,
    pub enabled: bool,
    #[ts(type = "number")]
    pub parallel_revision: i64,
    #[ts(type = "number")]
    pub updated_at_ms: i64,
}

/// Read-only per-replica convergence row from `plugin_replica_state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/admin-contracts/src/generated/")]
pub struct ClusterPluginReplicaSummaryDto {
    pub replica_id: String,
    pub host_version: String,
    #[ts(type = "number")]
    pub applied_revision: i64,
    pub sync_phase: String,
    pub last_error: Option<String>,
    #[ts(type = "number")]
    pub last_sync_ms: i64,
    #[ts(type = "number")]
    pub heartbeat_at_ms: i64,
}

/// Read-only cluster FIFO task row from `plugin_tasks`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/admin-contracts/src/generated/")]
pub struct ClusterPluginTaskSummaryDto {
    pub task_id: String,
    pub plugin_id: String,
    pub operation: String,
    pub status: String,
    pub claimed_by_replica: Option<String>,
    pub attempt_count: i32,
    pub error_message: Option<String>,
    #[ts(type = "number")]
    pub created_at_ms: i64,
    #[ts(type = "number | null")]
    pub finished_at_ms: Option<i64>,
}

/// Read-only backup/policy pin barrier row from `plugin_artifact_pins`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/admin-contracts/src/generated/")]
pub struct ClusterPluginPinSummaryDto {
    pub pin_id: String,
    pub pin_kind: String,
    pub archive_sha256: Option<String>,
    pub holder_id: String,
    #[ts(type = "number")]
    pub expires_at_ms: i64,
}

/// Aggregated RFC 0001 multi-replica plugin sync view for a cluster.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/admin-contracts/src/generated/")]
pub struct ClusterPluginSyncOverviewDto {
    pub cluster_namespace: String,
    pub cluster_name: String,
    pub project_id: String,
    pub profile_name: String,
    pub freshness: FreshnessState,
    pub sync_status: String,
    pub bootstrap_status: String,
    #[ts(type = "number")]
    pub desired_revision: i64,
    #[ts(type = "number")]
    pub active_replicas: u64,
    #[ts(type = "number")]
    pub synced_replicas: u64,
    #[ts(type = "number")]
    pub syncing_replicas: u64,
    #[ts(type = "number")]
    pub degraded_replicas: u64,
    pub packages: Vec<ClusterPluginPackageSummaryDto>,
    pub replicas: Vec<ClusterPluginReplicaSummaryDto>,
    pub tasks: Vec<ClusterPluginTaskSummaryDto>,
    pub artifact_pins: Vec<ClusterPluginPinSummaryDto>,
    #[ts(type = "number")]
    pub observed_at_ms: i64,
    pub error_detail: Option<String>,
}

/// Non-secret metadata summary of an RFC 0002 agent workspace joined with its lease state.
/// Never includes `envdAccessToken` or `CUBE_API_KEY`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/admin-contracts/src/generated/")]
pub struct ClusterWorkspaceSummaryDto {
    pub tenant_id: String,
    pub project_id: String,
    pub workspace_id: String,
    pub owner_user_id: String,
    pub name: String,
    pub visibility: String,
    pub provider_id: String,
    pub persistence_mode: String,
    pub cube_volume_id: Option<String>,
    pub volume_driver: Option<String>,
    pub lifecycle_state: String,
    pub persistence_status: String,
    pub active_sandbox_id: Option<String>,
    pub active_sandbox_state: Option<String>,
    pub lease_owner: Option<String>,
    #[ts(type = "number")]
    pub lease_epoch: i64,
    #[ts(type = "number | null")]
    pub lease_expires_at_ms: Option<i64>,
    pub dirty_exec_in_flight: bool,
    #[ts(type = "number")]
    pub updated_at_ms: i64,
}

/// Pending volume deletion entry from `workspace_volume_gc_queue`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/admin-contracts/src/generated/")]
pub struct ClusterVolumeGcEntryDto {
    pub tenant_id: String,
    pub project_id: String,
    pub workspace_id: String,
    pub cube_volume_id: String,
    pub reason: String,
    #[ts(type = "number")]
    pub enqueued_at_ms: i64,
    #[ts(type = "number | null")]
    pub last_attempt_ms: Option<i64>,
    pub attempt_count: i32,
    pub last_error: Option<String>,
}

/// Aggregated RFC 0002 workspace and volume GC overview for a cluster.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/admin-contracts/src/generated/")]
pub struct ClusterWorkspacesOverviewDto {
    pub cluster_namespace: String,
    pub cluster_name: String,
    pub project_id: String,
    pub freshness: FreshnessState,
    #[ts(type = "number")]
    pub total_workspaces: u64,
    #[ts(type = "number")]
    pub reconciling_count: u64,
    #[ts(type = "number")]
    pub pending_gc_count: u64,
    pub workspaces: Vec<ClusterWorkspaceSummaryDto>,
    pub volume_gc_queue: Vec<ClusterVolumeGcEntryDto>,
    #[ts(type = "number")]
    pub observed_at_ms: i64,
    pub error_detail: Option<String>,
}

/// Strictly PlatformSuperadmin-only forwarded plugin write request against a target cluster Host.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/admin-contracts/src/generated/")]
pub struct ForwardHostPluginWriteRequest {
    pub method: String,
    pub path: String,
    #[serde(default)]
    #[ts(type = "Record<string, unknown> | null")]
    pub body: Option<serde_json::Value>,
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

/// Strictly PlatformSuperadmin-only forwarded reconciling workspace recovery request.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/admin-contracts/src/generated/")]
pub struct ForwardHostWorkspaceRecoverRequest {
    pub tenant_id: String,
    pub reason: String,
    pub confirm_cube_master_checked: bool,
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

/// Envelope returned when `admin-api` forwards an authenticated write to a target cluster Host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/admin-contracts/src/generated/")]
pub struct HostForwardResponseDto {
    pub target_cluster: String,
    pub forwarded_path: String,
    pub upstream_status: u16,
    #[ts(type = "Record<string, unknown>")]
    pub body: serde_json::Value,
}
