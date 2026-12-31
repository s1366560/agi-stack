//! Cluster task operations for `Rollback`, `Uninstall` (Engineering Call #1 safe shared
//! KV/secret cleanup), and single-replica first-boot `Bootstrap`.

use agistack_runtime::manifest::PERM_UI_NOTIFY;
use serde_json::{json, Value};

use super::control_plane::package_declares_notifications;
use super::now_millis;
use super::task_worker::MAX_COMMIT_RETRIES;
use crate::agipkg;
use crate::cluster_backend::{
    ClusterArtifactGcState, ClusterBootstrapStatus, ClusterCommitOutcome, ClusterDesiredMutation,
    ClusterDesiredPackageRecord, ClusterDesiredRowRecord, ClusterRowSource, ClusterTaskRecord,
};
use crate::lifecycle::permissions::declares_notifications;
use crate::manager::PluginManager;

impl PluginManager {
    pub(super) async fn execute_cluster_rollback(
        &self,
        task: &ClusterTaskRecord,
        rt: &super::ClusterPluginRuntime,
    ) -> Result<(i64, serde_json::Value, String), String> {
        let plugin_id = &task.plugin_id;
        let expected_release = task
            .request_json
            .get("expected_release")
            .and_then(|v| v.as_i64());

        for _attempt in 0..MAX_COMMIT_RETRIES {
            let snap = self.cluster_load_snapshot().await?;
            let pkg = snap
                .packages
                .iter()
                .find(|p| p.plugin_id == *plugin_id)
                .ok_or_else(|| format!("plugin '{plugin_id}' is not installed"))?;
            if let Some(exp_rel) = expected_release {
                if exp_rel > 0 && pkg.parallel_revision != exp_rel {
                    return Err(format!(
                        "rollback release mismatch for '{plugin_id}': expected {exp_rel}, current {}",
                        pkg.parallel_revision
                    ));
                }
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
            let verified = tokio::task::spawn_blocking(move || {
                agipkg::verify(&prev_bytes, Some(&trusted_for_verify))
            })
            .await
            .map_err(|e| format!("rollback verification failed: {e}"))??;
            if verified.signer_key_id.is_none() || !verified.trusted {
                return Err(
                    "rollback rejected: previous package publisher is no longer trusted".into(),
                );
            }

            // A rollback never creates notification consent. Only carry an
            // explicit grant across two releases which both declare it.
            let mut upsert_rows = Vec::new();
            let retain_notifications = declares_notifications(&verified.manifest)
                && package_declares_notifications(rt, pkg).await?;
            if !retain_notifications {
                for mut row in snap
                    .rows
                    .into_iter()
                    .filter(|row| row.plugin_id == *plugin_id)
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
                parallel_revision: pkg.parallel_revision + 1,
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
            let mutation = ClusterDesiredMutation {
                expected_desired_revision: snap.head.desired_revision,
                artifact_gc_grace_ms: rt.backend.config.artifact_gc_grace_ms,
                upsert_packages: vec![swapped],
                upsert_rows,
                ..Default::default()
            };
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
        let mut manifest_opt = self.manifest_for(plugin_id);

        for _attempt in 0..MAX_COMMIT_RETRIES {
            let snap = self.cluster_load_snapshot().await?;
            let Some(pkg) = snap.packages.iter().find(|p| p.plugin_id == *plugin_id) else {
                return Err(format!("plugin '{plugin_id}' is not installed"));
            };
            if snap
                .rows
                .iter()
                .any(|r| r.plugin_id == *plugin_id && r.row_id != *plugin_id)
            {
                return Err("plugin_manager/row_conflict".into());
            }
            if manifest_opt.is_none() {
                if let Ok(Some(art)) = rt
                    .backend
                    .state
                    .get_artifact(&pkg.current_archive_sha256)
                    .await
                {
                    if let Ok(m) = serde_json::from_value::<agistack_runtime::PluginManifestV2>(
                        art.manifest_json,
                    ) {
                        manifest_opt = Some(m);
                    }
                }
            }
            let mutation = ClusterDesiredMutation {
                expected_desired_revision: snap.head.desired_revision,
                artifact_gc_grace_ms: rt.backend.config.artifact_gc_grace_ms,
                delete_packages: vec![plugin_id.clone()],
                delete_rows: vec![plugin_id.clone()],
                ..Default::default()
            };
            match rt.backend.state.commit_desired_mutation(&mutation).await? {
                ClusterCommitOutcome::Committed(head) => {
                    // Always purge ONLY this `(project_id, profile_name)`'s scoped config secrets
                    // (leaving legacy unscoped keys and sibling profiles' scoped keys intact).
                    if let Some(manifest) = &manifest_opt {
                        self.purge_scoped_config_secrets_for_resource(plugin_id, manifest)
                            .await;
                    }
                    // Engineering Call #1: purge legacy/unscoped config secrets AND shared DB-wide
                    // plugin KV & secrets ONLY when zero other `(project_id, profile_name)` scopes
                    // still reference `plugin_id`.
                    let other_refs = rt
                        .backend
                        .state
                        .count_other_profile_references(plugin_id)
                        .await?;
                    if other_refs == 0 {
                        if let Some(manifest) = &manifest_opt {
                            self.purge_config_secrets(plugin_id, manifest).await;
                        }
                        if let Ok(storage) = self.kernel.storage_port() {
                            let _ = storage.purge_plugin(plugin_id).await;
                        }
                        if let Some(secrets) = self.kernel.secret_port() {
                            let _ = secrets.purge_plugin(plugin_id).await;
                        }
                    } else {
                        tracing::info!(
                            plugin_id = %plugin_id,
                            other_profile_refs = other_refs,
                            "preserving shared plugin KV and secrets because other profiles still reference plugin"
                        );
                    }
                    let summary = format!(
                        "Uninstalled '{}' at desired_revision {} (shared_purged={})",
                        plugin_id,
                        head.desired_revision,
                        other_refs == 0
                    );
                    return Ok((
                        head.desired_revision,
                        json!({
                            "plugin_id": plugin_id,
                            "desired_revision": head.desired_revision,
                            "shared_purged": other_refs == 0,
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

        let mut activate_artifacts = Vec::new();
        let mut upsert_packages = Vec::new();
        let mut upsert_rows = Vec::new();
        let mut installed = Vec::new();

        for spec in &specs {
            let payload = self.stage_and_verify_spec_for_cluster(spec, None).await?;
            if let Some(pair) = self.reserve_and_upload_artifact(&payload, rt).await? {
                activate_artifacts.push(pair);
            }
            let pid = payload.manifest.id.clone();
            upsert_packages.push(ClusterDesiredPackageRecord {
                plugin_id: pid.clone(),
                installation_id: format!(
                    "inst-{}",
                    &uuid::Uuid::new_v4().simple().to_string()[..12]
                ),
                parallel_revision: 1,
                current_archive_sha256: payload.archive_sha256,
                current_dir_sha256: payload.dir_sha256,
                current_version: payload.manifest.version,
                previous_archive_sha256: None,
                previous_dir_sha256: None,
                previous_version: None,
                source: payload.source_label,
                unavailable_optional_json: json!([]),
                updated_at_ms: now_millis(),
            });
            upsert_rows.push(ClusterDesiredRowRecord {
                row_id: pid.clone(),
                plugin_id: pid.clone(),
                instance_key: None,
                source: ClusterRowSource::Installed,
                enabled: true,
                config_json: json!({}),
                config_revision: 1,
                granted_permissions_json: None,
                updated_at_ms: now_millis(),
            });
            installed.push(pid);
        }

        let mutation = ClusterDesiredMutation {
            expected_desired_revision: snap.head.desired_revision,
            bootstrap_status: Some(ClusterBootstrapStatus::Completed),
            bootstrap_meta_json: Some(json!({
                "provisioned_by": rt.backend.replica_id,
                "installed_plugins": installed,
            })),
            activate_artifacts,
            upsert_packages,
            upsert_rows,
            ..Default::default()
        };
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
