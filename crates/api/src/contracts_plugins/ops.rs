//! Operational diagnostics, exemptions, logs, and pending restart plugin DTOs.

use agistack_plugins::{
    CompatibilityExemption, IndexHealthCheck, PendingRestartItem, PluginDiagnosticsReport,
    PluginLogEntry,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct CompatibilityExemptionDto {
    pub plugin_id: String,
    pub allowed_version: String,
    pub host_api_version: String,
    pub reason: String,
    #[ts(type = "number")]
    pub granted_at_ms: i64,
}

impl From<CompatibilityExemption> for CompatibilityExemptionDto {
    fn from(e: CompatibilityExemption) -> Self {
        Self {
            plugin_id: e.plugin_id,
            allowed_version: e.allowed_version,
            host_api_version: e.host_api_version,
            reason: e.reason,
            granted_at_ms: e.granted_at_ms,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct SetExemptionRequest {
    pub plugin_id: String,
    pub allowed_version: String,
    pub accept_risk: bool,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct PluginLogEntryDto {
    #[ts(type = "number")]
    pub timestamp_ms: i64,
    pub level: String,
    pub category: String,
    pub plugin_id: Option<String>,
    pub task_id: Option<String>,
    pub message: String,
    #[ts(type = "Record<string, unknown>")]
    pub details: Value,
}

impl From<PluginLogEntry> for PluginLogEntryDto {
    fn from(e: PluginLogEntry) -> Self {
        Self {
            timestamp_ms: e.timestamp_ms,
            level: e.level,
            category: e.category,
            plugin_id: e.plugin_id,
            task_id: e.task_id,
            message: e.message,
            details: e.details,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct PendingRestartItemDto {
    pub plugin_id: String,
    pub reason: String,
    pub needs_restart: bool,
    pub needs_reload: bool,
    #[ts(type = "number")]
    pub recorded_at_ms: i64,
}

impl From<PendingRestartItem> for PendingRestartItemDto {
    fn from(p: PendingRestartItem) -> Self {
        Self {
            plugin_id: p.plugin_id,
            reason: p.reason,
            needs_restart: p.needs_restart,
            needs_reload: p.needs_reload,
            recorded_at_ms: p.recorded_at_ms,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct IndexHealthCheckDto {
    pub id: String,
    pub name: String,
    pub url: String,
    pub enabled: bool,
    pub ok: bool,
    pub message: String,
}

impl From<IndexHealthCheck> for IndexHealthCheckDto {
    fn from(h: IndexHealthCheck) -> Self {
        Self {
            id: h.id,
            name: h.name,
            url: h.url,
            enabled: h.enabled,
            ok: h.ok,
            message: h.message,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct PluginDiagnosticsDto {
    pub host_api_version: String,
    pub platform: String,
    pub profile: String,
    pub profile_dir: String,
    pub profile_dir_writable: bool,
    pub wasm_ptc_ready: bool,
    pub active_fibers_count: usize,
    pub active_capabilities_count: usize,
    pub installed_packages_count: usize,
    pub enabled_indexes_count: usize,
    pub pending_restarts: Vec<PendingRestartItemDto>,
    pub index_checks: Vec<IndexHealthCheckDto>,
}

impl From<PluginDiagnosticsReport> for PluginDiagnosticsDto {
    fn from(r: PluginDiagnosticsReport) -> Self {
        Self {
            host_api_version: r.host_api_version,
            platform: r.platform,
            profile: r.profile,
            profile_dir: r.profile_dir,
            profile_dir_writable: r.profile_dir_writable,
            wasm_ptc_ready: r.wasm_ptc_ready,
            active_fibers_count: r.active_fibers_count,
            active_capabilities_count: r.active_capabilities_count,
            installed_packages_count: r.installed_packages_count,
            enabled_indexes_count: r.enabled_indexes_count,
            pending_restarts: r.pending_restarts.into_iter().map(Into::into).collect(),
            index_checks: r.index_checks.into_iter().map(Into::into).collect(),
        }
    }
}
