//! Decoupled cluster persistence, immutable artifact blob store, and hint-only sync broker
//! contracts for multi-replica Cloud plugin persistence and convergence (RFC 0001 Phases 2–3).
//!
//! `agistack-plugins` strictly depends on these trait abstractions rather than PostgreSQL or S3
//! crates directly; `apps/host` wires concrete PG/S3 implementations in Cloud mode while Desktop,
//! Headless, ACP, and single-node loopback SQLite run with no cluster backend attached.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Canonical error code returned when runtime plugin mutations are rejected in declarative-only mode.
pub const ERR_DECLARATIVE_ONLY: &str = "PLUGIN_MANAGEMENT_DECLARATIVE_ONLY";
/// Canonical error code returned when a plugin already has an active pending/running cluster task.
pub const ERR_ACTIVE_TASK_CONFLICT: &str = "plugin_manager/active_task_conflict";
/// Canonical error code returned on data-plane routes when a replica is still converging.
pub const ERR_PLUGIN_SYNCING: &str = "PLUGIN_SYNCING";
/// Canonical optimistic CAS conflict code matching `profile.patch.yaml`.
pub const ERR_REVISION_CONFLICT: &str = "plugin_manager/revision_conflict";

/// Maximum signed `.agipkg` archive size (`64 MiB`).
pub const MAX_CLUSTER_ARCHIVE_BYTES: usize = 64 * 1024 * 1024;

/// Runtime plugin management policy (`AGISTACK_PLUGIN_MANAGEMENT_MODE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginManagementMode {
    /// Superadmins may install, update, toggle, configure, and uninstall plugins at runtime.
    #[default]
    Dynamic,
    /// Runtime plugin mutations fail closed (`403 PLUGIN_MANAGEMENT_DECLARATIVE_ONLY`);
    /// replicas reconcile strictly from declarative/database desired state.
    DeclarativeOnly,
}

impl PluginManagementMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dynamic => "dynamic",
            Self::DeclarativeOnly => "declarative_only",
        }
    }

    pub fn parse_env_value(raw: Option<&str>) -> Result<Self, String> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None => Ok(Self::Dynamic),
            Some(v) if v.eq_ignore_ascii_case("dynamic") => Ok(Self::Dynamic),
            Some(v)
                if v.eq_ignore_ascii_case("declarative_only")
                    || v.eq_ignore_ascii_case("declarative-only") =>
            {
                Ok(Self::DeclarativeOnly)
            }
            Some(other) => Err(format!(
                "invalid AGISTACK_PLUGIN_MANAGEMENT_MODE '{other}': expected 'dynamic' or 'declarative_only'"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClusterArtifactGcState {
    Staging,
    Active,
    Deleting,
    Deleted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClusterBootstrapStatus {
    Pending,
    Running,
    Completed,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClusterRowSource {
    Installed,
    Native,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClusterTaskOperation {
    Install,
    Update,
    Rollback,
    Uninstall,
    Bootstrap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClusterTaskStatus {
    Pending,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClusterSyncPhase {
    Bootstrapping,
    Synced,
    Syncing,
    Degraded,
    Draining,
}

impl ClusterSyncPhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bootstrapping => "bootstrapping",
            Self::Synced => "synced",
            Self::Syncing => "syncing",
            Self::Degraded => "degraded",
            Self::Draining => "draining",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClusterSyncStatus {
    Synced,
    Syncing,
    PartiallyReady,
    Degraded,
    Unknown,
}

impl ClusterSyncStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Synced => "synced",
            Self::Syncing => "syncing",
            Self::PartiallyReady => "partially_ready",
            Self::Degraded => "degraded",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClusterSyncHintKind {
    DesiredRevision,
    TrustPublishers,
    NetworkPolicy,
    TaskUpdated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterSyncHintEnvelope {
    pub origin_replica_id: String,
    pub project_id: String,
    pub profile_name: String,
    pub desired_revision: i64,
    pub trust_generation: i64,
    pub kind: ClusterSyncHintKind,
}

/// Event yielded by a subscribed [`SyncHintStream`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncBrokerEvent {
    Hint(ClusterSyncHintEnvelope),
    /// The underlying listener dropped or errored; caller must drop stream, backoff,
    /// reconnect, and run an unconditional full reconcile from authoritative state.
    Disconnected(String),
}

#[async_trait]
pub trait SyncHintStream: Send {
    async fn next_event(&mut self) -> SyncBrokerEvent;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterArtifactRecord {
    pub project_id: String,
    pub archive_sha256: String,
    pub storage_generation: i64,
    pub gc_state: ClusterArtifactGcState,
    pub dir_sha256: String,
    pub plugin_id: String,
    pub version: String,
    pub schema_version: String,
    pub runtime_kind: String,
    pub parallel: bool,
    pub signer_key_id: Option<String>,
    pub package_trust_json: Value,
    pub manifest_json: Value,
    pub s3_object_key: String,
    pub archive_bytes: i64,
    pub created_at_ms: i64,
    pub gc_after_ms: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct ClusterReserveArtifactInput {
    pub archive_sha256: String,
    pub dir_sha256: String,
    pub plugin_id: String,
    pub version: String,
    pub schema_version: String,
    pub runtime_kind: String,
    pub parallel: bool,
    pub signer_key_id: Option<String>,
    pub package_trust_json: Value,
    pub manifest_json: Value,
    pub archive_bytes: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClusterReserveArtifactOutcome {
    AlreadyActive(ClusterArtifactRecord),
    MustUpload {
        record: ClusterArtifactRecord,
        reallocated_from_tombstone: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterHeadRecord {
    pub project_id: String,
    pub profile_name: String,
    pub desired_revision: i64,
    pub patch_schema_version: i32,
    pub bundles_json: Value,
    pub cascade_disabled_json: Value,
    pub bootstrap_status: ClusterBootstrapStatus,
    pub bootstrap_meta_json: Value,
    pub trust_generation: i64,
    pub updated_at_ms: i64,
    pub updated_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterDesiredPackageRecord {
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
pub struct ClusterDesiredRowRecord {
    pub row_id: String,
    pub plugin_id: String,
    pub instance_key: Option<String>,
    pub source: ClusterRowSource,
    pub enabled: bool,
    pub config_json: Value,
    pub config_revision: i64,
    pub granted_permissions_json: Option<Value>,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterTrustedPublisherRecord {
    pub key_id: String,
    pub public_key_ed25519: String,
    pub label: String,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterMarketIndexRecord {
    pub index_id: String,
    pub kind: String,
    pub url: String,
    pub public_key: Option<String>,
    pub enabled: bool,
    pub priority: i32,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterCompatExemptionRecord {
    pub plugin_id: String,
    pub allowed_version: String,
    pub host_api_version: String,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterDesiredSnapshot {
    pub head: ClusterHeadRecord,
    pub packages: Vec<ClusterDesiredPackageRecord>,
    pub rows: Vec<ClusterDesiredRowRecord>,
    pub trusted_publishers: Vec<ClusterTrustedPublisherRecord>,
    pub market_indexes: Vec<ClusterMarketIndexRecord>,
    pub compat_exemptions: Vec<ClusterCompatExemptionRecord>,
}

#[derive(Debug, Clone, Default)]
pub struct ClusterDesiredMutation {
    pub expected_desired_revision: i64,
    pub updated_by: Option<String>,
    pub artifact_gc_grace_ms: Option<i64>,
    pub bundles_json: Option<Value>,
    pub cascade_disabled_json: Option<Value>,
    pub bootstrap_status: Option<ClusterBootstrapStatus>,
    pub bootstrap_meta_json: Option<Value>,
    pub activate_artifacts: Vec<(String, i64)>,
    pub upsert_packages: Vec<ClusterDesiredPackageRecord>,
    pub delete_packages: Vec<String>,
    /// Bootstrap and batch "install missing" cannot reclaim a retained namespace.
    pub prevent_retained_reclaim: bool,
    /// Set only for an uninstall. The CAS transaction revokes profile-scoped
    /// config secrets and retires the shared namespace when its last owner leaves.
    pub retire_scoped_keys: Option<Vec<String>>,
    pub upsert_rows: Vec<ClusterDesiredRowRecord>,
    pub delete_rows: Vec<String>,
    pub upsert_publishers: Vec<ClusterTrustedPublisherRecord>,
    pub delete_publishers: Vec<String>,
    pub upsert_market_indexes: Vec<ClusterMarketIndexRecord>,
    pub delete_market_indexes: Vec<String>,
    pub upsert_compat_exemptions: Vec<ClusterCompatExemptionRecord>,
    pub delete_compat_exemptions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClusterCommitOutcome {
    Committed(ClusterHeadRecord),
    RevisionConflict {
        current_revision: i64,
    },
    ArtifactGenerationPreempted {
        archive_sha256: String,
        expected_generation: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterTaskRecord {
    pub task_id: String,
    pub project_id: String,
    pub profile_name: String,
    pub batch_id: Option<String>,
    pub plugin_id: String,
    pub operation: ClusterTaskOperation,
    pub idempotency_key: Option<String>,
    pub expected_patch_revision: Option<i64>,
    pub request_json: Value,
    pub status: ClusterTaskStatus,
    pub claimed_by_replica: Option<String>,
    pub lease_epoch: i64,
    pub lease_expires_at_ms: Option<i64>,
    pub attempt_count: i32,
    pub target_desired_revision: Option<i64>,
    pub result_json: Option<Value>,
    pub error_message: Option<String>,
    pub log_lines_json: Value,
    pub created_at_ms: i64,
    pub started_at_ms: Option<i64>,
    pub finished_at_ms: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct ClusterEnqueueTaskInput {
    pub task_id: String,
    pub batch_id: Option<String>,
    pub plugin_id: String,
    pub operation: ClusterTaskOperation,
    pub idempotency_key: Option<String>,
    pub expected_patch_revision: Option<i64>,
    pub request_json: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClusterEnqueueTaskOutcome {
    Enqueued(ClusterTaskRecord),
    Deduplicated(ClusterTaskRecord),
    ActivePluginConflict,
}

#[derive(Debug, Clone)]
pub struct ClusterFinishTaskInput {
    pub task_id: String,
    pub replica_id: String,
    pub expected_epoch: i64,
    pub final_status: ClusterTaskStatus,
    pub target_desired_revision: Option<i64>,
    pub result_json: Option<Value>,
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterHubLogRecord {
    pub seq: i64,
    pub project_id: String,
    pub profile_name: String,
    pub replica_id: String,
    pub plugin_id: Option<String>,
    pub action: String,
    pub level: String,
    pub message: String,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone)]
pub struct ClusterNewHubLog {
    pub replica_id: String,
    pub plugin_id: Option<String>,
    pub action: String,
    pub level: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterReplicaStateRecord {
    pub project_id: String,
    pub profile_name: String,
    pub replica_id: String,
    pub boot_id: String,
    pub host_version: String,
    pub applied_revision: i64,
    pub applied_trust_generation: i64,
    pub sync_phase: ClusterSyncPhase,
    pub plugins_json: Value,
    pub last_error: Option<String>,
    pub last_sync_ms: i64,
    pub heartbeat_at_ms: i64,
    pub lease_expires_at_ms: i64,
}

#[derive(Debug, Clone)]
pub struct ClusterUpsertReplicaStateInput {
    pub replica_id: String,
    pub boot_id: String,
    pub host_version: String,
    pub applied_revision: i64,
    pub applied_trust_generation: i64,
    pub sync_phase: ClusterSyncPhase,
    pub plugins_json: Value,
    pub last_error: Option<String>,
    pub last_sync_ms: i64,
    pub lease_ttl_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterSyncSummary {
    pub desired_revision: i64,
    pub active_replicas: usize,
    pub synced_replicas: usize,
    pub syncing_replicas: usize,
    pub degraded_replicas: usize,
    pub status: ClusterSyncStatus,
    pub replicas: Vec<ClusterReplicaStateRecord>,
}

#[derive(Debug, Clone, Copy)]
pub struct ClusterStageGcOptions {
    pub staging_orphan_grace_ms: i64,
    pub limit: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterS3GcQueueEntry {
    pub project_id: String,
    pub archive_sha256: String,
    pub storage_generation: i64,
    pub s3_object_key: String,
    pub enqueued_at_ms: i64,
    pub last_attempt_ms: Option<i64>,
    pub attempt_count: i32,
    pub lease_owner: Option<String>,
    pub lease_expires_at_ms: Option<i64>,
}

/// Authoritative cluster metadata & FIFO queue contract (backed by PostgreSQL in Cloud mode).
#[async_trait]
pub trait PluginClusterStateStore: Send + Sync {
    /// A shared storage backend must revoke credentials and retire the
    /// namespace inside the same transaction as the desired-state CAS.
    fn atomic_retirement(&self) -> bool {
        false
    }

    async fn list_retired_data(&self) -> Result<Vec<crate::PluginRetirementView>, String> {
        Err("plugin_manager/shared_storage_retirement_requires_coordination".into())
    }

    async fn delete_retired_data(
        &self,
        _id: &str,
        _generation: &str,
        _tenants: u64,
        _keys: u64,
    ) -> Result<bool, String> {
        Err("plugin_manager/shared_storage_retirement_requires_coordination".into())
    }

    async fn server_now_ms(&self) -> Result<i64, String>;
    async fn ensure_head(&self) -> Result<ClusterHeadRecord, String>;
    async fn get_head(&self) -> Result<Option<ClusterHeadRecord>, String>;
    async fn get_desired_snapshot(&self) -> Result<Option<ClusterDesiredSnapshot>, String>;
    async fn commit_desired_mutation(
        &self,
        mutation: &ClusterDesiredMutation,
    ) -> Result<ClusterCommitOutcome, String>;
    async fn reserve_artifact_generation(
        &self,
        input: &ClusterReserveArtifactInput,
    ) -> Result<ClusterReserveArtifactOutcome, String>;
    async fn get_artifact(
        &self,
        archive_sha256: &str,
    ) -> Result<Option<ClusterArtifactRecord>, String>;
    async fn enqueue_task(
        &self,
        input: &ClusterEnqueueTaskInput,
    ) -> Result<ClusterEnqueueTaskOutcome, String>;
    async fn claim_next_task(
        &self,
        replica_id: &str,
        lease_ttl_ms: i64,
        max_attempts: i32,
    ) -> Result<Option<ClusterTaskRecord>, String>;
    async fn renew_task_lease(
        &self,
        task_id: &str,
        replica_id: &str,
        expected_epoch: i64,
        lease_ttl_ms: i64,
    ) -> Result<bool, String>;
    async fn append_task_log(
        &self,
        task_id: &str,
        replica_id: &str,
        expected_epoch: i64,
        line: &str,
    ) -> Result<bool, String>;
    async fn finish_task(
        &self,
        input: &ClusterFinishTaskInput,
    ) -> Result<Option<ClusterTaskRecord>, String>;
    async fn cancel_task(
        &self,
        task_id: &str,
        reason: &str,
    ) -> Result<Option<ClusterTaskRecord>, String>;
    async fn fail_exhausted_expired_tasks(
        &self,
        max_attempts: i32,
        reason: &str,
    ) -> Result<u64, String>;
    async fn get_task(&self, task_id: &str) -> Result<Option<ClusterTaskRecord>, String>;
    async fn list_tasks(&self, limit: i64) -> Result<Vec<ClusterTaskRecord>, String>;
    async fn append_hub_log(&self, entry: &ClusterNewHubLog)
        -> Result<ClusterHubLogRecord, String>;
    async fn list_hub_logs(&self, limit: i64) -> Result<Vec<ClusterHubLogRecord>, String>;
    async fn upsert_replica_state(
        &self,
        input: &ClusterUpsertReplicaStateInput,
    ) -> Result<ClusterReplicaStateRecord, String>;
    async fn mark_replica_draining(&self, replica_id: &str, boot_id: &str) -> Result<bool, String>;
    async fn list_live_replicas(&self) -> Result<Vec<ClusterReplicaStateRecord>, String>;
    async fn aggregate_cluster_sync(&self) -> Result<ClusterSyncSummary, String>;
    async fn stage_unreferenced_for_gc(
        &self,
        opts: ClusterStageGcOptions,
    ) -> Result<Vec<ClusterS3GcQueueEntry>, String>;
    async fn claim_gc_queue_batch(
        &self,
        worker_id: &str,
        lease_ttl_ms: i64,
        limit: i64,
    ) -> Result<Vec<ClusterS3GcQueueEntry>, String>;
    async fn release_gc_lease(
        &self,
        archive_sha256: &str,
        storage_generation: i64,
        worker_id: &str,
    ) -> Result<bool, String>;
    async fn confirm_s3_deleted(
        &self,
        archive_sha256: &str,
        storage_generation: i64,
    ) -> Result<bool, String>;
    async fn count_other_profile_references(&self, plugin_id: &str) -> Result<i64, String>;
    async fn set_bootstrap_status(
        &self,
        status: ClusterBootstrapStatus,
        meta_json: Value,
    ) -> Result<Option<ClusterHeadRecord>, String>;
}

/// Content-addressed immutable `.agipkg` blob transport (backed by S3 in Cloud mode).
/// Treated strictly as untrusted transport: every consuming replica locally re-verifies bytes.
#[async_trait]
pub trait PluginArtifactBlobStore: Send + Sync {
    async fn put_once_expected(
        &self,
        archive_sha256: &str,
        storage_generation: i64,
        bytes: Vec<u8>,
    ) -> Result<(), String>;
    async fn get_verified(
        &self,
        archive_sha256: &str,
        storage_generation: i64,
    ) -> Result<Vec<u8>, String>;
    async fn delete_unreferenced(
        &self,
        archive_sha256: &str,
        storage_generation: i64,
    ) -> Result<(), String>;
}

/// Hint-only pub/sub broker (`NOTIFY`/`LISTEN` in Cloud mode).
#[async_trait]
pub trait PluginSyncHintBroker: Send + Sync {
    async fn notify(
        &self,
        project_id: &str,
        profile_name: &str,
        desired_revision: i64,
        trust_generation: i64,
        kind: ClusterSyncHintKind,
    ) -> Result<(), String>;
    async fn subscribe(&self) -> Result<Box<dyn SyncHintStream>, String>;
}

/// Optional callback fired when a `NetworkPolicy` sync hint arrives or after listener reconnect.
pub type NetworkPolicyHintCallback = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

/// Tuning parameters for Cloud cluster sync, heartbeat, task worker, catch-up, and S3 GC.
#[derive(Debug, Clone)]
pub struct ClusterSyncConfig {
    pub periodic_reconcile_interval: Duration,
    pub periodic_jitter_fraction: f64,
    pub heartbeat_interval: Duration,
    pub heartbeat_lease_ttl_ms: i64,
    pub task_poll_interval: Duration,
    pub task_lease_ttl_ms: i64,
    pub task_lease_renew_interval: Duration,
    pub task_max_attempts: i32,
    pub reconnect_base_delay: Duration,
    pub reconnect_max_delay: Duration,
    pub gc_interval: Duration,
    pub gc_lease_ttl_ms: i64,
    pub staging_orphan_grace_ms: i64,
    pub artifact_gc_grace_ms: Option<i64>,
    pub data_plane_catchup_timeout: Duration,
}

impl Default for ClusterSyncConfig {
    fn default() -> Self {
        Self {
            periodic_reconcile_interval: Duration::from_secs(15),
            periodic_jitter_fraction: 0.20,
            heartbeat_interval: Duration::from_secs(10),
            heartbeat_lease_ttl_ms: 30_000,
            task_poll_interval: Duration::from_secs(2),
            task_lease_ttl_ms: 30_000,
            task_lease_renew_interval: Duration::from_secs(10),
            task_max_attempts: 2,
            reconnect_base_delay: Duration::from_secs(1),
            reconnect_max_delay: Duration::from_secs(30),
            gc_interval: Duration::from_secs(60),
            gc_lease_ttl_ms: 120_000,
            staging_orphan_grace_ms: 30 * 60 * 1_000,
            artifact_gc_grace_ms: None,
            data_plane_catchup_timeout: Duration::from_secs(3),
        }
    }
}

/// Complete Cloud cluster backend bundle attached to a [`crate::PluginManager`].
#[derive(Clone)]
pub struct ClusterPluginBackend {
    pub state: Arc<dyn PluginClusterStateStore>,
    pub blobs: Arc<dyn PluginArtifactBlobStore>,
    pub broker: Arc<dyn PluginSyncHintBroker>,
    pub project_id: String,
    pub replica_id: String,
    pub boot_id: String,
    pub s3_key_prefix: Option<String>,
    pub config: ClusterSyncConfig,
    pub on_network_policy_hint: Option<NetworkPolicyHintCallback>,
}

/// Live replica readiness & lag readout consumed by `/ready` and Prometheus metrics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterReplicaReadiness {
    pub boot_synced: bool,
    pub boot_desired_revision: i64,
    pub applied_revision: i64,
    pub desired_revision: i64,
    pub applied_trust_generation: i64,
    pub phase: ClusterSyncPhase,
    pub degraded: bool,
    pub last_error: Option<String>,
    pub last_sync_ms: i64,
    pub catchup_total: u64,
}

impl ClusterReplicaReadiness {
    pub fn initial(boot_desired_revision: i64) -> Self {
        Self {
            boot_synced: false,
            boot_desired_revision,
            applied_revision: 0,
            desired_revision: boot_desired_revision,
            applied_trust_generation: 0,
            phase: ClusterSyncPhase::Bootstrapping,
            degraded: false,
            last_error: None,
            last_sync_ms: 0,
            catchup_total: 0,
        }
    }

    pub fn is_ready(&self) -> bool {
        self.boot_synced && self.phase != ClusterSyncPhase::Bootstrapping
    }

    pub fn lag_revisions(&self) -> i64 {
        self.desired_revision
            .saturating_sub(self.applied_revision)
            .max(0)
    }
}
