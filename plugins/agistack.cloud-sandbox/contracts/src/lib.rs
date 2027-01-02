//! Public wire DTOs for `agistack.cloud-sandbox`.

pub mod resource;

use serde::{Deserialize, Serialize};
use ts_rs::TS;

fn default_persistence_mode_wire() -> String {
    "ephemeral_local_dev".into()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../src/generated/")]
pub struct SandboxProviderCapabilitiesDto {
    pub hardware_isolated: bool,
    pub supports_pause_resume: bool,
    pub supports_snapshots: bool,
    pub supports_remote_fs: bool,
    pub supports_egress_policy: bool,
    pub supports_persistent_session: bool,
    #[serde(default)]
    pub supports_volumes: bool,
    #[serde(default)]
    pub supports_durable_workspace: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../src/generated/")]
pub struct SandboxProviderSummaryDto {
    pub provider_id: String,
    pub display_name: String,
    pub active: bool,
    pub capabilities: SandboxProviderCapabilitiesDto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../src/generated/")]
pub struct CloudSandboxStatusDto {
    pub active_provider: String,
    pub effective_provider: String,
    pub fallback_provider: Option<String>,
    pub fallback_enabled: bool,
    pub degraded: bool,
    pub fallback_reason: Option<String>,
    pub display_name: String,
    pub lifecycle: String,
    #[serde(default = "default_persistence_mode_wire")]
    pub persistence_mode: String,
    #[serde(default)]
    pub durable_workspace_supported: bool,
    pub idle_timeout_secs: u64,
    pub allow_internet_access: bool,
    pub remote_fs_enabled: bool,
    pub cubesandbox_api_url: String,
    pub cubesandbox_domain: String,
    pub cubesandbox_proxy_node_ip: String,
    pub cubesandbox_proxy_port: u16,
    pub cubesandbox_template_id: String,
    pub cubesandbox_has_api_key: bool,
    pub docker_image: String,
    pub active_sandbox_count: usize,
    pub capabilities: SandboxProviderCapabilitiesDto,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../src/generated/")]
pub struct ConfigureCloudSandboxRequest {
    #[serde(default)]
    pub active_provider: Option<String>,
    #[serde(default)]
    pub fallback_provider: Option<String>,
    #[serde(default)]
    pub fallback_enabled: Option<bool>,
    #[serde(default)]
    pub lifecycle: Option<String>,
    #[serde(default)]
    pub persistence_mode: Option<String>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub idle_timeout_secs: Option<u64>,
    #[serde(default)]
    pub allow_internet_access: Option<bool>,
    #[serde(default)]
    pub cubesandbox_api_url: Option<String>,
    #[serde(default)]
    pub cubesandbox_domain: Option<String>,
    #[serde(default)]
    pub cubesandbox_proxy_node_ip: Option<String>,
    #[serde(default)]
    pub cubesandbox_proxy_port: Option<u16>,
    #[serde(default)]
    pub cubesandbox_template_id: Option<String>,
    #[serde(default)]
    pub cubesandbox_api_key: Option<String>,
    #[serde(default)]
    pub docker_image: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../src/generated/")]
pub struct TestCloudSandboxResponse {
    pub provider_id: String,
    pub draft: bool,
    pub target: String,
    pub healthy: bool,
    pub latency_ms: u64,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../src/generated/")]
pub struct CloudSandboxInstanceDto {
    pub sandbox_id: String,
    pub provider_id: String,
    pub tenant_id: String,
    pub session_id: String,
    pub template_id: String,
    pub state: String,
    pub workdir: String,
    pub created_at_ms: u64,
    pub last_used_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../src/generated/")]
pub struct CloudWorkspaceDto {
    pub workspace_id: String,
    pub tenant_id: String,
    pub project_id: String,
    pub owner_user_id: String,
    pub name: String,
    pub visibility: String,
    pub provider_id: String,
    pub persistence_mode: String,
    pub cube_volume_id: Option<String>,
    pub volume_driver: Option<String>,
    pub mount_path: String,
    pub writeback_mode: String,
    pub active_sandbox_id: Option<String>,
    pub active_sandbox_state: Option<String>,
    pub active_sandbox_backend: Option<String>,
    pub active_pause_snapshot_id: Option<String>,
    pub active_pause_remote_status: Option<String>,
    pub pending_create_intent_id: Option<String>,
    pub lifecycle_state: String,
    pub persistence_status: String,
    #[ts(type = "number | null")]
    pub quota_max_bytes: Option<i64>,
    pub gc_pending: bool,
    #[ts(type = "number")]
    pub created_at_ms: i64,
    #[ts(type = "number")]
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../src/generated/")]
pub struct CloudWorkspaceListResponse {
    pub coordinated: bool,
    pub workspaces: Vec<CloudWorkspaceDto>,
}

/// VM snapshot metadata strictly separated from external persistent volumes
/// (`covers_external_volume` is always `false`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../src/generated/")]
pub struct CloudWorkspaceVmSnapshotDto {
    pub vm_snapshot_id: String,
    pub workspace_id: String,
    pub mode: String,
    pub backend: Option<String>,
    pub remote_status: String,
    pub attached_volume_ids: Vec<String>,
    pub covers_external_volume: bool,
    pub cross_node_ready: bool,
    #[ts(type = "number | null")]
    pub expires_at_ms: Option<i64>,
    pub created_by_user_id: Option<String>,
    #[ts(type = "number")]
    pub created_at_ms: i64,
}

/// Logical external volume version (`git_commit`, `storage_native_clone`, `backup_checkpoint`)
/// strictly decoupled from VM snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../src/generated/")]
pub struct CloudWorkspaceVolumeVersionDto {
    pub version_id: String,
    pub workspace_id: String,
    pub version_kind: String,
    pub ref_value: String,
    pub verified_durable: bool,
    #[ts(type = "unknown | null")]
    pub summary: Option<serde_json::Value>,
    pub created_by_user_id: Option<String>,
    #[ts(type = "number")]
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../src/generated/")]
pub struct CloudWorkspaceDetailDto {
    pub workspace: CloudWorkspaceDto,
    pub vm_snapshots: Vec<CloudWorkspaceVmSnapshotDto>,
    pub volume_versions: Vec<CloudWorkspaceVolumeVersionDto>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../src/generated/")]
pub struct CreateWorkspaceVmSnapshotRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub ttl_seconds: Option<u64>,
    #[serde(default)]
    pub mode: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../src/generated/")]
pub struct RecordWorkspaceVolumeVersionRequest {
    #[serde(default)]
    pub version_id: Option<String>,
    pub version_kind: String,
    pub ref_value: String,
    #[serde(default)]
    pub verified_durable: bool,
    #[serde(default)]
    #[ts(type = "unknown | null")]
    pub summary: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../src/generated/")]
pub struct RecoverWorkspaceRequest {
    pub reason: String,
    #[serde(default)]
    pub confirm_cube_master_checked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub tenant_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../src/generated/")]
pub struct DeleteWorkspaceResponse {
    pub ok: bool,
    pub workspace_id: String,
    pub lifecycle_state: String,
    pub gc_pending: bool,
    pub destroyed_sandbox_ids: Vec<String>,
    pub message: String,
}
