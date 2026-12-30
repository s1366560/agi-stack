//! Pin-aware three-stage S3 artifact garbage collection loop (RFC 0001 v1.1 Section 5.4).

use std::sync::Arc;

use crate::cluster_backend::ClusterStageGcOptions;
use crate::manager::PluginManager;

const GC_BATCH_LIMIT: i64 = 50;

impl PluginManager {
    /// Execute one bounded Stage 1 -> Stage 2 -> S3 delete -> Stage 3 GC pass.
    ///
    /// On transient S3 deletion error, immediately releases the Stage 2 lease so pending
    /// backup barriers can quiesce cleanly without waiting for lease expiry.
    pub async fn run_cluster_s3_gc_pass_once(&self) -> Result<usize, String> {
        let Some(rt) = self.cluster_runtime() else {
            return Ok(0);
        };
        let state = &rt.backend.state;
        let blobs = &rt.backend.blobs;
        let cfg = &rt.backend.config;
        let worker_id = format!("{}:{}", rt.backend.replica_id, rt.backend.boot_id);

        let _staged = state
            .stage_unreferenced_for_gc(ClusterStageGcOptions {
                staging_orphan_grace_ms: cfg.staging_orphan_grace_ms,
                limit: GC_BATCH_LIMIT,
            })
            .await?;

        let claimed = state
            .claim_gc_queue_batch(&worker_id, cfg.gc_lease_ttl_ms, GC_BATCH_LIMIT)
            .await?;

        let mut deleted_count = 0usize;
        for entry in claimed {
            match blobs
                .delete_unreferenced(&entry.archive_sha256, entry.storage_generation)
                .await
            {
                Ok(()) => {
                    if state
                        .confirm_s3_deleted(&entry.archive_sha256, entry.storage_generation)
                        .await?
                    {
                        deleted_count += 1;
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        archive_sha256 = %entry.archive_sha256,
                        storage_generation = entry.storage_generation,
                        error = %err,
                        "S3 plugin artifact deletion failed; releasing Stage 2 GC lease"
                    );
                    let _ = state
                        .release_gc_lease(
                            &entry.archive_sha256,
                            entry.storage_generation,
                            &worker_id,
                        )
                        .await;
                }
            }
        }
        Ok(deleted_count)
    }
}

pub(super) async fn run_s3_gc_loop(pm: Arc<PluginManager>) {
    let Some(rt) = pm.cluster_runtime() else {
        return;
    };
    let interval = rt
        .backend
        .config
        .gc_interval
        .max(std::time::Duration::from_millis(100));
    let mut shutdown_rx = rt.shutdown.subscribe();
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Wait one interval before the first GC sweep so boot convergence runs unhindered.
    ticker.tick().await;
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                if *shutdown_rx.borrow() {
                    break;
                }
                if let Err(err) = pm.run_cluster_s3_gc_pass_once().await {
                    tracing::warn!(error = %err, "cluster S3 plugin artifact GC pass failed");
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
