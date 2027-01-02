//! Cluster rollback, data-retaining uninstall and single-replica first-boot bootstrap.

use agistack_runtime::manifest::PERM_UI_NOTIFY;
use serde_json::{json, Value};

use super::control_plane::package_declares_notifications;
use super::now_millis;
use super::task_worker::MAX_COMMIT_RETRIES;
use crate::agipkg;
use crate::cluster_backend::{
    ClusterArtifactGcState, ClusterBootstrapStatus, ClusterCommitOutcome, ClusterDesiredMutation,
    ClusterDesiredPackageRecord, ClusterEnqueueTaskInput, ClusterTaskOperation, ClusterTaskRecord,
};
use crate::lifecycle::permissions::declares_notifications;
use crate::manager::PluginManager;

impl PluginManager {
    pub(crate) async fn enqueue_cluster_bootstrap_task(
        &self,
        default_plugins: &[String],
    ) -> Result<(), String> {
        let Some(rt) = self.cluster_runtime() else {
            return Ok(());
        };
        // Rely on `idx_plugin_tasks_active_plugin` (`plugin_id = '__cluster_bootstrap__'`)
        // for single-flight active deduplication without permanently pinning a one-shot
        // `idempotency_key` so explicit retries after transient failure can enqueue cleanly (I3).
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
                idempotency_key: None,
                expected_patch_revision: Some(0),
                request_json: json!({ "default_plugins": default_plugins }),
            })
            .await;
        rt.trigger_task_worker();
        Ok(())
    }

    pub(super) async fn execute_cluster_rollback(
        &self,
        task: &ClusterTaskRecord,
        rt: &super::ClusterPluginRuntime,
    ) -> Result<(i64, serde_json::Value, String), String> {
        let plugin_id = &task.plugin_id;
        let expected_release = task
            .request_json
            .get("expected_release")
            .and_then(|v| v.as_i64())
            .filter(|revision| *revision > 0)
            .ok_or("invalid rollback revision")?;

        for _attempt in 0..MAX_COMMIT_RETRIES {
            let snap = self.cluster_load_snapshot().await?;
            super::components::standalone(&snap, plugin_id)?;
            let pkg = snap
                .packages
                .iter()
                .find(|p| p.plugin_id == *plugin_id)
                .ok_or_else(|| format!("plugin '{plugin_id}' is not installed"))?;
            if task.request_json["expected_installation"] != pkg.installation_id
                || pkg.parallel_revision != expected_release
            {
                return Err(format!(
                    "rollback release mismatch for '{plugin_id}': expected {expected_release}, current {}",
                    pkg.parallel_revision
                ));
            }
            let (Some(prev_arch), Some(prev_dir), Some(prev_ver)) = (
                pkg.previous_archive_sha256.clone(),
                pkg.previous_dir_sha256.clone(),
                pkg.previous_version.clone(),
            ) else {
                return Err(format!(
                    "plugin '{plugin_id}' has no previous release to roll back to"
                ));
            };

            // Re-verify previous archive against CURRENT `plugin_trusted_publishers` so a revoked
            // publisher can NEVER be resurrected via rollback!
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

            let prev_art = rt
                .backend
                .state
                .get_artifact(&prev_arch)
                .await?
                .ok_or_else(|| format!("rollback artifact '{prev_arch}' not found"))?;
            if prev_art.gc_state != ClusterArtifactGcState::Active {
                return Err("rollback artifact is no longer active".into());
            }
            let prev_bytes = rt
                .backend
                .blobs
                .get_verified(&prev_arch, prev_art.storage_generation)
                .await?;
            let prev_sha_check = agipkg::sha256(&prev_bytes);
            if prev_sha_check != prev_arch {
                return Err("rollback artifact SHA-256 verification failed".into());
            }
            let trusted_for_verify = trusted_path.clone();
            let mut verified = tokio::task::spawn_blocking(move || {
                agipkg::verify(&prev_bytes, Some(&trusted_for_verify))
            })
            .await
            .map_err(|e| format!("rollback verification failed: {e}"))??;
            if verified.signer_key_id.is_none() || !verified.trusted {
                return Err(
                    "rollback rejected: previous package publisher is no longer trusted".into(),
                );
            }

            if verified.manifest.id != *plugin_id
                || verified.manifest.version != prev_ver
                || prev_art.dir_sha256 != prev_dir
            {
                return Err("rollback identity mismatch".into());
            }
            let children = agipkg::automations::take_components(&mut verified)?;
            if !children.is_empty() {
                self.check_envelope_transition(
                    pkg,
                    verified
                        .signer_key_id
                        .as_deref()
                        .ok_or("missing publisher")?,
                    &prev_ver,
                    &prev_dir,
                    true,
                )
                .await?;
            }
            let trust = agipkg::PackageTrust {
                portable: true,
                trusted: true,
                signer_key_id: verified.signer_key_id,
                risk_accepted: false,
                curated: false,
            };
            self.market()
                .check_official_release(&verified.manifest, &trust, true)?;
            let row = self
                .cluster_replacement_row(
                    &snap,
                    pkg,
                    task,
                    super::delivery::Replacement {
                        manifest: &verified.manifest,
                        trust: &trust,
                        binding: None,
                    },
                )
                .await?;
            self.check_cluster_parallel_slots(pkg, &verified.manifest, &prev_dir)
                .await?;
            // A rollback never creates notification consent. Only carry an
            // explicit grant across two releases which both declare it.
            let mut upsert_rows = vec![row];
            let retain_notifications = declares_notifications(&verified.manifest)
                && package_declares_notifications(rt, pkg).await?;
            if !retain_notifications {
                for mut row in snap
                    .rows
                    .iter()
                    .filter(|row| row.plugin_id == *plugin_id && row.row_id != *plugin_id)
                    .cloned()
                {
                    let Some(grants) = row
                        .granted_permissions_json
                        .as_mut()
                        .and_then(Value::as_array_mut)
                    else {
                        continue;
                    };
                    let count = grants.len();
                    grants.retain(|p| p != PERM_UI_NOTIFY);
                    if grants.len() != count {
                        row.updated_at_ms = now_millis();
                        upsert_rows.push(row);
                    }
                }
            }

            // Swap current <-> previous at a NEW monotonic `desired_revision + 1`!
            let swapped = ClusterDesiredPackageRecord {
                plugin_id: pkg.plugin_id.clone(),
                installation_id: pkg.installation_id.clone(),
                parallel_revision: pkg
                    .parallel_revision
                    .checked_add(1)
                    .ok_or("release revision overflow")?,
                current_archive_sha256: prev_arch,
                current_dir_sha256: prev_dir,
                current_version: prev_ver.clone(),
                previous_archive_sha256: Some(pkg.current_archive_sha256.clone()),
                previous_dir_sha256: Some(pkg.current_dir_sha256.clone()),
                previous_version: Some(pkg.current_version.clone()),
                source: pkg.source.clone(),
                unavailable_optional_json: pkg.unavailable_optional_json.clone(),
                updated_at_ms: now_millis(),
            };
            let mut mutation = ClusterDesiredMutation {
                expected_desired_revision: snap.head.desired_revision,
                artifact_gc_grace_ms: rt.backend.config.artifact_gc_grace_ms,
                upsert_packages: vec![swapped],
                upsert_rows,
                ..Default::default()
            };
            let members = self
                .include_components(&snap, task, &children, &mut mutation)
                .await?;
            self.finish_release_batch(
                &snap,
                &mut mutation,
                &members.iter().collect::<Vec<_>>(),
                Some(&verified.manifest),
            )
            .await?;
            match rt.backend.state.commit_desired_mutation(&mutation).await? {
                ClusterCommitOutcome::Committed(head) => {
                    let summary = format!(
                        "Rolled back '{}' to v{} at desired_revision {}",
                        plugin_id, prev_ver, head.desired_revision
                    );
                    return Ok((
                        head.desired_revision,
                        json!({
                            "plugin_id": plugin_id,
                            "version": prev_ver,
                            "desired_revision": head.desired_revision,
                            "needs_reload": true,
                        }),
                        summary,
                    ));
                }
                ClusterCommitOutcome::RevisionConflict { .. } => continue,
                ClusterCommitOutcome::ArtifactGenerationPreempted { .. } => {
                    return Err("rollback artifact preempted".into());
                }
            }
        }
        Err("cluster rollback commit retries exhausted".into())
    }

    pub(super) async fn execute_cluster_uninstall(
        &self,
        task: &ClusterTaskRecord,
        rt: &super::ClusterPluginRuntime,
    ) -> Result<(i64, serde_json::Value, String), String> {
        let plugin_id = &task.plugin_id;
        let atomic = rt.backend.state.atomic_retirement();
        if self
            .kernel
            .storage_port()
            .map_err(|e| e.to_string())?
            .requires_cluster_retirement()
            != atomic
            || self
                .kernel
                .secret_port()
                .is_some_and(|s| s.requires_cluster_retirement() != atomic)
        {
            return Err("plugin_manager/shared_storage_retirement_requires_coordination".into());
        }

        for _attempt in 0..MAX_COMMIT_RETRIES {
            let snap = self.cluster_load_snapshot().await?;
            super::components::standalone(&snap, plugin_id)?;
            let Some(pkg) = snap.packages.iter().find(|p| p.plugin_id == *plugin_id) else {
                return Err(format!("plugin '{plugin_id}' is not installed"));
            };
            if task.request_json["expected_installation"] != pkg.installation_id
                || task.request_json["expected_release"].as_i64() != Some(pkg.parallel_revision)
            {
                return Err("plugin_manager/retirement_conflict".into());
            }
            if snap
                .rows
                .iter()
                .any(|r| r.plugin_id == *plugin_id && r.row_id != *plugin_id)
            {
                return Err("plugin_manager/row_conflict".into());
            }
            self.cluster_toggle_scope(&snap, plugin_id, false, false)
                .await?;
            // The worker may be a revision behind the desired state. Always use
            // the artifact identified by this CAS, including on each retry.
            let manifest = if atomic {
                let art = rt
                    .backend
                    .state
                    .get_artifact(&pkg.current_archive_sha256)
                    .await?
                    .ok_or("plugin_manager/retirement_conflict")?;
                let manifest =
                    serde_json::from_value::<agistack_runtime::PluginManifestV2>(art.manifest_json)
                        .map_err(|_| "plugin_manager/retirement_conflict")?;
                if manifest.id != *plugin_id || manifest.version != pkg.current_version {
                    return Err("plugin_manager/retirement_conflict".into());
                }
                Some(manifest)
            } else {
                self.manifest_for(plugin_id)
            };
            let mutation = ClusterDesiredMutation {
                expected_desired_revision: snap.head.desired_revision,
                artifact_gc_grace_ms: rt.backend.config.artifact_gc_grace_ms,
                upsert_packages: if plugin_id == agipkg::automations::ID {
                    super::components::detach(&snap)?
                } else {
                    Vec::new()
                },
                delete_packages: vec![plugin_id.clone()],
                delete_rows: vec![plugin_id.clone()],
                delete_compat_exemptions: vec![plugin_id.clone()],
                retire_scoped_keys: manifest
                    .as_ref()
                    .filter(|_| atomic)
                    .map(|m| self.scoped_config_secret_keys(m).into_iter().collect()),
                ..Default::default()
            };
            match rt.backend.state.commit_desired_mutation(&mutation).await? {
                ClusterCommitOutcome::Committed(head) => {
                    // Only isolated, non-shared adapters may use port-based
                    // cleanup. Cloud vault cleanup already committed with CAS.
                    if !atomic {
                        if let Some(manifest) = &manifest {
                            self.purge_scoped_config_secrets_for_resource(plugin_id, manifest)
                                .await;
                        }
                        if rt
                            .backend
                            .state
                            .count_other_profile_references(plugin_id)
                            .await?
                            == 0
                        {
                            if let Some(manifest) = &manifest {
                                self.purge_config_secrets(plugin_id, manifest).await;
                            }
                            if let Some(secrets) = self.kernel.secret_port() {
                                secrets
                                    .purge_plugin(plugin_id)
                                    .await
                                    .map_err(|e| e.to_string())?;
                            }
                        }
                    }
                    let summary = format!(
                        "Uninstalled '{}' at desired_revision {} (business data retained)",
                        plugin_id, head.desired_revision
                    );
                    return Ok((
                        head.desired_revision,
                        json!({
                            "plugin_id": plugin_id,
                            "desired_revision": head.desired_revision,
                            "shared_purged": false,
                            "needs_reload": true,
                        }),
                        summary,
                    ));
                }
                ClusterCommitOutcome::RevisionConflict { .. } => continue,
                ClusterCommitOutcome::ArtifactGenerationPreempted { .. } => {
                    return Err("uninstall preempted".into());
                }
            }
        }
        Err("cluster uninstall commit retries exhausted".into())
    }

    pub(super) async fn execute_cluster_bootstrap(
        &self,
        task: &ClusterTaskRecord,
        rt: &super::ClusterPluginRuntime,
    ) -> Result<(i64, serde_json::Value, String), String> {
        let snap = self.cluster_load_snapshot().await?;
        if snap.head.desired_revision > 0
            || snap.head.bootstrap_status == ClusterBootstrapStatus::Completed
        {
            return Ok((
                snap.head.desired_revision,
                json!({ "already_bootstrapped": true }),
                "Cluster bootstrap already completed".into(),
            ));
        }

        let specs: Vec<String> = task
            .request_json
            .get("default_plugins")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();

        let mut releases = Vec::new();
        let mut mutation = ClusterDesiredMutation {
            expected_desired_revision: snap.head.desired_revision,
            bootstrap_status: Some(ClusterBootstrapStatus::Completed),
            prevent_retained_reclaim: true,
            ..Default::default()
        };
        for spec in &specs {
            let payload = self.stage_and_verify_spec_for_cluster(spec, None).await?;
            if snap.head.trust_generation != payload.trust_generation {
                return Err("publisher trust changed during bootstrap".into());
            }
            mutation.upsert_packages.push(payload.desired(None)?);
            mutation.upsert_rows.push(payload.initial_row());
            releases.extend(
                self.include_components(&snap, task, &payload.children, &mut mutation)
                    .await?,
            );
            releases.push(payload);
        }
        let installed: Vec<_> = releases.iter().map(|p| &p.manifest.id).collect();
        mutation.bootstrap_meta_json = Some(json!({
            "provisioned_by": rt.backend.replica_id,
            "installed_plugins": installed,
        }));
        self.finish_release_batch(
            &snap,
            &mut mutation,
            &releases.iter().collect::<Vec<_>>(),
            None,
        )
        .await?;
        match rt.backend.state.commit_desired_mutation(&mutation).await? {
            ClusterCommitOutcome::Committed(head) => Ok((
                head.desired_revision,
                json!({ "installed_plugins": installed, "desired_revision": head.desired_revision }),
                format!(
                    "Bootstrapped {} default plugin(s) at desired_revision {}",
                    installed.len(),
                    head.desired_revision
                ),
            )),
            ClusterCommitOutcome::RevisionConflict { current_revision } => Ok((
                current_revision,
                json!({ "already_bootstrapped": true }),
                "Cluster bootstrap already committed by peer replica".into(),
            )),
            ClusterCommitOutcome::ArtifactGenerationPreempted { .. } => {
                Err("bootstrap artifact generation preempted".into())
            }
        }
    }
}
