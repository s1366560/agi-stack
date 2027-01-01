//! Multi-replica Cloud plugin control plane, cluster FIFO task worker, `ReplicaSyncWorker`,
//! single-flight bounded data-plane catch-up, heartbeat telemetry, and pin-aware S3 GC
//! (RFC 0001 Phases 2–3).

pub mod catchup;
mod components;
pub mod control_plane;
pub mod control_plane_ops;
mod delivery;
mod dependencies;
pub mod gc;
pub mod heartbeat;
mod install_review;
mod parallel;
mod projection;
pub mod reconciler;
pub mod reconciler_stage;
pub mod task_worker;
pub mod task_worker_ops;

#[cfg(test)]
mod test_support;
#[cfg(test)]
mod test_support_mocks;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_cutover;
#[cfg(test)]
mod tests_install_review;
#[cfg(test)]
mod tests_parallel;
#[cfg(test)]
mod tests_retirement;
#[cfg(test)]
mod tests_review_fixes;
#[cfg(test)]
mod tests_review_fixes_sync;
#[cfg(test)]
mod tests_runtime;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use chrono::Utc;
use tokio::sync::{watch, Notify};
use tokio::task::JoinHandle;

use crate::cluster_backend::{
    ClusterBootstrapStatus, ClusterHubLogRecord, ClusterPluginBackend, ClusterReplicaReadiness,
    ClusterSyncHintKind, ClusterSyncPhase, ClusterTaskOperation, ClusterTaskRecord,
    ClusterTaskStatus,
};
use crate::log_store::PluginLogEntry;
use crate::manager::PluginManager;
use crate::task_queue::{PluginTaskKind, PluginTaskSnapshot, PluginTaskStatus};

pub use catchup::CatchUpOutcome;
pub use control_plane_ops::{ClusterInstallOptions, ClusterUpdateOptions};

/// Compute the canonical SHA-256 hex digest of a `.agipkg` archive or payload.
pub fn package_sha256(bytes: &[u8]) -> String {
    crate::agipkg::sha256(bytes)
}

/// Extract a verified `.agipkg` archive into `dest`.
pub fn extract_package(bytes: &[u8], dest: &std::path::Path, portable: bool) -> Result<(), String> {
    crate::agipkg::extract(bytes, dest, portable)
}

#[derive(Clone)]
struct MountedPackage {
    installation: String,
    dir_sha256: String,
    archive_sha256: String,
}

/// Runtime coordinator attached to a [`PluginManager`] when running in Cloud multi-replica mode.
pub struct ClusterPluginRuntime {
    pub(crate) backend: Arc<ClusterPluginBackend>,
    pub(crate) readiness: RwLock<ClusterReplicaReadiness>,
    pub(crate) catchup_flight: Arc<Mutex<catchup::CatchUpFlight>>,
    pub(crate) task_wake: Arc<Notify>,
    pub(crate) reconcile_wake: Arc<Notify>,
    pub(crate) reconcile_lock: tokio::sync::Mutex<()>,
    pub(crate) shutdown: watch::Sender<bool>,
    pub(crate) catchup_total: AtomicU64,
    /// Last successfully reconciled identities, including single-version packages.
    mounted_packages: RwLock<BTreeMap<String, MountedPackage>>,
    /// Default plugins requested at Cloud boot (used only by single-replica first-boot bootstrap).
    pub(crate) boot_default_plugins: RwLock<Vec<String>>,
}

impl ClusterPluginRuntime {
    pub(crate) fn new(backend: ClusterPluginBackend) -> Arc<Self> {
        let (shutdown, _) = watch::channel(false);
        Arc::new(Self {
            backend: Arc::new(backend),
            readiness: RwLock::new(ClusterReplicaReadiness::initial(0)),
            catchup_flight: Arc::new(Mutex::new(catchup::CatchUpFlight::default())),
            task_wake: Arc::new(Notify::new()),
            reconcile_wake: Arc::new(Notify::new()),
            reconcile_lock: tokio::sync::Mutex::new(()),
            shutdown,
            catchup_total: AtomicU64::new(0),
            mounted_packages: RwLock::new(BTreeMap::new()),
            boot_default_plugins: RwLock::new(Vec::new()),
        })
    }

    pub fn readiness_snapshot(&self) -> ClusterReplicaReadiness {
        let mut snap = self
            .readiness
            .read()
            .map(|r| r.clone())
            .unwrap_or_else(|_| ClusterReplicaReadiness::initial(0));
        snap.catchup_total = self.catchup_total.load(Ordering::Relaxed);
        snap
    }

    pub(crate) fn update_readiness(&self, f: impl FnOnce(&mut ClusterReplicaReadiness)) {
        if let Ok(mut guard) = self.readiness.write() {
            f(&mut guard);
            guard.catchup_total = self.catchup_total.load(Ordering::Relaxed);
        }
    }

    pub fn trigger_reconcile(&self) {
        self.reconcile_wake.notify_one();
    }

    pub fn trigger_task_worker(&self) {
        self.task_wake.notify_one();
    }

    pub fn shutdown(&self) {
        let _ = self.shutdown.send(true);
    }
}

/// Handles for background Cloud plugin cluster workers spawned on Host boot.
pub struct ClusterWorkerHandles {
    pub sync_worker: JoinHandle<()>,
    pub task_worker: JoinHandle<()>,
    pub heartbeat_worker: JoinHandle<()>,
    pub gc_worker: JoinHandle<()>,
}

impl ClusterWorkerHandles {
    pub fn abort_all(&self) {
        self.sync_worker.abort();
        self.task_worker.abort();
        self.heartbeat_worker.abort();
        self.gc_worker.abort();
    }
}

impl PluginManager {
    /// Attach a Cloud multi-replica cluster backend to this `PluginManager`.
    pub fn attach_cluster_backend(
        self: &Arc<Self>,
        backend: ClusterPluginBackend,
    ) -> Arc<ClusterPluginRuntime> {
        let runtime = ClusterPluginRuntime::new(backend);
        if let Ok(mut guard) = self.cluster.write() {
            *guard = Some(Arc::clone(&runtime));
        }
        self.enforce_package_trust();
        runtime
    }

    pub fn cluster_runtime(&self) -> Option<Arc<ClusterPluginRuntime>> {
        self.cluster.read().ok().and_then(|g| g.clone())
    }

    pub fn cluster_backend(&self) -> Option<Arc<ClusterPluginBackend>> {
        self.cluster_runtime().map(|rt| Arc::clone(&rt.backend))
    }

    pub fn is_cluster_mode(&self) -> bool {
        self.cluster_runtime().is_some()
    }

    pub fn cluster_readiness(&self) -> Option<ClusterReplicaReadiness> {
        self.cluster_runtime().map(|rt| rt.readiness_snapshot())
    }

    pub async fn aggregate_cluster_sync(
        &self,
    ) -> Result<crate::cluster_backend::ClusterSyncSummary, String> {
        let rt = self
            .cluster_runtime()
            .ok_or_else(|| "cluster backend is not attached".to_string())?;
        rt.backend.state.aggregate_cluster_sync().await
    }

    /// Initialize `boot_desired_revision`, optionally contend for single-replica first-boot
    /// bootstrap, and spawn the 4 Cloud background workers (`ReplicaSyncWorker`,
    /// `ClusterTaskWorker`, `HeartbeatWorker`, and `S3GcWorker`).
    pub async fn start_cluster_workers(
        self: &Arc<Self>,
        default_plugins: Vec<String>,
        seed_dir: Option<PathBuf>,
        skip_default_plugins: bool,
    ) -> Result<ClusterWorkerHandles, String> {
        let rt = self
            .cluster_runtime()
            .ok_or_else(|| "cluster backend is not attached".to_string())?;
        if let Some(dir) = seed_dir {
            if let Ok(mut guard) = self.seed_plugins_dir.write() {
                *guard = Some(dir);
            }
        }
        if let Ok(mut guard) = rt.boot_default_plugins.write() {
            *guard = if skip_default_plugins {
                Vec::new()
            } else {
                default_plugins.clone()
            };
        }

        // Capture `boot_desired_revision` before spawning background sync.
        let head = rt.backend.state.ensure_head().await?;
        rt.update_readiness(|r| {
            r.boot_desired_revision = head.desired_revision;
            r.desired_revision = head.desired_revision;
            r.phase = ClusterSyncPhase::Bootstrapping;
            r.boot_synced = false;
        });

        // Contend for single-replica first-boot bootstrap when cluster head is pristine.
        if head.desired_revision == 0
            && head.bootstrap_status == ClusterBootstrapStatus::Pending
            && !skip_default_plugins
            && !default_plugins.is_empty()
        {
            let _ = self.enqueue_cluster_bootstrap_task(&default_plugins).await;
        }

        let sync_worker = tokio::spawn(reconciler::run_replica_sync_loop(Arc::clone(self)));
        let task_worker = tokio::spawn(task_worker::run_cluster_task_worker_loop(Arc::clone(self)));
        let heartbeat_worker = tokio::spawn(heartbeat::run_heartbeat_loop(Arc::clone(self)));
        let gc_worker = tokio::spawn(gc::run_s3_gc_loop(Arc::clone(self)));

        Ok(ClusterWorkerHandles {
            sync_worker,
            task_worker,
            heartbeat_worker,
            gc_worker,
        })
    }

    pub(crate) async fn notify_cluster_hint(
        &self,
        desired_revision: i64,
        trust_generation: i64,
        kind: ClusterSyncHintKind,
    ) {
        let Some(rt) = self.cluster_runtime() else {
            return;
        };
        if let Err(err) = rt
            .backend
            .broker
            .notify(
                &rt.backend.project_id,
                &self.profile_name,
                desired_revision,
                trust_generation,
                kind,
            )
            .await
        {
            tracing::warn!(error = %err, ?kind, "failed to broadcast plugin sync NOTIFY hint");
        }
    }

    pub(crate) async fn record_cluster_hub_log(
        &self,
        level: &str,
        action: &str,
        plugin_id: Option<&str>,
        message: String,
    ) {
        self.logs.record(
            level,
            action,
            plugin_id,
            None,
            message.clone(),
            serde_json::json!({}),
        );
        let Some(rt) = self.cluster_runtime() else {
            return;
        };
        let sanitized = crate::log_redact::sanitize_and_bound_line(&message, 1_500);
        let _ = rt
            .backend
            .state
            .append_hub_log(&crate::cluster_backend::ClusterNewHubLog {
                replica_id: rt.backend.replica_id.clone(),
                plugin_id: plugin_id.map(str::to_owned),
                action: action.to_string(),
                level: level.to_string(),
                message: sanitized,
            })
            .await;
    }
}

pub(crate) fn cluster_task_to_snapshot(rec: &ClusterTaskRecord) -> PluginTaskSnapshot {
    let kind = match rec.operation {
        ClusterTaskOperation::Install | ClusterTaskOperation::Bootstrap => PluginTaskKind::Install,
        ClusterTaskOperation::Update | ClusterTaskOperation::Rollback => PluginTaskKind::Update,
        ClusterTaskOperation::Uninstall => PluginTaskKind::Uninstall,
    };
    let status = match rec.status {
        ClusterTaskStatus::Pending => PluginTaskStatus::Pending,
        ClusterTaskStatus::Running => PluginTaskStatus::Running,
        ClusterTaskStatus::Succeeded => PluginTaskStatus::Done,
        ClusterTaskStatus::Failed => PluginTaskStatus::Failed,
        ClusterTaskStatus::Cancelled => PluginTaskStatus::Cancelled,
    };
    let progress = match rec.status {
        ClusterTaskStatus::Pending => 0,
        ClusterTaskStatus::Running => 50,
        ClusterTaskStatus::Succeeded => 100,
        ClusterTaskStatus::Failed | ClusterTaskStatus::Cancelled => 100,
    };
    let stage = match rec.status {
        ClusterTaskStatus::Pending => "queued",
        ClusterTaskStatus::Running => "running",
        ClusterTaskStatus::Succeeded => "done",
        ClusterTaskStatus::Failed => "failed",
        ClusterTaskStatus::Cancelled => "cancelled",
    }
    .to_string();
    let lines = rec
        .log_lines_json
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let spec = rec
        .request_json
        .get("spec")
        .and_then(|v| v.as_str())
        .unwrap_or(&rec.plugin_id)
        .to_string();
    let needs_reload = rec
        .result_json
        .as_ref()
        .and_then(|v| v.get("needs_reload"))
        .and_then(|v| v.as_bool())
        .unwrap_or(rec.status == ClusterTaskStatus::Succeeded);
    let needs_restart = rec
        .result_json
        .as_ref()
        .and_then(|v| v.get("needs_restart"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    PluginTaskSnapshot {
        id: rec.task_id.clone(),
        group_id: None,
        kind,
        plugin_id: rec.plugin_id.clone(),
        spec,
        status,
        progress,
        stage,
        lines,
        error: rec.error_message.clone(),
        needs_restart,
        needs_reload,
        created_at_ms: rec.created_at_ms,
        started_at_ms: rec.started_at_ms,
        finished_at_ms: rec.finished_at_ms,
        target_desired_revision: rec
            .target_desired_revision
            .and_then(|v| u64::try_from(v).ok()),
    }
}

pub(crate) fn cluster_hub_log_to_entry(rec: &ClusterHubLogRecord) -> PluginLogEntry {
    PluginLogEntry {
        timestamp_ms: rec.created_at_ms,
        level: rec.level.clone(),
        category: rec.action.clone(),
        plugin_id: rec.plugin_id.clone(),
        task_id: None,
        message: rec.message.clone(),
        details: serde_json::json!({
            "replica_id": rec.replica_id,
            "seq": rec.seq,
        }),
    }
}

pub(crate) fn sanitize_cluster_error(raw: &str) -> String {
    crate::log_redact::sanitize_and_bound_line(raw, 512)
        .trim()
        .to_string()
}

pub(crate) fn now_millis() -> i64 {
    Utc::now().timestamp_millis()
}
