//! Cluster FIFO task worker executing `Install`, `Update`, `Rollback`, `Uninstall`, and
//! single-replica first-boot `Bootstrap` tasks across replicas with fenced PG leases,
//! TX0 -> S3 -> TX1 generation fencing, current-publisher rollback verification, and
//! Engineering Call #1 safe shared KV/secret uninstall cleanup.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::sync::oneshot;

use super::install_review::{notification_choice, notification_grants, update_basis, Expected};
use super::{now_millis, sanitize_cluster_error};
use crate::agipkg;
use crate::cluster_backend::{
    ClusterCommitOutcome, ClusterDesiredMutation, ClusterDesiredPackageRecord,
    ClusterDesiredRowRecord, ClusterFinishTaskInput, ClusterReserveArtifactInput,
    ClusterReserveArtifactOutcome, ClusterRowSource, ClusterSyncHintKind, ClusterTaskOperation,
    ClusterTaskRecord, ClusterTaskStatus, ERR_REVISION_CONFLICT, MAX_CLUSTER_ARCHIVE_BYTES,
};
use crate::diagnostics::compute_dir_sha256;
use crate::lifecycle::install::{
    read_local_archive_bounded, resolve_local_source, LocalPluginSource, TempDirCleanup,
};
use crate::manager::PluginManager;
use crate::manifest::{verify_package_entries, CompatibilityState, SemVer};
use crate::market_download::download_remote_archive;

pub(super) const MAX_COMMIT_RETRIES: usize = 4;

pub(super) struct VerifiedUploadPayload {
    pub(super) archive_bytes: Vec<u8>,
    pub(super) archive_sha256: String,
    pub(super) dir_sha256: String,
    pub(super) manifest: agistack_runtime::PluginManifestV2,
    pub(super) signer_key_id: String,
    pub(super) binding: String,
    pub(super) trust: agipkg::PackageTrust,
    pub(super) source_label: String,
    trust_generation: i64,
}

impl PluginManager {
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
        // If `renew_task_lease` returns `Ok(false)` (lease preempted), signal `lease_lost_tx`
        // so execution aborts immediately instead of racing with the successor worker (M3).
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
        let (lease_lost_tx, lease_lost_rx) = oneshot::channel::<()>();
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
            let mut lost_tx = Some(lease_lost_tx);
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        match renew_state.renew_task_lease(&renew_task_id, &renew_replica, renew_epoch, renew_ttl).await {
                            Ok(true) => {}
                            Ok(false) => {
                                if let Some(tx) = lost_tx.take() {
                                    let _ = tx.send(());
                                }
                                break;
                            }
                            Err(err) => {
                                tracing::warn!(
                                    task_id = %renew_task_id,
                                    epoch = renew_epoch,
                                    error = %err,
                                    "transient error renewing cluster task lease; retrying on next tick"
                                );
                            }
                        }
                    }
                    _ = &mut stop_rx => break,
                }
            }
        });

        enum TaskOutcome {
            LeasePreempted,
            Finished(Result<(i64, serde_json::Value, String), String>),
        }
        let wait_lease_lost = async move {
            if lease_lost_rx.await.is_ok() {
                return;
            }
            std::future::pending::<()>().await;
        };
        let outcome = tokio::select! {
            biased;
            _ = wait_lease_lost => TaskOutcome::LeasePreempted,
            // Lifecycle validation and replica catch-up both own large
            // manifests. Keep their futures off the caller's stack.
            res = Box::pin(self.execute_claimed_cluster_task(&task, &rt)) => TaskOutcome::Finished(res),
        };
        let _ = stop_tx.send(());
        let _ = renewer.await;

        let exec_res = match outcome {
            TaskOutcome::LeasePreempted => {
                tracing::warn!(
                    task_id = %task.task_id,
                    plugin_id = %task.plugin_id,
                    epoch = task.lease_epoch,
                    "aborted cluster task immediately after lease preemption"
                );
                return Ok(true);
            }
            TaskOutcome::Finished(res) => res,
        };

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
                let _ = Box::pin(self.reconcile_from_cluster_once()).await;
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
                // [I3] Persist bootstrap failure on `plugin_cluster_head` while desired_revision == 0
                // so replicas remain fail-closed (`503 degraded`) instead of marking ready with 0 plugins.
                if task.operation == ClusterTaskOperation::Bootstrap {
                    if let Ok(Some(updated_head)) = rt
                        .backend
                        .state
                        .set_bootstrap_status(
                            crate::cluster_backend::ClusterBootstrapStatus::Failed,
                            json!({
                                "error": clean,
                                "task_id": task.task_id,
                            }),
                        )
                        .await
                    {
                        let _ = Box::pin(self.reconcile_from_cluster_once()).await;
                        self.notify_cluster_hint(
                            updated_head.desired_revision,
                            updated_head.trust_generation.max(1),
                            ClusterSyncHintKind::DesiredRevision,
                        )
                        .await;
                    }
                }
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
        self.stage_and_verify_spec_for_cluster_op(
            spec,
            expected_sha256.map_or(Expected::Unpinned, Expected::Archive),
            false,
            None,
        )
        .await
    }

    async fn stage_and_verify_spec_for_cluster_op(
        &self,
        spec: &str,
        expected: Expected<'_>,
        is_update: bool,
        member: Option<&str>,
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

        let (archive_bytes, source_label) = if let Some(id) = member {
            let path = std::path::PathBuf::from(spec);
            let profile = self.profile_dir.clone();
            let id = id.to_string();
            let bytes = tokio::task::spawn_blocking(move || {
                agipkg::bundle::read_member(&path, &profile, &id)
            })
            .await
            .map_err(|e| format!("read cluster bundle failed: {e}"))??;
            (bytes, "seed".to_owned())
        } else {
            self.fetch_archive_bytes_for_cluster(spec, is_update)
                .await?
        };
        if archive_bytes.is_empty() || archive_bytes.len() > MAX_CLUSTER_ARCHIVE_BYTES {
            return Err("plugin archive size out of bounds".into());
        }
        let archive_sha256 = agipkg::sha256(&archive_bytes);
        if matches!(expected, Expected::Archive(exp) if exp != archive_sha256) {
            return Err("expected archive sha256 mismatch".into());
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
        self.market()
            .check_official_release(&manifest, &trust, true)?;
        if !trust.portable || !trust.trusted {
            return Err("Cloud mode requires trusted signed .agipkg packages".into());
        }
        let dir = staging_dir.clone();
        let (trust, binding) = tokio::task::spawn_blocking(move || {
            trust.binding(&dir).map(|binding| (trust, binding))
        })
        .await
        .map_err(|e| format!("cluster package inspection failed: {e}"))??;
        if matches!(expected, Expected::Binding(v) if v != binding) {
            return Err("package or publisher trust changed since inspection".into());
        }
        self.validate_package_runtime(&staging_dir, &manifest)
            .await?;
        guard.cleanup_now();

        Ok(VerifiedUploadPayload {
            binding,
            trust,
            trust_generation: snap.head.trust_generation,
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
        is_update: bool,
    ) -> Result<(Vec<u8>, String), String> {
        let trimmed = spec.trim();
        if let Some(LocalPluginSource::Archive(path)) = resolve_local_source(trimmed)? {
            let bytes = tokio::task::spawn_blocking(move || read_local_archive_bounded(&path))
                .await
                .map_err(|e| format!("read local archive failed: {e}"))??;
            return Ok((bytes, format!("local:{trimmed}")));
        }
        let (bare_id, requested_ver) = match trimmed.split_once('@') {
            Some((id, ver)) if !id.is_empty() && !ver.trim().is_empty() => (id, Some(ver.trim())),
            _ => (trimmed, None),
        };
        // [I4] Only reuse `--seed-plugins-dir` when:
        // - not an unpinned market Update (so `Update` never silently reinstalls an older seed), AND
        // - if `spec` pinned `@<version>`, the seed archive's verified manifest version equals it.
        if !(is_update && requested_ver.is_none()) {
            if let Some(seed_dir) = self.seed_plugins_dir.read().ok().and_then(|g| g.clone()) {
                let candidate_path = if let Some(v) = requested_ver {
                    let exact = seed_dir.join(format!("{bare_id}-{v}.agipkg"));
                    exact.is_file().then_some(exact)
                } else {
                    self.select_seed(Some(&seed_dir), bare_id).await?
                };
                if let Some(seed_path) = candidate_path {
                    let expected_v = requested_ver.map(str::to_owned);
                    let matched =
                        tokio::task::spawn_blocking(move || -> Result<Option<Vec<u8>>, String> {
                            let bytes = read_local_archive_bounded(&seed_path)?;
                            if let Some(want) = expected_v.as_deref() {
                                let verified = agipkg::verify(&bytes, None)?;
                                if verified.manifest.version != want {
                                    return Ok(None);
                                }
                            }
                            Ok(Some(bytes))
                        })
                        .await
                        .map_err(|e| format!("read seed archive failed: {e}"))??;
                    if let Some(bytes) = matched {
                        return Ok((bytes, "seed".to_string()));
                    }
                }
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
        if self.external_plugins_disabled() {
            return Err("external plugins disabled".into());
        }
        let is_update = task.operation == ClusterTaskOperation::Update;
        let spec = task
            .request_json
            .get("spec")
            .and_then(|v| v.as_str())
            .unwrap_or(&task.plugin_id);
        let expected = Expected::from_task(&task.request_json)?;
        let choice = notification_choice(&task.request_json, expected)?;
        let allow_incompatible = task
            .request_json
            .get("allow_incompatible")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let allow_downgrade = task
            .request_json
            .get("allow_downgrade")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let force = task
            .request_json
            .get("force")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        // A reviewed update pins the extracted, trust-bound directory. Only an
        // unreviewed request can carry an archive digest here.
        let reviewed = task
            .request_json
            .get("review")
            .is_some_and(|v| !v.is_null());
        let member = task.request_json["bundle_member"].as_str();
        let payload = self
            .stage_and_verify_spec_for_cluster_op(spec, expected, is_update, member)
            .await?;
        if reviewed
            && (!is_update
                || allow_incompatible
                || allow_downgrade
                || force
                || !matches!(expected, Expected::Binding(v) if v == payload.binding))
        {
            return Err("cluster update changed, review again".into());
        }
        let plugin_id = payload.manifest.id.clone();

        // [I4] Enforce exact target plugin_id on Update tasks.
        let only_missing = task.request_json["only_missing"] == true;
        if (is_update || only_missing) && plugin_id != task.plugin_id {
            return Err(format!(
                "update archive plugin_id '{plugin_id}' does not match target '{}'",
                task.plugin_id
            ));
        }
        // [I4] Enforce host compatibility unless explicitly allowed or exempted.
        let compat = self.evaluate_manifest_compat(&payload.manifest);
        if compat.state == CompatibilityState::Incompatible && !allow_incompatible {
            return Err(format!(
                "plugin '{}' v{} is incompatible with host: {}",
                plugin_id,
                payload.manifest.version,
                compat.reason.as_deref().unwrap_or("incompatible host API")
            ));
        }

        for _attempt in 0..MAX_COMMIT_RETRIES {
            let snap = self.cluster_load_snapshot().await?;
            if snap.head.trust_generation != payload.trust_generation {
                return Err("publisher trust changed during installation".into());
            }
            if let Some(exp) = task.expected_patch_revision {
                if snap.head.desired_revision != exp {
                    return Err(ERR_REVISION_CONFLICT.into());
                }
            }
            if let Some(basis) = task.request_json.get("review_basis") {
                if *basis != update_basis(&snap, &plugin_id)? {
                    return Err("reviewed installation changed, preview again".into());
                }
            }
            let existing_pkg = snap.packages.iter().find(|p| p.plugin_id == plugin_id);
            if is_update
                && !existing_pkg.is_some_and(|pkg| {
                    task.request_json["expected_installation"] == pkg.installation_id
                        && task.request_json["expected_release"].as_i64()
                            == Some(pkg.parallel_revision)
                })
            {
                return Err("plugin_manager/retirement_conflict".into());
            }
            let mut replacement = None;
            if only_missing && existing_pkg.is_some() {
                return Ok((
                    snap.head.desired_revision,
                    json!({"plugin_id":plugin_id,"desired_revision":snap.head.desired_revision,"needs_reload":false}),
                    format!("Skipped already installed plugin '{plugin_id}'"),
                ));
            }
            let existing_row = snap.rows.iter().find(|r| r.row_id == plugin_id);
            let previous = existing_row.and_then(|r| r.granted_permissions_json.as_ref());
            let grants =
                notification_grants(rt, existing_pkg, &payload.manifest, previous, choice).await?;
            if let Some(old) = existing_pkg {
                // [I4] Enforce downgrade & idempotent up-to-date guards matching local install.rs.
                if old.current_archive_sha256 == payload.archive_sha256
                    && !force
                    && grants.as_ref() == previous
                {
                    let summary = format!(
                        "'{}' v{} is already up to date",
                        plugin_id, payload.manifest.version
                    );
                    return Ok((
                        snap.head.desired_revision,
                        json!({
                            "plugin_id": plugin_id,
                            "version": payload.manifest.version,
                            "desired_revision": snap.head.desired_revision,
                            "needs_reload": false,
                        }),
                        summary,
                    ));
                }
                if !allow_downgrade {
                    if let (Ok(target_sv), Ok(cur_sv)) = (
                        SemVer::parse(&payload.manifest.version),
                        SemVer::parse(&old.current_version),
                    ) {
                        if target_sv < cur_sv {
                            return Err(format!(
                                "version downgrade rejected for '{}': v{} -> v{} (pass allow_downgrade=true to roll back)",
                                plugin_id, old.current_version, payload.manifest.version
                            ));
                        }
                    }
                }
                replacement = Some(
                    self.cluster_replacement_row(
                        &snap,
                        old,
                        task,
                        super::delivery::Replacement {
                            manifest: &payload.manifest,
                            trust: &payload.trust,
                            binding: Some(&payload.binding),
                        },
                    )
                    .await?,
                );
                self.check_cluster_parallel_slots(old, &payload.manifest, &payload.dir_sha256)
                    .await?;
            }

            let activate = self.reserve_and_upload_artifact(&payload, rt).await?;
            let (prev_arch, prev_dir, prev_ver, inst_id, parallel_rev) = match existing_pkg {
                Some(old) if old.current_archive_sha256 != payload.archive_sha256 => (
                    Some(old.current_archive_sha256.clone()),
                    Some(old.current_dir_sha256.clone()),
                    Some(old.current_version.clone()),
                    old.installation_id.clone(),
                    old.parallel_revision
                        .checked_add(1)
                        .ok_or("release revision overflow")?,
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
                    format!("inst-{}", uuid::Uuid::new_v4().simple()),
                    1,
                ),
            };
            let row = replacement.unwrap_or_else(|| ClusterDesiredRowRecord {
                row_id: plugin_id.clone(),
                plugin_id: plugin_id.clone(),
                instance_key: None,
                source: ClusterRowSource::Installed,
                enabled: existing_row.map(|r| r.enabled).unwrap_or(true),
                config_json: existing_row
                    .map(|r| r.config_json.clone())
                    .unwrap_or_else(|| json!({})),
                config_revision: existing_row.map(|r| r.config_revision).unwrap_or(1),
                granted_permissions_json: grants,
                updated_at_ms: now_millis(),
            });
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
                prevent_retained_reclaim: only_missing,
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
