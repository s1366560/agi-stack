//! Cluster FIFO task worker executing `Install`, `Update`, `Rollback`, `Uninstall`, and
//! single-replica first-boot `Bootstrap` tasks across replicas with fenced PG leases,
//! TX0 -> S3 -> TX1 generation fencing, current-publisher rollback verification, and
//! Engineering Call #1 safe shared KV/secret uninstall cleanup.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::sync::oneshot;

use super::{now_millis, sanitize_cluster_error};
use crate::agipkg;
use crate::cluster_backend::{
    ClusterCommitOutcome, ClusterDesiredMutation, ClusterDesiredPackageRecord,
    ClusterDesiredRowRecord, ClusterEnqueueTaskInput, ClusterFinishTaskInput,
    ClusterReserveArtifactInput, ClusterReserveArtifactOutcome, ClusterRowSource,
    ClusterSyncHintKind, ClusterTaskOperation, ClusterTaskRecord, ClusterTaskStatus,
    ERR_REVISION_CONFLICT, MAX_CLUSTER_ARCHIVE_BYTES,
};
use crate::diagnostics::compute_dir_sha256;
use crate::lifecycle::first_boot::find_seed_archive;
use crate::lifecycle::install::{
    read_local_archive_bounded, resolve_local_source, LocalPluginSource, TempDirCleanup,
};
use crate::manager::PluginManager;
use crate::manifest::verify_package_entries;
use crate::market_download::download_remote_archive;

pub(super) const MAX_COMMIT_RETRIES: usize = 4;

pub(super) struct VerifiedUploadPayload {
    pub(super) archive_bytes: Vec<u8>,
    pub(super) archive_sha256: String,
    pub(super) dir_sha256: String,
    pub(super) manifest: agistack_runtime::PluginManifestV2,
    pub(super) signer_key_id: String,
    pub(super) source_label: String,
}

impl PluginManager {
    pub(crate) async fn enqueue_cluster_bootstrap_task(
        &self,
        default_plugins: &[String],
    ) -> Result<(), String> {
        let Some(rt) = self.cluster_runtime() else {
            return Ok(());
        };
        let _ = rt
            .backend
            .state
            .enqueue_task(&ClusterEnqueueTaskInput {
                task_id: format!(
                    "bootstrap-{}",
                    &uuid::Uuid::new_v4().simple().to_string()[..10]
                ),
                batch_id: None,
                plugin_id: "__cluster_bootstrap__".to_string(),
                operation: ClusterTaskOperation::Bootstrap,
                idempotency_key: Some(format!(
                    "cluster-first-boot:{}:{}",
                    rt.backend.project_id, self.profile_name
                )),
                expected_patch_revision: Some(0),
                request_json: json!({ "default_plugins": default_plugins }),
            })
            .await;
        rt.trigger_task_worker();
        Ok(())
    }

    /// Attempt to reap exhausted expired tasks and execute at most one claimed cluster task.
    /// Returns `Ok(true)` if a task was claimed and executed, `Ok(false)` when queue is idle.
    pub async fn run_cluster_task_once(&self) -> Result<bool, String> {
        let Some(rt) = self.cluster_runtime() else {
            return Ok(false);
        };
        let cfg = &rt.backend.config;
        let _ = rt
            .backend
            .state
            .fail_exhausted_expired_tasks(
                cfg.task_max_attempts,
                "task lease expired after max attempts",
            )
            .await;

        let Some(task) = rt
            .backend
            .state
            .claim_next_task(
                &rt.backend.replica_id,
                cfg.task_lease_ttl_ms,
                cfg.task_max_attempts,
            )
            .await?
        else {
            return Ok(false);
        };

        // Spawn fenced lease renewer for the duration of this task.
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
        let renew_state = Arc::clone(&rt.backend.state);
        let renew_task_id = task.task_id.clone();
        let renew_replica = rt.backend.replica_id.clone();
        let renew_epoch = task.lease_epoch;
        let renew_ttl = cfg.task_lease_ttl_ms;
        let renew_every = cfg.task_lease_renew_interval.max(Duration::from_millis(50));
        let renewer = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(renew_every);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        match renew_state.renew_task_lease(&renew_task_id, &renew_replica, renew_epoch, renew_ttl).await {
                            Ok(true) => {}
                            Ok(false) | Err(_) => break,
                        }
                    }
                    _ = &mut stop_rx => break,
                }
            }
        });

        let exec_res = self.execute_claimed_cluster_task(&task, &rt).await;
        let _ = stop_tx.send(());
        let _ = renewer.await;

        match exec_res {
            Ok((target_rev, result_json, summary)) => {
                let _ = rt
                    .backend
                    .state
                    .append_task_log(
                        &task.task_id,
                        &rt.backend.replica_id,
                        task.lease_epoch,
                        &summary,
                    )
                    .await;
                let _ = rt
                    .backend
                    .state
                    .finish_task(&ClusterFinishTaskInput {
                        task_id: task.task_id.clone(),
                        replica_id: rt.backend.replica_id.clone(),
                        expected_epoch: task.lease_epoch,
                        final_status: ClusterTaskStatus::Succeeded,
                        target_desired_revision: Some(target_rev),
                        result_json: Some(result_json),
                        error_message: None,
                    })
                    .await;
                self.record_cluster_hub_log(
                    "info",
                    match task.operation {
                        ClusterTaskOperation::Install => "install",
                        ClusterTaskOperation::Update => "update",
                        ClusterTaskOperation::Rollback => "rollback",
                        ClusterTaskOperation::Uninstall => "uninstall",
                        ClusterTaskOperation::Bootstrap => "bootstrap",
                    },
                    Some(&task.plugin_id),
                    summary,
                )
                .await;
                let _ = self.reconcile_from_cluster_once().await;
                let snap = rt.readiness_snapshot();
                self.notify_cluster_hint(
                    target_rev,
                    snap.applied_trust_generation.max(1),
                    ClusterSyncHintKind::DesiredRevision,
                )
                .await;
            }
            Err(err) => {
                let clean = sanitize_cluster_error(&err);
                let _ = rt
                    .backend
                    .state
                    .append_task_log(
                        &task.task_id,
                        &rt.backend.replica_id,
                        task.lease_epoch,
                        &format!("Error: {clean}"),
                    )
                    .await;
                let _ = rt
                    .backend
                    .state
                    .finish_task(&ClusterFinishTaskInput {
                        task_id: task.task_id.clone(),
                        replica_id: rt.backend.replica_id.clone(),
                        expected_epoch: task.lease_epoch,
                        final_status: ClusterTaskStatus::Failed,
                        target_desired_revision: None,
                        result_json: None,
                        error_message: Some(clean.clone()),
                    })
                    .await;
                self.record_cluster_hub_log(
                    "error",
                    "task",
                    Some(&task.plugin_id),
                    format!("Cluster task '{}' failed: {clean}", task.task_id),
                )
                .await;
            }
        }
        Ok(true)
    }

    async fn execute_claimed_cluster_task(
        &self,
        task: &ClusterTaskRecord,
        rt: &super::ClusterPluginRuntime,
    ) -> Result<(i64, serde_json::Value, String), String> {
        match task.operation {
            ClusterTaskOperation::Install | ClusterTaskOperation::Update => {
                self.execute_cluster_install_or_update(task, rt).await
            }
            ClusterTaskOperation::Rollback => self.execute_cluster_rollback(task, rt).await,
            ClusterTaskOperation::Uninstall => self.execute_cluster_uninstall(task, rt).await,
            ClusterTaskOperation::Bootstrap => self.execute_cluster_bootstrap(task, rt).await,
        }
    }

    pub(super) async fn stage_and_verify_spec_for_cluster(
        &self,
        spec: &str,
        expected_sha256: Option<&str>,
    ) -> Result<VerifiedUploadPayload, String> {
        // Ensure local trusted_publishers.json reflects authoritative PG state before verification.
        let snap = self.cluster_load_snapshot().await?;
        let entries: Vec<agipkg::TrustedPublisherEntry> = snap
            .trusted_publishers
            .iter()
            .map(|p| agipkg::TrustedPublisherEntry {
                key_id: p.key_id.clone(),
                public_key_ed25519: p.public_key_ed25519.clone(),
                label: if p.label.trim().is_empty() {
                    None
                } else {
                    Some(p.label.clone())
                },
            })
            .collect();
        agipkg::TrustedPublisherStore::for_profile(&self.profile_dir).replace(&entries)?;
        let trusted_path = self.profile_dir.join("trusted_publishers.json");

        let (archive_bytes, source_label) = self.fetch_archive_bytes_for_cluster(spec).await?;
        if archive_bytes.is_empty() || archive_bytes.len() > MAX_CLUSTER_ARCHIVE_BYTES {
            return Err("plugin archive size out of bounds".into());
        }
        let archive_sha256 = agipkg::sha256(&archive_bytes);
        if let Some(exp) = expected_sha256 {
            if !exp.is_empty() && exp != archive_sha256 {
                return Err(format!(
                    "expected archive sha256 mismatch: expected {exp}, got {archive_sha256}"
                ));
            }
        }

        let staging_dir = self
            .profile_dir
            .join("staging")
            .join(format!("task-stage-{}", uuid::Uuid::new_v4().simple()));
        let mut guard = TempDirCleanup::new(staging_dir.clone());
        let bytes_for_verify = archive_bytes.clone();
        let dest = staging_dir.clone();
        let trusted_for_verify = trusted_path.clone();

        let (manifest, signer_key_id, dir_sha256) = tokio::task::spawn_blocking(move || {
            let verified = agipkg::verify(&bytes_for_verify, Some(&trusted_for_verify))?;
            let Some(signer) = verified.signer_key_id.clone() else {
                return Err("unsigned .agipkg rejected in Cloud mode".into());
            };
            if !verified.trusted {
                return Err(format!(
                    "untrusted publisher '{signer}' rejected in Cloud mode (accept_risk is forbidden)"
                ));
            }
            agipkg::extract(&bytes_for_verify, &dest, true)?;
            verify_package_entries(&dest, &verified.manifest)?;
            let dir_sha = compute_dir_sha256(&dest)?;
            Ok::<_, String>((verified.manifest, signer, dir_sha))
        })
        .await
        .map_err(|e| format!("cluster verify task failed: {e}"))??;

        let (_, trust) = self.read_candidate(&staging_dir)?;
        if !trust.portable || !trust.trusted {
            return Err("Cloud mode requires trusted signed .agipkg packages".into());
        }
        self.validate_package_runtime(&staging_dir, &manifest)
            .await?;
        guard.cleanup_now();

        Ok(VerifiedUploadPayload {
            archive_bytes,
            archive_sha256,
            dir_sha256,
            manifest,
            signer_key_id,
            source_label,
        })
    }

    async fn fetch_archive_bytes_for_cluster(
        &self,
        spec: &str,
    ) -> Result<(Vec<u8>, String), String> {
        let trimmed = spec.trim();
        if let Some(LocalPluginSource::Archive(path)) = resolve_local_source(trimmed)? {
            let bytes = tokio::task::spawn_blocking(move || read_local_archive_bounded(&path))
                .await
                .map_err(|e| format!("read local archive failed: {e}"))??;
            return Ok((bytes, format!("local:{trimmed}")));
        }
        if let Some(seed_dir) = self.seed_plugins_dir.read().ok().and_then(|g| g.clone()) {
            let bare_id = trimmed.split('@').next().unwrap_or(trimmed);
            if let Some(seed_path) = find_seed_archive(&seed_dir, bare_id) {
                let bytes =
                    tokio::task::spawn_blocking(move || read_local_archive_bounded(&seed_path))
                        .await
                        .map_err(|e| format!("read seed archive failed: {e}"))??;
                return Ok((bytes, "seed".to_string()));
            }
        }
        let host_snapshot = self.host_capabilities_snapshot();
        if let Some(remote) = self
            .market
            .resolve_remote_download_for_host(trimmed, None, Some(&host_snapshot))
            .await?
        {
            let bytes =
                download_remote_archive(&remote.url, remote.expected_sha256.as_deref()).await?;
            return Ok((bytes, remote.source_label));
        }
        Err(format!(
            "unable to resolve signed .agipkg for cluster install spec '{trimmed}'"
        ))
    }

    pub(super) async fn reserve_and_upload_artifact(
        &self,
        payload: &VerifiedUploadPayload,
        rt: &super::ClusterPluginRuntime,
    ) -> Result<Option<(String, i64)>, String> {
        let input = ClusterReserveArtifactInput {
            archive_sha256: payload.archive_sha256.clone(),
            dir_sha256: payload.dir_sha256.clone(),
            plugin_id: payload.manifest.id.clone(),
            version: payload.manifest.version.clone(),
            schema_version: payload.manifest.schema_version.clone(),
            runtime_kind: format!("{:?}", payload.manifest.runtime.kind).to_ascii_lowercase(),
            parallel: payload.manifest.runtime.parallel,
            signer_key_id: Some(payload.signer_key_id.clone()),
            package_trust_json: json!({
                "portable": true,
                "signer_key_id": payload.signer_key_id,
                "trusted": true,
                "risk_accepted": false,
                "curated": false,
            }),
            manifest_json: serde_json::to_value(&payload.manifest).map_err(|e| e.to_string())?,
            archive_bytes: payload.archive_bytes.len() as i64,
        };
        match rt.backend.state.reserve_artifact_generation(&input).await? {
            ClusterReserveArtifactOutcome::AlreadyActive(_) => Ok(None),
            ClusterReserveArtifactOutcome::MustUpload { record, .. } => {
                rt.backend
                    .blobs
                    .put_once_expected(
                        &payload.archive_sha256,
                        record.storage_generation,
                        payload.archive_bytes.clone(),
                    )
                    .await?;
                Ok(Some((
                    payload.archive_sha256.clone(),
                    record.storage_generation,
                )))
            }
        }
    }

    async fn execute_cluster_install_or_update(
        &self,
        task: &ClusterTaskRecord,
        rt: &super::ClusterPluginRuntime,
    ) -> Result<(i64, serde_json::Value, String), String> {
        let spec = task
            .request_json
            .get("spec")
            .and_then(|v| v.as_str())
            .unwrap_or(&task.plugin_id);
        let expected_sha = task
            .request_json
            .get("expected_sha256")
            .and_then(|v| v.as_str());
        let payload = self
            .stage_and_verify_spec_for_cluster(spec, expected_sha)
            .await?;
        let plugin_id = payload.manifest.id.clone();

        for _attempt in 0..MAX_COMMIT_RETRIES {
            let activate = self.reserve_and_upload_artifact(&payload, rt).await?;
            let snap = self.cluster_load_snapshot().await?;
            if let Some(exp) = task.expected_patch_revision {
                if snap.head.desired_revision != exp {
                    return Err(ERR_REVISION_CONFLICT.into());
                }
            }
            let existing_pkg = snap.packages.iter().find(|p| p.plugin_id == plugin_id);
            let (prev_arch, prev_dir, prev_ver, inst_id, parallel_rev) = match existing_pkg {
                Some(old) if old.current_archive_sha256 != payload.archive_sha256 => (
                    Some(old.current_archive_sha256.clone()),
                    Some(old.current_dir_sha256.clone()),
                    Some(old.current_version.clone()),
                    old.installation_id.clone(),
                    old.parallel_revision + 1,
                ),
                Some(old) => (
                    old.previous_archive_sha256.clone(),
                    old.previous_dir_sha256.clone(),
                    old.previous_version.clone(),
                    old.installation_id.clone(),
                    old.parallel_revision,
                ),
                None => (
                    None,
                    None,
                    None,
                    format!("inst-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]),
                    1,
                ),
            };
            let existing_row = snap.rows.iter().find(|r| r.row_id == plugin_id);
            let row = ClusterDesiredRowRecord {
                row_id: plugin_id.clone(),
                plugin_id: plugin_id.clone(),
                instance_key: None,
                source: ClusterRowSource::Installed,
                enabled: existing_row.map(|r| r.enabled).unwrap_or(true),
                config_json: existing_row
                    .map(|r| r.config_json.clone())
                    .unwrap_or_else(|| json!({})),
                config_revision: existing_row.map(|r| r.config_revision).unwrap_or(1),
                granted_permissions_json: existing_row
                    .and_then(|r| r.granted_permissions_json.clone()),
                updated_at_ms: now_millis(),
            };
            let desired_pkg = ClusterDesiredPackageRecord {
                plugin_id: plugin_id.clone(),
                installation_id: inst_id,
                parallel_revision: parallel_rev,
                current_archive_sha256: payload.archive_sha256.clone(),
                current_dir_sha256: payload.dir_sha256.clone(),
                current_version: payload.manifest.version.clone(),
                previous_archive_sha256: prev_arch,
                previous_dir_sha256: prev_dir,
                previous_version: prev_ver,
                source: payload.source_label.clone(),
                unavailable_optional_json: json!([]),
                updated_at_ms: now_millis(),
            };
            let mutation = ClusterDesiredMutation {
                expected_desired_revision: snap.head.desired_revision,
                artifact_gc_grace_ms: rt.backend.config.artifact_gc_grace_ms,
                activate_artifacts: activate.into_iter().collect(),
                upsert_packages: vec![desired_pkg],
                upsert_rows: vec![row],
                ..Default::default()
            };
            match rt.backend.state.commit_desired_mutation(&mutation).await? {
                ClusterCommitOutcome::Committed(head) => {
                    let summary = format!(
                        "Installed '{}' v{} at desired_revision {}",
                        plugin_id, payload.manifest.version, head.desired_revision
                    );
                    return Ok((
                        head.desired_revision,
                        json!({
                            "plugin_id": plugin_id,
                            "version": payload.manifest.version,
                            "desired_revision": head.desired_revision,
                            "needs_reload": true,
                        }),
                        summary,
                    ));
                }
                ClusterCommitOutcome::RevisionConflict { .. }
                | ClusterCommitOutcome::ArtifactGenerationPreempted { .. } => continue,
            }
        }
        Err("cluster install commit retries exhausted".into())
    }
}

pub(super) async fn run_cluster_task_worker_loop(pm: Arc<PluginManager>) {
    let Some(rt) = pm.cluster_runtime() else {
        return;
    };
    let poll_interval = rt
        .backend
        .config
        .task_poll_interval
        .max(Duration::from_millis(50));
    let mut shutdown_rx = rt.shutdown.subscribe();

    loop {
        if *shutdown_rx.borrow() {
            return;
        }
        loop {
            if *shutdown_rx.borrow() {
                return;
            }
            match pm.run_cluster_task_once().await {
                Ok(true) => continue,
                Ok(false) => break,
                Err(err) => {
                    tracing::warn!(error = %err, "cluster plugin task worker poll failed");
                    break;
                }
            }
        }
        tokio::select! {
            _ = rt.task_wake.notified() => {}
            _ = tokio::time::sleep(poll_interval) => {}
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    return;
                }
            }
        }
    }
}
