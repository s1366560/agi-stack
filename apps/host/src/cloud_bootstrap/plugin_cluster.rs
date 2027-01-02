//! Cloud multi-replica plugin persistence & sync wiring for `agistack-host`
//! (RFC 0001 Phases 2–3): bridges `PgPluginRegistryStore`, `S3PluginArtifactStore`,
//! and `PgPluginSyncBroker` into `agistack-plugins::ClusterPluginBackend` and manages
//! profile-aware plugin startup (`start_cluster_workers` vs. local single-node boot).

#[path = "plugin_cluster_convert.rs"]
mod convert;

#[cfg(test)]
#[path = "plugin_cluster_tests.rs"]
mod tests;

use std::sync::Arc;
use std::time::Duration;

use agistack_api::HostNetworkPolicyManager;
use agistack_harness::RuntimeProfileConfig;
use agistack_plugins::cluster_backend::{
    ClusterArtifactRecord, ClusterCommitOutcome, ClusterDesiredMutation, ClusterDesiredSnapshot,
    ClusterEnqueueTaskInput, ClusterEnqueueTaskOutcome, ClusterFinishTaskInput, ClusterHeadRecord,
    ClusterHubLogRecord, ClusterNewHubLog, ClusterPluginBackend, ClusterReplicaStateRecord,
    ClusterReserveArtifactInput, ClusterReserveArtifactOutcome, ClusterS3GcQueueEntry,
    ClusterStageGcOptions, ClusterSyncConfig, ClusterSyncHintKind, ClusterSyncSummary,
    ClusterTaskRecord, ClusterUpsertReplicaStateInput, NetworkPolicyHintCallback,
    PluginArtifactBlobStore, PluginClusterStateStore, PluginManagementMode, PluginSyncHintBroker,
    SyncBrokerEvent, SyncHintStream,
};
use agistack_plugins::{ClusterWorkerHandles, PluginManager};
use agistack_storage_pg::{
    PgPluginRegistryStore, PgPluginSyncBroker, PgPluginSyncListener, PgStore,
};
use agistack_storage_s3::S3PluginArtifactStore;
use async_trait::async_trait;

use crate::cli::{HostCli, HostProfile};

use convert::{
    from_pg_artifact, from_pg_commit_outcome, from_pg_enqueue_outcome, from_pg_gc_entry,
    from_pg_head, from_pg_hint, from_pg_hub_log, from_pg_replica, from_pg_reserve_outcome,
    from_pg_snapshot, from_pg_sync_summary, from_pg_task, to_pg_enqueue, to_pg_finish,
    to_pg_hint_kind, to_pg_mutation, to_pg_new_hub_log, to_pg_reserve_input, to_pg_stage_gc,
    to_pg_upsert_replica,
};

/// Bridges PostgreSQL [`PgPluginRegistryStore`] into [`PluginClusterStateStore`].
#[derive(Clone)]
pub struct PgPluginClusterStateAdapter {
    store: PgPluginRegistryStore,
}

impl PgPluginClusterStateAdapter {
    pub fn new(store: PgPluginRegistryStore) -> Self {
        Self { store }
    }
}

#[async_trait]
impl PluginClusterStateStore for PgPluginClusterStateAdapter {
    fn atomic_retirement(&self) -> bool {
        true
    }

    async fn list_retired_data(
        &self,
    ) -> Result<Vec<agistack_plugins::PluginRetirementView>, String> {
        let rows = self
            .store
            .list_retired_data()
            .await
            .map_err(|_| "plugin_manager/shared_storage_retirement_requires_coordination")?;
        Ok(rows
            .into_iter()
            .map(|row| agistack_plugins::PluginRetirementView {
                plugin_id: row.plugin_id,
                version: row.version,
                generation: Some(row.generation),
                state: "retained",
                counts: row.counts,
            })
            .collect())
    }

    async fn delete_retired_data(
        &self,
        id: &str,
        generation: &str,
        tenants: u64,
        keys: u64,
    ) -> Result<bool, String> {
        self.store
            .delete_retired_data(id, generation, tenants, keys)
            .await
            .map_err(|_| "plugin_manager/shared_storage_retirement_requires_coordination".into())
    }

    async fn server_now_ms(&self) -> Result<i64, String> {
        self.store.server_now_ms().await.map_err(|e| e.to_string())
    }

    async fn ensure_head(&self) -> Result<ClusterHeadRecord, String> {
        self.store
            .ensure_head(0)
            .await
            .map(from_pg_head)
            .map_err(|e| e.to_string())
    }

    async fn get_head(&self) -> Result<Option<ClusterHeadRecord>, String> {
        self.store
            .get_head()
            .await
            .map(|opt| opt.map(from_pg_head))
            .map_err(|e| e.to_string())
    }

    async fn get_desired_snapshot(&self) -> Result<Option<ClusterDesiredSnapshot>, String> {
        self.store
            .get_desired_snapshot()
            .await
            .map(|opt| opt.map(from_pg_snapshot))
            .map_err(|e| e.to_string())
    }

    async fn commit_desired_mutation(
        &self,
        mutation: &ClusterDesiredMutation,
    ) -> Result<ClusterCommitOutcome, String> {
        let pg_mut = to_pg_mutation(mutation);
        self.store
            .commit_desired_mutation(&pg_mut)
            .await
            .map(from_pg_commit_outcome)
            .map_err(|e| e.to_string())
    }

    async fn reserve_artifact_generation(
        &self,
        input: &ClusterReserveArtifactInput,
    ) -> Result<ClusterReserveArtifactOutcome, String> {
        let pg_input = to_pg_reserve_input(input);
        self.store
            .reserve_artifact_generation(&pg_input)
            .await
            .map(from_pg_reserve_outcome)
            .map_err(|e| e.to_string())
    }

    async fn get_artifact(
        &self,
        archive_sha256: &str,
    ) -> Result<Option<ClusterArtifactRecord>, String> {
        self.store
            .get_artifact(archive_sha256)
            .await
            .map(|opt| opt.map(from_pg_artifact))
            .map_err(|e| e.to_string())
    }

    async fn enqueue_task(
        &self,
        input: &ClusterEnqueueTaskInput,
    ) -> Result<ClusterEnqueueTaskOutcome, String> {
        let pg_input = to_pg_enqueue(input);
        self.store
            .enqueue_task(&pg_input)
            .await
            .map(from_pg_enqueue_outcome)
            .map_err(|e| e.to_string())
    }

    async fn claim_next_task(
        &self,
        replica_id: &str,
        lease_ttl_ms: i64,
        max_attempts: i32,
    ) -> Result<Option<ClusterTaskRecord>, String> {
        self.store
            .claim_next_task(replica_id, lease_ttl_ms, max_attempts, 0)
            .await
            .map(|opt| opt.map(from_pg_task))
            .map_err(|e| e.to_string())
    }

    async fn renew_task_lease(
        &self,
        task_id: &str,
        replica_id: &str,
        expected_epoch: i64,
        lease_ttl_ms: i64,
    ) -> Result<bool, String> {
        self.store
            .renew_task_lease(task_id, replica_id, expected_epoch, lease_ttl_ms, 0)
            .await
            .map_err(|e| e.to_string())
    }

    async fn append_task_log(
        &self,
        task_id: &str,
        replica_id: &str,
        expected_epoch: i64,
        line: &str,
    ) -> Result<bool, String> {
        self.store
            .append_task_log(task_id, replica_id, expected_epoch, line)
            .await
            .map_err(|e| e.to_string())
    }

    async fn finish_task(
        &self,
        input: &ClusterFinishTaskInput,
    ) -> Result<Option<ClusterTaskRecord>, String> {
        let pg_input = to_pg_finish(input);
        self.store
            .finish_task(&pg_input)
            .await
            .map(|opt| opt.map(from_pg_task))
            .map_err(|e| e.to_string())
    }

    async fn cancel_task(
        &self,
        task_id: &str,
        reason: &str,
    ) -> Result<Option<ClusterTaskRecord>, String> {
        self.store
            .cancel_task(task_id, reason)
            .await
            .map(|opt| opt.map(from_pg_task))
            .map_err(|e| e.to_string())
    }

    async fn fail_exhausted_expired_tasks(
        &self,
        max_attempts: i32,
        reason: &str,
    ) -> Result<u64, String> {
        self.store
            .fail_exhausted_expired_tasks(max_attempts, 0, reason)
            .await
            .map_err(|e| e.to_string())
    }

    async fn get_task(&self, task_id: &str) -> Result<Option<ClusterTaskRecord>, String> {
        self.store
            .get_task(task_id)
            .await
            .map(|opt| opt.map(from_pg_task))
            .map_err(|e| e.to_string())
    }

    async fn list_tasks(&self, limit: i64) -> Result<Vec<ClusterTaskRecord>, String> {
        self.store
            .list_tasks(limit)
            .await
            .map(|rows| rows.into_iter().map(from_pg_task).collect())
            .map_err(|e| e.to_string())
    }

    async fn append_hub_log(
        &self,
        entry: &ClusterNewHubLog,
    ) -> Result<ClusterHubLogRecord, String> {
        let pg_entry = to_pg_new_hub_log(entry);
        self.store
            .append_hub_log(&pg_entry)
            .await
            .map(from_pg_hub_log)
            .map_err(|e| e.to_string())
    }

    async fn list_hub_logs(&self, limit: i64) -> Result<Vec<ClusterHubLogRecord>, String> {
        self.store
            .list_hub_logs(limit)
            .await
            .map(|rows| rows.into_iter().map(from_pg_hub_log).collect())
            .map_err(|e| e.to_string())
    }

    async fn upsert_replica_state(
        &self,
        input: &ClusterUpsertReplicaStateInput,
    ) -> Result<ClusterReplicaStateRecord, String> {
        let pg_input = to_pg_upsert_replica(input);
        self.store
            .upsert_replica_state(&pg_input)
            .await
            .map(from_pg_replica)
            .map_err(|e| e.to_string())
    }

    async fn mark_replica_draining(&self, replica_id: &str, boot_id: &str) -> Result<bool, String> {
        self.store
            .mark_replica_draining(replica_id, boot_id, 0)
            .await
            .map_err(|e| e.to_string())
    }

    async fn list_live_replicas(&self) -> Result<Vec<ClusterReplicaStateRecord>, String> {
        self.store
            .list_live_replicas(0)
            .await
            .map(|rows| rows.into_iter().map(from_pg_replica).collect())
            .map_err(|e| e.to_string())
    }

    async fn aggregate_cluster_sync(&self) -> Result<ClusterSyncSummary, String> {
        self.store
            .aggregate_cluster_sync(0)
            .await
            .map(from_pg_sync_summary)
            .map_err(|e| e.to_string())
    }

    async fn stage_unreferenced_for_gc(
        &self,
        opts: ClusterStageGcOptions,
    ) -> Result<Vec<ClusterS3GcQueueEntry>, String> {
        self.store
            .stage_unreferenced_for_gc(to_pg_stage_gc(opts))
            .await
            .map(|rows| rows.into_iter().map(from_pg_gc_entry).collect())
            .map_err(|e| e.to_string())
    }

    async fn claim_gc_queue_batch(
        &self,
        worker_id: &str,
        lease_ttl_ms: i64,
        limit: i64,
    ) -> Result<Vec<ClusterS3GcQueueEntry>, String> {
        self.store
            .claim_gc_queue_batch(worker_id, lease_ttl_ms, 0, limit)
            .await
            .map(|rows| rows.into_iter().map(from_pg_gc_entry).collect())
            .map_err(|e| e.to_string())
    }

    async fn release_gc_lease(
        &self,
        archive_sha256: &str,
        storage_generation: i64,
        worker_id: &str,
    ) -> Result<bool, String> {
        self.store
            .release_gc_lease(archive_sha256, storage_generation, worker_id)
            .await
            .map_err(|e| e.to_string())
    }

    async fn confirm_s3_deleted(
        &self,
        archive_sha256: &str,
        storage_generation: i64,
    ) -> Result<bool, String> {
        self.store
            .confirm_s3_deleted(archive_sha256, storage_generation)
            .await
            .map_err(|e| e.to_string())
    }

    async fn count_other_profile_references(&self, plugin_id: &str) -> Result<i64, String> {
        self.store
            .count_other_profile_references(plugin_id)
            .await
            .map_err(|e| e.to_string())
    }

    async fn set_bootstrap_status(
        &self,
        status: agistack_plugins::cluster_backend::ClusterBootstrapStatus,
        meta_json: serde_json::Value,
    ) -> Result<Option<ClusterHeadRecord>, String> {
        self.store
            .set_bootstrap_status(convert::to_pg_bootstrap(status), &meta_json)
            .await
            .map(|opt| opt.map(from_pg_head))
            .map_err(|e| e.to_string())
    }
}

/// Bridges immutable S3 [`S3PluginArtifactStore`] into [`PluginArtifactBlobStore`].
#[derive(Clone)]
pub struct S3PluginArtifactBlobAdapter {
    store: S3PluginArtifactStore,
}

impl S3PluginArtifactBlobAdapter {
    pub fn new(store: S3PluginArtifactStore) -> Self {
        Self { store }
    }
}

fn validate_gen_u64(storage_generation: i64) -> Result<u64, String> {
    if storage_generation < 1 {
        return Err(format!(
            "invalid plugin artifact storage_generation ({storage_generation}): must be >= 1"
        ));
    }
    Ok(storage_generation as u64)
}

#[async_trait]
impl PluginArtifactBlobStore for S3PluginArtifactBlobAdapter {
    async fn put_once_expected(
        &self,
        archive_sha256: &str,
        storage_generation: i64,
        bytes: Vec<u8>,
    ) -> Result<(), String> {
        let gen = validate_gen_u64(storage_generation)?;
        self.store
            .put_once_expected(archive_sha256, gen, &bytes)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    async fn get_verified(
        &self,
        archive_sha256: &str,
        storage_generation: i64,
    ) -> Result<Vec<u8>, String> {
        let gen = validate_gen_u64(storage_generation)?;
        self.store
            .get_verified(archive_sha256, gen)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| {
                format!("plugin artifact '{archive_sha256}.g{storage_generation}' not found in S3")
            })
    }

    async fn delete_unreferenced(
        &self,
        archive_sha256: &str,
        storage_generation: i64,
    ) -> Result<(), String> {
        let gen = validate_gen_u64(storage_generation)?;
        self.store
            .delete_unreferenced(archive_sha256, gen)
            .await
            .map_err(|e| e.to_string())
    }
}

/// Bridges PostgreSQL [`PgPluginSyncBroker`] into [`PluginSyncHintBroker`].
#[derive(Clone)]
pub struct PgPluginSyncBrokerAdapter {
    broker: PgPluginSyncBroker,
}

impl PgPluginSyncBrokerAdapter {
    pub fn new(broker: PgPluginSyncBroker) -> Self {
        Self { broker }
    }
}

struct PgSyncHintStreamAdapter {
    listener: PgPluginSyncListener,
}

#[async_trait]
impl SyncHintStream for PgSyncHintStreamAdapter {
    async fn next_event(&mut self) -> SyncBrokerEvent {
        match self.listener.next_hint().await {
            Ok(Some(env)) => SyncBrokerEvent::Hint(from_pg_hint(env)),
            Ok(None) => SyncBrokerEvent::Disconnected(
                "PostgreSQL LISTEN plugin sync connection closed".into(),
            ),
            Err(err) => SyncBrokerEvent::Disconnected(err.to_string()),
        }
    }
}

#[async_trait]
impl PluginSyncHintBroker for PgPluginSyncBrokerAdapter {
    async fn notify(
        &self,
        project_id: &str,
        profile_name: &str,
        desired_revision: i64,
        trust_generation: i64,
        kind: ClusterSyncHintKind,
    ) -> Result<(), String> {
        self.broker
            .notify(
                project_id,
                profile_name,
                desired_revision,
                trust_generation,
                to_pg_hint_kind(kind),
            )
            .await
            .map_err(|e| e.to_string())
    }

    async fn subscribe(&self) -> Result<Box<dyn SyncHintStream>, String> {
        let listener = self
            .broker
            .subscribe_hints()
            .await
            .map_err(|e| e.to_string())?;
        Ok(Box::new(PgSyncHintStreamAdapter { listener }))
    }
}

/// Parse `AGISTACK_PLUGIN_MANAGEMENT_MODE` (`dynamic` default, `declarative_only` fail-closed).
pub fn resolve_plugin_management_mode_from(
    raw: Option<&str>,
) -> Result<PluginManagementMode, String> {
    PluginManagementMode::parse_env_value(raw)
}

/// Resolve [`ClusterSyncConfig`] with bounded optional environment overrides.
pub fn resolve_cluster_sync_config_from(
    periodic_secs: Option<&str>,
    catchup_timeout_ms: Option<&str>,
    heartbeat_secs: Option<&str>,
    gc_secs: Option<&str>,
) -> ClusterSyncConfig {
    let mut cfg = ClusterSyncConfig::default();
    if let Some(secs) = periodic_secs.and_then(|s| s.trim().parse::<u64>().ok()) {
        cfg.periodic_reconcile_interval = Duration::from_secs(secs.clamp(2, 300));
    }
    if let Some(ms) = catchup_timeout_ms.and_then(|s| s.trim().parse::<u64>().ok()) {
        cfg.data_plane_catchup_timeout = Duration::from_millis(ms.clamp(200, 3_000));
    }
    if let Some(secs) = heartbeat_secs.and_then(|s| s.trim().parse::<u64>().ok()) {
        cfg.heartbeat_interval = Duration::from_secs(secs.clamp(2, 120));
    }
    if let Some(secs) = gc_secs.and_then(|s| s.trim().parse::<u64>().ok()) {
        cfg.gc_interval = Duration::from_secs(secs.clamp(10, 3600));
    }
    cfg
}

/// Parameters for constructing a [`ClusterPluginBackend`].
pub struct CloudPluginBackendParams<'a> {
    pub pg: &'a PgStore,
    pub s3_artifacts: S3PluginArtifactStore,
    pub s3_key_prefix: Option<String>,
    pub project_id: &'a str,
    pub profile_name: &'a str,
    pub replica_id: &'a str,
    pub boot_id: String,
    pub config: ClusterSyncConfig,
    pub network_policy: Option<Arc<HostNetworkPolicyManager>>,
}

/// Build a complete Cloud [`ClusterPluginBackend`] wiring PG state, S3 artifact store,
/// PG `LISTEN`/`NOTIFY` hint broker, and optional network-policy refresh callback.
pub fn build_cloud_plugin_backend(
    params: CloudPluginBackendParams<'_>,
) -> Result<ClusterPluginBackend, Box<dyn std::error::Error>> {
    let pg_reg = params.pg.plugin_registry(
        params.project_id,
        params.profile_name,
        params.s3_key_prefix.as_deref(),
    )?;
    let pg_broker = params.pg.plugin_sync_broker(params.replica_id.to_string());
    let on_network_policy_hint: Option<NetworkPolicyHintCallback> =
        params.network_policy.map(|mgr| {
            let profile = params.profile_name.to_string();
            let cb: NetworkPolicyHintCallback = Arc::new(move || {
                let mgr = Arc::clone(&mgr);
                let profile = profile.clone();
                Box::pin(async move {
                    if let Err(err) = mgr.refresh_from_backend(&profile).await {
                        tracing::warn!(
                            error = %err,
                            "plugin sync network_policy hint refresh failed"
                        );
                    }
                })
            });
            cb
        });
    Ok(ClusterPluginBackend {
        state: Arc::new(PgPluginClusterStateAdapter::new(pg_reg)),
        blobs: Arc::new(S3PluginArtifactBlobAdapter::new(params.s3_artifacts)),
        broker: Arc::new(PgPluginSyncBrokerAdapter::new(pg_broker)),
        project_id: params.project_id.to_string(),
        replica_id: params.replica_id.to_string(),
        boot_id: params.boot_id,
        s3_key_prefix: params.s3_key_prefix,
        config: params.config,
        on_network_policy_hint,
    })
}

/// Parameters for attaching the Cloud plugin cluster backend before `bootstrap_with_options`.
pub struct CloudPluginClusterAttach<'a> {
    pub profile: HostProfile,
    pub cloud_pg: Option<&'a PgStore>,
    pub s3_artifacts: Option<S3PluginArtifactStore>,
    pub s3_key_prefix: Option<String>,
    pub project_id: &'a str,
    pub replica_id: &'a str,
    pub network_policy: Option<Arc<HostNetworkPolicyManager>>,
}

/// Configure Cloud plugin management mode and attach [`ClusterPluginBackend`] BEFORE
/// `bootstrap_with_options` so warm `emptyDir` restarts never mount unverified disk packages.
pub fn attach_cloud_plugin_cluster(
    plugin_manager: &Arc<PluginManager>,
    attach: CloudPluginClusterAttach<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    if attach.profile != HostProfile::Cloud {
        return Ok(());
    }
    let mode_raw = std::env::var("AGISTACK_PLUGIN_MANAGEMENT_MODE").ok();
    let mode = resolve_plugin_management_mode_from(mode_raw.as_deref())?;
    plugin_manager.set_management_mode(mode);

    let (Some(pg), Some(s3)) = (attach.cloud_pg, attach.s3_artifacts) else {
        return Ok(());
    };
    let cfg = resolve_cluster_sync_config_from(
        std::env::var("AGISTACK_PLUGIN_SYNC_PERIODIC_SECS")
            .ok()
            .as_deref(),
        std::env::var("AGISTACK_PLUGIN_SYNC_CATCHUP_TIMEOUT_MS")
            .ok()
            .as_deref(),
        std::env::var("AGISTACK_PLUGIN_SYNC_HEARTBEAT_SECS")
            .ok()
            .as_deref(),
        std::env::var("AGISTACK_PLUGIN_SYNC_GC_SECS")
            .ok()
            .as_deref(),
    );
    let boot_id = uuid::Uuid::new_v4().to_string();
    let backend = build_cloud_plugin_backend(CloudPluginBackendParams {
        pg,
        s3_artifacts: s3,
        s3_key_prefix: attach.s3_key_prefix,
        project_id: attach.project_id,
        profile_name: attach.profile.as_str(),
        replica_id: attach.replica_id,
        boot_id: boot_id.clone(),
        config: cfg,
        network_policy: attach.network_policy,
    })?;
    plugin_manager.attach_cluster_backend(backend);
    tracing::info!(
        project_id = %attach.project_id,
        replica_id = %attach.replica_id,
        boot_id = %boot_id,
        management_mode = ?mode,
        "attached multi-replica PostgreSQL + S3 plugin cluster backend"
    );
    Ok(())
}

/// Start either the Cloud multi-replica plugin cluster workers or the legacy single-node
/// provisioning flow (Desktop / Headless / ACP / explicit local-loopback Cloud SQLite).
pub async fn start_plugins_for_profile(
    plugin_manager: &Arc<PluginManager>,
    cli: &HostCli,
    profile_cfg: &RuntimeProfileConfig,
) -> Result<Option<ClusterWorkerHandles>, Box<dyn std::error::Error>> {
    let skip_first_boot = cli.skip_default_plugins;
    if plugin_manager.is_cluster_mode() {
        let handles = plugin_manager
            .start_cluster_workers(
                profile_cfg.default_plugins.clone(),
                cli.seed_plugins_dir.clone(),
                skip_first_boot || cli.disable_external_plugins,
            )
            .await
            .map_err(|err| format!("failed to start Cloud plugin cluster workers: {err}"))?;
        return Ok(Some(handles));
    }

    if !cli.disable_external_plugins {
        plugin_manager
            .provision_missing(&cli.plugin_packages)
            .await?;
    }
    match cli.profile {
        _ if !cli.plugin_packages.is_empty() && !skip_first_boot => {
            plugin_manager.use_explicit_packages()
        }
        HostProfile::Headless | HostProfile::Acp => {
            plugin_manager
                .provision_default_plugins(
                    &profile_cfg.default_plugins,
                    cli.seed_plugins_dir.as_deref(),
                    skip_first_boot,
                )
                .await;
        }
        HostProfile::Desktop | HostProfile::Cloud => {
            plugin_manager.start_default_plugins(
                &profile_cfg.default_plugins,
                cli.seed_plugins_dir.as_deref(),
                skip_first_boot,
            );
        }
    }
    Ok(None)
}
