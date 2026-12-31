//! Authoritative Cloud control-plane reads & writes routed to PostgreSQL when a
//! [`crate::cluster_backend::ClusterPluginBackend`] is attached, with same-Pod read-your-writes
//! convergence, CAS `409 plugin_manager/revision_conflict`, `Idempotency-Key`, and fail-closed
//! `PluginManagementMode::DeclarativeOnly` enforcement.

use std::collections::{BTreeMap, BTreeSet};

use agistack_runtime::{
    collect_secret_field_names, manifest::PERM_UI_NOTIFY, redact_value, validate_json_schema,
    FiberState, PluginManifestV2,
};
use serde_json::{json, Map, Value};

use super::now_millis;
use super::reconciler::build_patch_from_snapshot;
use crate::cluster_backend::{
    ClusterCommitOutcome, ClusterDesiredMutation, ClusterDesiredPackageRecord,
    ClusterDesiredRowRecord, ClusterDesiredSnapshot, ClusterRowSource, ClusterSyncHintKind,
    ERR_REVISION_CONFLICT,
};
use crate::config::commit::CONFLICT;
use crate::config::patch::PluginPatchOverride;
use crate::config::secret::secret_scope;
use crate::config::settings::{preserve_explicit, remove_json_path, CONFIG_SECRET_TENANT};
use crate::fiber_bridge::{
    PluginConfigUpdateResult, PluginPermissionsUpdateResult, PluginToggleResult,
};
use crate::lifecycle::permissions::{declares_notifications, invalid_grant};
use crate::manager::{PluginManager, PluginRowChange, PluginRowOp};
use crate::manifest::CompatibilityState;

// The local replica may still serve a previous version. Only the package
// pinned by the desired revision can authorize a persistent notification grant.
pub(super) async fn package_declares_notifications(
    rt: &super::ClusterPluginRuntime,
    pkg: &ClusterDesiredPackageRecord,
) -> Result<bool, String> {
    let artifact = rt
        .backend
        .state
        .get_artifact(&pkg.current_archive_sha256)
        .await?;
    Ok(artifact
        .and_then(|a| serde_json::from_value::<PluginManifestV2>(a.manifest_json).ok())
        .is_some_and(|m| {
            m.id == pkg.plugin_id && m.version == pkg.current_version && declares_notifications(&m)
        }))
}

fn row_from_snapshot(
    snap: &ClusterDesiredSnapshot,
    row_id: &str,
    default_enabled: bool,
    source: ClusterRowSource,
) -> ClusterDesiredRowRecord {
    if let Some(existing) = snap.rows.iter().find(|r| r.row_id == row_id) {
        return existing.clone();
    }
    ClusterDesiredRowRecord {
        row_id: row_id.to_string(),
        plugin_id: row_id.to_string(),
        instance_key: None,
        source,
        enabled: default_enabled,
        config_json: json!({}),
        config_revision: 1,
        granted_permissions_json: None,
        updated_at_ms: now_millis(),
    }
}

fn check_expected_rev(snap: &ClusterDesiredSnapshot, expected: Option<u64>) -> Result<(), String> {
    if let Some(exp) = expected {
        if snap.head.desired_revision.max(0) as u64 != exp {
            return Err(ERR_REVISION_CONFLICT.into());
        }
    }
    Ok(())
}

impl PluginManager {
    async fn cluster_invalid_grant(
        &self,
        snap: &ClusterDesiredSnapshot,
        id: &str,
        grants: &[String],
    ) -> Result<Option<usize>, String> {
        let manifest = self
            .manifest_for(id)
            .ok_or_else(|| format!("plugin '{id}' not found"))?;
        if let Some(index) = invalid_grant(&manifest, grants) {
            return Ok(Some(index));
        }
        let Some(index) = grants.iter().position(|p| p == PERM_UI_NOTIFY) else {
            return Ok(None);
        };
        let row = snap.rows.iter().find(|r| r.row_id == id);
        let package_id = row.map_or(id, |r| r.plugin_id.as_str());
        let declared = if let Some(pkg) = snap.packages.iter().find(|p| p.plugin_id == package_id) {
            let rt = self
                .cluster_runtime()
                .ok_or("cluster backend unavailable")?;
            package_declares_notifications(&rt, pkg).await?
        } else {
            // Native plugins have no cluster artifact. Never treat a disk
            // package removed by a peer as a native plugin.
            !row.is_some_and(|r| r.source == ClusterRowSource::Installed)
                && self.disk_package_for(id).is_none()
        };
        Ok((!declared).then_some(index))
    }

    pub(crate) async fn cluster_load_snapshot(&self) -> Result<ClusterDesiredSnapshot, String> {
        let rt = self
            .cluster_runtime()
            .ok_or_else(|| "cluster backend unavailable".to_string())?;
        if let Some(snap) = rt.backend.state.get_desired_snapshot().await? {
            return Ok(snap);
        }
        rt.backend.state.ensure_head().await?;
        rt.backend
            .state
            .get_desired_snapshot()
            .await?
            .ok_or_else(|| "cluster desired snapshot unavailable".to_string())
    }

    pub(crate) async fn cluster_commit_and_sync(
        &self,
        mutation: &ClusterDesiredMutation,
        hint_kind: ClusterSyncHintKind,
    ) -> Result<u64, String> {
        let rt = self
            .cluster_runtime()
            .ok_or_else(|| "cluster backend unavailable".to_string())?;
        let head = match rt.backend.state.commit_desired_mutation(mutation).await? {
            ClusterCommitOutcome::Committed(head) => head,
            ClusterCommitOutcome::RevisionConflict { .. } => {
                return Err(ERR_REVISION_CONFLICT.into());
            }
            ClusterCommitOutcome::ArtifactGenerationPreempted { .. } => {
                return Err("plugin artifact generation preempted; retry".into());
            }
        };
        // Same-Pod read-your-writes before returning to caller.
        let _ = self.reconcile_from_cluster_once().await;
        self.notify_cluster_hint(head.desired_revision, head.trust_generation, hint_kind)
            .await;
        Ok(head.desired_revision.max(0) as u64)
    }

    /// Cluster-aware authoritative toggle (called from `toggle_plugin_at_revision`).
    pub(crate) async fn cluster_toggle_plugin(
        &self,
        plugin_id: &str,
        enabled: bool,
        cascade: bool,
        expected_patch_revision: Option<u64>,
    ) -> Result<PluginToggleResult, String> {
        self.ensure_writes_allowed()?;
        let snap = self.cluster_load_snapshot().await?;
        check_expected_rev(&snap, expected_patch_revision)?;

        let manifest = self
            .manifest_for(plugin_id)
            .ok_or_else(|| format!("plugin '{plugin_id}' not found"))?;
        if enabled {
            let compat = self.evaluate_manifest_compat(&manifest);
            if compat.state == CompatibilityState::Incompatible {
                return Err(format!(
                    "plugin '{plugin_id}' is incompatible: {}",
                    compat
                        .reason
                        .as_deref()
                        .unwrap_or("engine constraint mismatch")
                ));
            }
        }

        let mut affected = vec![plugin_id.to_string()];
        if cascade && !enabled {
            affected = self.runtime().plugin_registry().teardown_order(plugin_id);
            if !affected.iter().any(|id| id == plugin_id) {
                affected.push(plugin_id.to_string());
            }
        } else if cascade && enabled {
            for dep in self.tracked_dependents(plugin_id) {
                if !affected.contains(&dep) {
                    affected.push(dep);
                }
            }
        }

        let mut upsert_rows = Vec::new();
        for id in &affected {
            let src = if snap.packages.iter().any(|p| p.plugin_id == *id) {
                ClusterRowSource::Installed
            } else {
                ClusterRowSource::Native
            };
            let mut row = row_from_snapshot(&snap, id, self.is_default_enabled(id), src);
            row.enabled = enabled;
            row.updated_at_ms = now_millis();
            upsert_rows.push(row);
        }

        let mut cascade_map: std::collections::BTreeMap<String, Vec<String>> =
            serde_json::from_value(snap.head.cascade_disabled_json.clone()).unwrap_or_default();
        if cascade {
            if enabled {
                cascade_map.remove(plugin_id);
            } else {
                let deps: Vec<String> = affected
                    .iter()
                    .filter(|id| id.as_str() != plugin_id)
                    .cloned()
                    .collect();
                if deps.is_empty() {
                    cascade_map.remove(plugin_id);
                } else {
                    cascade_map.insert(plugin_id.to_string(), deps);
                }
            }
        }

        let mutation = ClusterDesiredMutation {
            expected_desired_revision: snap.head.desired_revision,
            cascade_disabled_json: Some(json!(cascade_map)),
            upsert_rows,
            ..Default::default()
        };
        self.cluster_commit_and_sync(&mutation, ClusterSyncHintKind::DesiredRevision)
            .await?;
        self.record_cluster_hub_log(
            "info",
            "lifecycle",
            Some(plugin_id),
            format!(
                "{} plugin '{plugin_id}' (cascade={cascade})",
                if enabled { "Enabled" } else { "Disabled" }
            ),
        )
        .await;

        let state = self
            .kernel
            .context()
            .fiber_info(plugin_id)
            .map(|f| f.state)
            .unwrap_or(if enabled {
                FiberState::Active
            } else {
                FiberState::Disposed
            });
        Ok(PluginToggleResult {
            plugin_id: plugin_id.to_string(),
            enabled,
            state,
            needs_restart: false,
            needs_reload: false,
            affected_plugins: affected,
        })
    }

    /// Cluster-aware authoritative profile patch (`batch/toggle`, `batch/patch`, `rows`).
    pub(crate) async fn cluster_apply_profile_patch(
        &self,
        changes: Vec<PluginRowChange>,
        expected_patch_revision: u64,
    ) -> Result<u64, String> {
        self.ensure_writes_allowed()?;
        let snap = self.cluster_load_snapshot().await?;
        check_expected_rev(&snap, Some(expected_patch_revision))?;

        // Check every grant before starting any Vault writes for this batch.
        for ch in &changes {
            let Some(grants) = &ch.granted_permissions else {
                continue;
            };
            let id = match ch.op {
                PluginRowOp::Insert => ch
                    .plugin_id
                    .as_deref()
                    .ok_or("plugin_manager/invalid_instance_row")?,
                PluginRowOp::Patch => &ch.row_id,
                PluginRowOp::Remove => continue,
            };
            if self
                .cluster_invalid_grant(&snap, id, grants)
                .await?
                .is_some()
            {
                return Err("plugin_manager/undeclared_grant".into());
            }
        }

        let mut staged_patch = build_patch_from_snapshot(&snap);
        let mut upsert_rows = Vec::new();
        let mut delete_rows = Vec::new();
        let mut deferred_removes: Vec<(String, agistack_runtime::PluginManifestV2)> = Vec::new();
        let mut vault_snapshots: Vec<(String, String, Option<String>)> = Vec::new();

        for ch in &changes {
            match ch.op {
                PluginRowOp::Remove => {
                    if let Some(manifest) = self.manifest_for(&ch.row_id) {
                        if let Ok(resource) = self.resource_id_for(&staged_patch, &ch.row_id) {
                            deferred_removes.push((resource, manifest));
                        }
                    }
                    delete_rows.push(ch.row_id.clone());
                }
                PluginRowOp::Insert => {
                    let pkg_id = match ch.plugin_id.clone() {
                        Some(id) => id,
                        None => {
                            self.restore_secret_snapshots(&vault_snapshots).await;
                            return Err("plugin_manager/invalid_instance_row".into());
                        }
                    };
                    let mut manifest = match self.manifest_for(&pkg_id) {
                        Some(m) => m,
                        None => {
                            self.restore_secret_snapshots(&vault_snapshots).await;
                            return Err(format!("plugin '{pkg_id}' not found"));
                        }
                    };
                    if !manifest.multi_instance {
                        self.restore_secret_snapshots(&vault_snapshots).await;
                        return Err("plugin_manager/invalid_instance_row".into());
                    }
                    // [I2-A] Scope manifest.id to the new row_id so prepare_config never reads
                    // the primary instance's live SettingsStore or validator (matches batch/plan.rs).
                    manifest.id = ch.row_id.clone();
                    let src = if snap.packages.iter().any(|p| p.plugin_id == pkg_id) {
                        ClusterRowSource::Installed
                    } else {
                        ClusterRowSource::Native
                    };
                    let instance_key = Some(uuid::Uuid::new_v4().to_string());
                    // Stage the inserted row in `staged_patch` so `resource_id_for` produces
                    // the canonical `_row_<sha256>` Vault identity matching `lifecycle/instances.rs`.
                    staged_patch.plugins.insert(
                        ch.row_id.clone(),
                        PluginPatchOverride {
                            enabled: Some(ch.enabled.unwrap_or(false)),
                            config: None,
                            config_revision: Some(1),
                            granted_permissions: ch.granted_permissions.clone(),
                            source: (src == ClusterRowSource::Installed)
                                .then(|| "installed".to_string()),
                            plugin_id: Some(pkg_id.clone()),
                            op: Some("insert".to_string()),
                            instance_key: instance_key.clone(),
                            extensions: BTreeMap::new(),
                        },
                    );
                    let resource = match self.resource_id_for(&staged_patch, &ch.row_id) {
                        Ok(r) => r,
                        Err(err) => {
                            self.restore_secret_snapshots(&vault_snapshots).await;
                            return Err(err);
                        }
                    };
                    let mut row = ClusterDesiredRowRecord {
                        row_id: ch.row_id.clone(),
                        plugin_id: pkg_id,
                        instance_key,
                        source: src,
                        enabled: ch.enabled.unwrap_or(false),
                        config_json: json!({}),
                        config_revision: 1,
                        granted_permissions_json: ch.granted_permissions.as_ref().map(|g| json!(g)),
                        updated_at_ms: now_millis(),
                    };
                    if let Some(cfg) = &ch.config {
                        let prepared =
                            match self.prepare_config(&manifest, &resource, cfg.clone()).await {
                                Ok(p) => p,
                                Err(err) => {
                                    self.restore_secret_snapshots(&vault_snapshots).await;
                                    return Err(err);
                                }
                            };
                        if let Err(err) = self
                            .apply_secret_ops_recording(
                                &resource,
                                &prepared.operations,
                                &mut vault_snapshots,
                            )
                            .await
                        {
                            self.restore_secret_snapshots(&vault_snapshots).await;
                            return Err(err);
                        }
                        row.config_json = prepared.persisted;
                    }
                    upsert_rows.push(row);
                }
                PluginRowOp::Patch => {
                    let manifest = match self.manifest_for(&ch.row_id) {
                        Some(m) => m,
                        None => {
                            self.restore_secret_snapshots(&vault_snapshots).await;
                            return Err(format!("plugin '{}' not found", ch.row_id));
                        }
                    };
                    let src = if snap.packages.iter().any(|p| p.plugin_id == ch.row_id) {
                        ClusterRowSource::Installed
                    } else {
                        ClusterRowSource::Native
                    };
                    let mut row = row_from_snapshot(
                        &snap,
                        &ch.row_id,
                        self.is_default_enabled(&ch.row_id),
                        src,
                    );
                    if let Some(en) = ch.enabled {
                        row.enabled = en;
                    }
                    if let Some(grants) = &ch.granted_permissions {
                        row.granted_permissions_json = Some(json!(grants));
                    }
                    if let Some(cfg) = &ch.config {
                        if let Some(exp_cfg) = ch.expected_revision {
                            if row.config_revision.max(1) as u64 != exp_cfg {
                                self.restore_secret_snapshots(&vault_snapshots).await;
                                return Err(CONFLICT.into());
                            }
                        }
                        let resource = match self.resource_id_for(&staged_patch, &ch.row_id) {
                            Ok(r) => r,
                            Err(err) => {
                                self.restore_secret_snapshots(&vault_snapshots).await;
                                return Err(err);
                            }
                        };
                        let prepared =
                            match self.prepare_config(&manifest, &resource, cfg.clone()).await {
                                Ok(p) => p,
                                Err(err) => {
                                    self.restore_secret_snapshots(&vault_snapshots).await;
                                    return Err(err);
                                }
                            };
                        if let Err(err) = self
                            .apply_secret_ops_recording(
                                &resource,
                                &prepared.operations,
                                &mut vault_snapshots,
                            )
                            .await
                        {
                            self.restore_secret_snapshots(&vault_snapshots).await;
                            return Err(err);
                        }
                        row.config_json = prepared.persisted;
                        row.config_revision = row.config_revision.saturating_add(1);
                    }
                    row.updated_at_ms = now_millis();
                    upsert_rows.push(row);
                }
            }
        }

        let mutation = ClusterDesiredMutation {
            expected_desired_revision: snap.head.desired_revision,
            upsert_rows,
            delete_rows,
            ..Default::default()
        };
        let rev = match self
            .cluster_commit_and_sync(&mutation, ClusterSyncHintKind::DesiredRevision)
            .await
        {
            Ok(rev) => rev,
            Err(err) => {
                // Compensate staged Vault secrets on CAS conflict or commit failure so prior
                // credentials are never corrupted.
                self.restore_secret_snapshots(&vault_snapshots).await;
                return Err(err);
            }
        };

        // Only purge removed row secrets AFTER PG CAS commit succeeds.
        for (resource, manifest) in deferred_removes {
            self.purge_scoped_config_secrets_for_resource(&resource, &manifest)
                .await;
        }

        self.record_cluster_hub_log(
            "info",
            "lifecycle",
            None,
            format!("Applied {} profile row changes (rev {rev})", changes.len()),
        )
        .await;
        Ok(rev)
    }

    /// Cluster-aware authoritative config update (writes secrets to Vault via logical scope and
    /// strictly secret-free `config_json` to PG, compensating Vault on CAS conflict or failure).
    pub(crate) async fn cluster_update_plugin_config(
        &self,
        plugin_id: &str,
        next_config: Value,
        expected_revision: Option<u64>,
        expected_patch_revision: Option<u64>,
    ) -> Result<PluginConfigUpdateResult, String> {
        self.ensure_writes_allowed()?;
        let snap = self.cluster_load_snapshot().await?;
        check_expected_rev(&snap, expected_patch_revision)?;

        let manifest = self.editable_manifest(plugin_id)?;
        let src = if snap.packages.iter().any(|p| p.plugin_id == plugin_id) {
            ClusterRowSource::Installed
        } else {
            ClusterRowSource::Native
        };
        let mut row = row_from_snapshot(&snap, plugin_id, self.is_default_enabled(plugin_id), src);
        let prev_cfg_rev = row.config_revision.max(1) as u64;
        if expected_revision.is_some_and(|exp| exp != prev_cfg_rev) {
            return Err(CONFLICT.into());
        }

        let staged_patch = build_patch_from_snapshot(&snap);
        let resource = self.resource_id_for(&staged_patch, plugin_id)?;
        let prepared = self
            .prepare_config(&manifest, &resource, next_config)
            .await?;
        let mut vault_snapshots = Vec::new();
        if let Err(err) = self
            .apply_secret_ops_recording(&resource, &prepared.operations, &mut vault_snapshots)
            .await
        {
            self.restore_secret_snapshots(&vault_snapshots).await;
            return Err(err);
        }

        let next_cfg_rev = prev_cfg_rev.checked_add(1).ok_or(CONFLICT)?;
        row.config_json = prepared.persisted;
        row.config_revision = next_cfg_rev as i64;
        row.updated_at_ms = now_millis();

        let mutation = ClusterDesiredMutation {
            expected_desired_revision: snap.head.desired_revision,
            upsert_rows: vec![row],
            ..Default::default()
        };
        if let Err(err) = self
            .cluster_commit_and_sync(&mutation, ClusterSyncHintKind::DesiredRevision)
            .await
        {
            self.restore_secret_snapshots(&vault_snapshots).await;
            return Err(err);
        }

        let secret_fields = collect_secret_field_names(&manifest);
        let secret_refs: BTreeSet<&str> = secret_fields.iter().map(String::as_str).collect();
        let redacted = redact_value(&prepared.candidate, &secret_refs);
        self.record_cluster_hub_log(
            "info",
            "config",
            Some(plugin_id),
            format!("Updated config for '{plugin_id}' (rev {next_cfg_rev})"),
        )
        .await;

        Ok(PluginConfigUpdateResult {
            plugin_id: plugin_id.to_string(),
            config: redacted,
            revision: next_cfg_rev,
            applied: prepared.previous_live.is_some(),
        })
    }

    pub(crate) async fn cluster_patch_plugin_config(
        &self,
        plugin_id: &str,
        changes: Map<String, Value>,
        expected_revision: u64,
        expected_patch_revision: Option<u64>,
    ) -> Result<PluginConfigUpdateResult, String> {
        self.ensure_writes_allowed()?;
        let snap = self.cluster_load_snapshot().await?;
        check_expected_rev(&snap, expected_patch_revision)?;

        let manifest = self.editable_manifest(plugin_id)?;
        manifest.validate()?;
        let spec = &manifest.settings;
        let allowed = spec.patch_fields.as_deref().unwrap_or_default();
        if changes.is_empty() || changes.keys().any(|key| !allowed.contains(key)) {
            return Err("CONFIG_INVALID".into());
        }
        let src = if snap.packages.iter().any(|p| p.plugin_id == plugin_id) {
            ClusterRowSource::Installed
        } else {
            ClusterRowSource::Native
        };
        let mut row = row_from_snapshot(&snap, plugin_id, self.is_default_enabled(plugin_id), src);
        if row.config_revision.max(1) as u64 != expected_revision {
            return Err(CONFLICT.into());
        }
        let ns = format!("plugin:{plugin_id}");
        let settings = self.kernel.context().settings();
        let mut candidate = if let Some(live) = settings.get_raw(&ns) {
            live
        } else {
            let staged_patch = build_patch_from_snapshot(&snap);
            let mut merged = staged_patch.config_for(
                plugin_id,
                &self.kernel.effective_settings(&manifest).defaults,
            );
            self.hydrate_config_secrets(plugin_id, &manifest, &mut merged)
                .await;
            merged
        };
        candidate
            .as_object_mut()
            .ok_or("CONFIG_INVALID")?
            .extend(changes.clone());

        let mut persisted = if row.config_json.is_object() {
            row.config_json.clone()
        } else {
            json!({})
        };
        persisted
            .as_object_mut()
            .ok_or("CONFIG_INVALID")?
            .extend(changes);

        // [I7] Enforce full JSON Schema + pre-commit settings validators before committing to PG.
        let schema = self
            .kernel
            .effective_settings(&manifest)
            .schema
            .or_else(|| spec.schema.clone())
            .ok_or("CONFIG_INVALID")?;
        validate_json_schema(&schema, &candidate, "$")?;
        settings.validate_candidate(&ns, &candidate)?;

        let mut defaults = spec.defaults.clone();
        preserve_explicit(spec.schema.as_ref(), &persisted, &mut defaults);
        let secrets = collect_secret_field_names(&manifest);
        for field in &secrets {
            remove_json_path(&mut defaults, field);
            remove_json_path(&mut persisted, field);
            for key in secret_scope(&manifest, field) {
                if persisted.get(key).is_some() {
                    remove_json_path(&mut defaults, key);
                }
            }
        }

        let next_cfg_rev = expected_revision.checked_add(1).ok_or(CONFLICT)?;
        row.config_json = persisted.clone();
        row.config_revision = next_cfg_rev as i64;
        row.updated_at_ms = now_millis();

        let mutation = ClusterDesiredMutation {
            expected_desired_revision: snap.head.desired_revision,
            upsert_rows: vec![row],
            ..Default::default()
        };
        self.cluster_commit_and_sync(&mutation, ClusterSyncHintKind::DesiredRevision)
            .await?;

        let secret_refs: BTreeSet<&str> = secrets.iter().map(String::as_str).collect();
        Ok(PluginConfigUpdateResult {
            plugin_id: plugin_id.to_string(),
            config: redact_value(&candidate, &secret_refs),
            revision: next_cfg_rev,
            applied: self.runtime().plugin_registry().is_active(plugin_id),
        })
    }

    pub(crate) async fn cluster_update_plugin_permissions(
        &self,
        plugin_id: &str,
        grants: Vec<String>,
        expected_patch_revision: Option<u64>,
    ) -> Result<PluginPermissionsUpdateResult, String> {
        self.ensure_writes_allowed()?;
        let snap = self.cluster_load_snapshot().await?;
        check_expected_rev(&snap, expected_patch_revision)?;

        if let Some(idx) = self
            .cluster_invalid_grant(&snap, plugin_id, &grants)
            .await?
        {
            return Err(format!("plugin_manager/undeclared_grant/{idx}"));
        }

        let src = if snap.packages.iter().any(|p| p.plugin_id == plugin_id) {
            ClusterRowSource::Installed
        } else {
            ClusterRowSource::Native
        };
        let mut row = row_from_snapshot(&snap, plugin_id, self.is_default_enabled(plugin_id), src);
        row.granted_permissions_json = Some(json!(grants));
        row.updated_at_ms = now_millis();

        let was_active = self.runtime().plugin_registry().is_active(plugin_id);
        let mutation = ClusterDesiredMutation {
            expected_desired_revision: snap.head.desired_revision,
            upsert_rows: vec![row],
            ..Default::default()
        };
        self.cluster_commit_and_sync(&mutation, ClusterSyncHintKind::DesiredRevision)
            .await?;
        self.record_cluster_hub_log(
            "info",
            "security",
            Some(plugin_id),
            format!("Updated capability grants for '{plugin_id}'"),
        )
        .await;

        Ok(PluginPermissionsUpdateResult {
            plugin_id: plugin_id.to_string(),
            granted_permissions: grants,
            reloaded: was_active,
        })
    }

    async fn apply_secret_ops_recording(
        &self,
        resource: &str,
        ops: &[crate::config::settings::SecretVaultOp],
        snapshots: &mut Vec<(String, String, Option<String>)>,
    ) -> Result<(), String> {
        for op in ops {
            let (key, val) = op.parts();
            let prev = self
                .kernel
                .get_plugin_secret(CONFIG_SECRET_TENANT, resource, key)
                .await
                .map_err(|_| "CONFIG_VAULT_ERROR".to_string())?;
            snapshots.push((resource.to_string(), key.to_string(), prev));
            self.write_resource_secret(resource, key, val).await?;
        }
        Ok(())
    }

    async fn restore_secret_snapshots(&self, snapshots: &[(String, String, Option<String>)]) {
        for (resource, key, prev) in snapshots.iter().rev() {
            let _ = self
                .write_resource_secret(resource, key, prev.as_deref())
                .await;
        }
    }
}
