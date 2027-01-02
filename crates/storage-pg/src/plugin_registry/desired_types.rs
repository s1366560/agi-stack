//! Data structures and row mappers for authoritative desired cluster state
//! (`plugin_cluster_head`, `plugin_desired_packages`, `plugin_desired_rows`,
//! `plugin_trusted_publishers`, `plugin_market_indexes`, `plugin_compat_exemptions`).

use agistack_core::ports::CoreResult;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{postgres::PgRow, Row};

use super::{PluginBootstrapStatus, PluginRowSource};

/// Default grace period (`24h`) stamped onto `plugin_artifacts.gc_after_ms` when an active
/// artifact loses its last desired-package reference in a project.
pub const DEFAULT_ARTIFACT_GC_GRACE_MS: i64 = 24 * 60 * 60 * 1_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginClusterHeadRecord {
    pub project_id: String,
    pub profile_name: String,
    pub desired_revision: i64,
    pub patch_schema_version: i32,
    pub bundles_json: Value,
    pub cascade_disabled_json: Value,
    pub bootstrap_status: PluginBootstrapStatus,
    pub bootstrap_meta_json: Value,
    pub trust_generation: i64,
    pub updated_at_ms: i64,
    pub updated_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginDesiredPackageRecord {
    pub plugin_id: String,
    pub installation_id: String,
    pub parallel_revision: i64,
    pub current_archive_sha256: String,
    pub current_dir_sha256: String,
    pub current_version: String,
    pub previous_archive_sha256: Option<String>,
    pub previous_dir_sha256: Option<String>,
    pub previous_version: Option<String>,
    pub source: String,
    pub unavailable_optional_json: Value,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginDesiredRowRecord {
    pub row_id: String,
    pub plugin_id: String,
    pub instance_key: Option<String>,
    pub source: PluginRowSource,
    pub enabled: bool,
    pub config_json: Value,
    pub config_revision: i64,
    pub granted_permissions_json: Option<Value>,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginTrustedPublisherRecord {
    pub key_id: String,
    pub public_key_ed25519: String,
    pub label: String,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginMarketIndexRecord {
    pub index_id: String,
    pub kind: String,
    pub url: String,
    pub public_key: Option<String>,
    pub enabled: bool,
    pub priority: i32,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCompatExemptionRecord {
    pub plugin_id: String,
    pub allowed_version: String,
    pub host_api_version: String,
    pub created_at_ms: i64,
}

/// Complete consistent desired-state snapshot for `(project_id, profile_name)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginDesiredSnapshot {
    pub head: PluginClusterHeadRecord,
    pub packages: Vec<PluginDesiredPackageRecord>,
    pub rows: Vec<PluginDesiredRowRecord>,
    pub trusted_publishers: Vec<PluginTrustedPublisherRecord>,
    pub market_indexes: Vec<PluginMarketIndexRecord>,
    pub compat_exemptions: Vec<PluginCompatExemptionRecord>,
}

/// Atomic CAS mutation batch applied under `plugin_cluster_head FOR UPDATE`.
#[derive(Debug, Clone, Default)]
pub struct DesiredStateMutation {
    pub expected_desired_revision: i64,
    pub now_ms: i64,
    pub updated_by: Option<String>,
    /// Optional grace window (`ms`) stamped onto artifacts newly unreferenced by this commit.
    /// Defaults to [`DEFAULT_ARTIFACT_GC_GRACE_MS`] (`24h`) when `None`.
    pub artifact_gc_grace_ms: Option<i64>,
    pub bundles_json: Option<Value>,
    pub cascade_disabled_json: Option<Value>,
    pub bootstrap_status: Option<PluginBootstrapStatus>,
    pub bootstrap_meta_json: Option<Value>,
    /// `(archive_sha256, expected_storage_generation)` pairs activated atomically in the
    /// same transaction before inserting/updating `plugin_desired_packages`.
    pub activate_artifacts: Vec<(String, i64)>,
    pub upsert_packages: Vec<PluginDesiredPackageRecord>,
    pub delete_packages: Vec<String>,
    /// Bootstrap and batch "install missing" cannot reclaim a retained namespace.
    pub prevent_retained_reclaim: bool,
    /// Set only for an uninstall. The CAS transaction revokes profile-scoped
    /// config secrets and retires the shared namespace when its last owner leaves.
    pub retire_scoped_keys: Option<Vec<String>>,
    pub upsert_rows: Vec<PluginDesiredRowRecord>,
    pub delete_rows: Vec<String>,
    pub upsert_publishers: Vec<PluginTrustedPublisherRecord>,
    pub delete_publishers: Vec<String>,
    pub upsert_market_indexes: Vec<PluginMarketIndexRecord>,
    pub delete_market_indexes: Vec<String>,
    pub upsert_compat_exemptions: Vec<PluginCompatExemptionRecord>,
    pub delete_compat_exemptions: Vec<String>,
}

/// Outcome of an optimistic CAS desired-state commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitDesiredOutcome {
    Committed(PluginClusterHeadRecord),
    RevisionConflict {
        current_revision: i64,
    },
    ArtifactGenerationPreempted {
        archive_sha256: String,
        expected_generation: i64,
    },
}

pub(super) fn map_head_row(row: &PgRow) -> CoreResult<PluginClusterHeadRecord> {
    let status_raw: String = row.get("bootstrap_status");
    Ok(PluginClusterHeadRecord {
        project_id: row.get("project_id"),
        profile_name: row.get("profile_name"),
        desired_revision: row.get("desired_revision"),
        patch_schema_version: row.get("patch_schema_version"),
        bundles_json: row.get("bundles_json"),
        cascade_disabled_json: row.get("cascade_disabled_json"),
        bootstrap_status: PluginBootstrapStatus::parse(&status_raw)?,
        bootstrap_meta_json: row.get("bootstrap_meta_json"),
        trust_generation: row.get("trust_generation"),
        updated_at_ms: row.get("updated_at_ms"),
        updated_by: row.get("updated_by"),
    })
}

pub(super) fn map_package_row(row: &PgRow) -> PluginDesiredPackageRecord {
    PluginDesiredPackageRecord {
        plugin_id: row.get("plugin_id"),
        installation_id: row.get("installation_id"),
        parallel_revision: row.get("parallel_revision"),
        current_archive_sha256: row.get("current_archive_sha256"),
        current_dir_sha256: row.get("current_dir_sha256"),
        current_version: row.get("current_version"),
        previous_archive_sha256: row.get("previous_archive_sha256"),
        previous_dir_sha256: row.get("previous_dir_sha256"),
        previous_version: row.get("previous_version"),
        source: row.get("source"),
        unavailable_optional_json: row.get("unavailable_optional_json"),
        updated_at_ms: row.get("updated_at_ms"),
    }
}

pub(super) fn map_desired_row(row: &PgRow) -> CoreResult<PluginDesiredRowRecord> {
    let src_raw: String = row.get("source");
    Ok(PluginDesiredRowRecord {
        row_id: row.get("row_id"),
        plugin_id: row.get("plugin_id"),
        instance_key: row.get("instance_key"),
        source: PluginRowSource::parse(&src_raw)?,
        enabled: row.get("enabled"),
        config_json: row.get("config_json"),
        config_revision: row.get("config_revision"),
        granted_permissions_json: row.get("granted_permissions_json"),
        updated_at_ms: row.get("updated_at_ms"),
    })
}
