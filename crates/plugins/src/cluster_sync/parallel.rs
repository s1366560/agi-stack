//! Carry compatible signed parallel generations across cluster reconciliation.
//! The old projection stays visible until the replacement draft is ready.
use std::collections::BTreeMap;

use crate::lifecycle::install::parallel::parallel_checks::{classify_replacement, ReplacementMode};
use agistack_runtime::{host_api::LifecycleBatch, upgrade::PluginDrain, PluginManifestV2};

use crate::cluster_backend::ClusterDesiredPackageRecord;
use crate::config::patch::ProfilePatchFile;
use crate::fiber_bridge::InstalledPackageState;
use crate::log_store::{InstalledVersionRecord, InstalledVersionsLedger};
use crate::manager::PluginManager;

pub(super) fn canonical_grants(
    patch: &ProfilePatchFile,
    id: &str,
    manifest: &PluginManifestV2,
) -> Vec<String> {
    // The kernel stores grants in a BTreeSet. Manifest and patch order are immaterial.
    let mut grants = patch.granted_permissions_for(id, &manifest.permissions.required);
    grants.sort_unstable();
    grants.dedup();
    grants
}

impl PluginManager {
    /// Apply grant reductions before any staging that may fail or wait on S3.
    pub(super) fn cluster_grants_narrowed(&self, patch: &ProfilePatchFile, id: &str) -> bool {
        let live = self.kernel.permissions().plugin_grants(id);
        if live.is_empty() {
            return false;
        }
        if let Some(desired) = patch
            .plugins
            .get(id)
            .and_then(|p| p.granted_permissions.as_ref())
        {
            return live.iter().any(|g| !desired.contains(g));
        }
        self.kernel.active_manifest(id).is_some_and(|manifest| {
            live.iter()
                .any(|g| !manifest.permissions.required.contains(g))
        })
    }

    /// A lagging replica may run A while PG has already advanced through B to C.
    /// Compare C to the verified local A, never infer A's signer from B.
    pub(super) fn same_mounted_publisher(
        &self,
        id: &str,
        digest: &str,
        current: &InstalledVersionRecord,
    ) -> bool {
        let Some(signer) = current
            .package_trust
            .as_ref()
            .and_then(|t| t.signer_key_id.as_ref())
        else {
            return false;
        };
        self.ledger.read().ok().is_some_and(|ledger| {
            ledger.packages.get(id).is_some_and(|old| {
                old.sha256 == digest
                    && old
                        .package_trust
                        .as_ref()
                        .and_then(|t| t.signer_key_id.as_ref())
                        == Some(signer)
            })
        })
    }

    /// Stage drained replacements and compatible upgrades together.
    /// Only compatible previous slots may retain their old executions.
    pub(super) async fn stage_cluster_parallel(
        &self,
        old_patch: &ProfilePatchFile,
        next_patch: &ProfilePatchFile,
        next_ledger: &InstalledVersionsLedger,
        packages: &BTreeMap<String, InstalledPackageState>,
        mounted_shas: &mut BTreeMap<String, String>,
        drains: &BTreeMap<String, PluginDrain>,
    ) -> Result<Option<LifecycleBatch>, String> {
        let mut changes = Vec::new();
        for id in drains.keys() {
            // The old service may predate parallel installs and have no slot.
            let pkg = packages.get(id).ok_or("missing drained release")?;
            let current = next_ledger
                .packages
                .get(id)
                .ok_or("missing drained record")?;
            if !next_ledger.parallel.contains_key(id)
                || !next_patch.is_enabled(id, self.is_default_enabled(id))
            {
                return Err("drained release must be enabled and parallel".into());
            }
            let grants = canonical_grants(next_patch, id, &pkg.manifest);
            changes.push((pkg, grants));
            mounted_shas.insert(id.clone(), current.sha256.clone());
        }
        for (id, release) in &next_ledger.parallel {
            if drains.contains_key(id) {
                continue;
            }
            let (Some(mounted), Some(current), Some(pkg)) = (
                mounted_shas.get(id),
                next_ledger.packages.get(id),
                packages.get(id),
            ) else {
                continue;
            };
            if current.sha256 == *mounted
                || !self.same_mounted_publisher(id, mounted, current)
                // A package digest covers every row. Remount aliases together
                // instead of marking them current after swapping only the primary.
                || self.has_instances(id)
                || !self.runtime().plugin_registry().is_active(id)
                || !next_patch.is_enabled(id, self.is_default_enabled(id))
                || self.parallel_installation(id).as_ref() != Some(&release.installation)
                || old_patch.config_revision(id) != next_patch.config_revision(id)
                || old_patch.plugins.get(id).and_then(|r| r.config.as_ref())
                    != next_patch.plugins.get(id).and_then(|r| r.config.as_ref())
            {
                continue;
            }
            let Some(before) = self.kernel.active_manifest(id) else {
                continue;
            };
            let grants = canonical_grants(next_patch, id, &pkg.manifest);
            let approved: Vec<_> = grants.iter().map(String::as_str).collect();
            let next = &pkg.manifest;
            if before.runtime.kind != next.runtime.kind
                || before.settings != next.settings
                || before.projections != next.projections
                || !self
                    .kernel
                    .permissions()
                    .plugin_grants(id)
                    .iter()
                    .all(|g| grants.contains(g))
                || classify_replacement(&before, next, &approved, false)
                    != Ok(ReplacementMode::Normal)
            {
                continue;
            }
            let skipped = release
                .previous
                .as_ref()
                .is_none_or(|p| p.sha256 != *mounted);
            if self.kernel.retired_generations(id) >= 2
                || (skipped
                    && (self.kernel.has_retired_executions(id)
                        || self.cluster_artifact_in_use(&before, mounted).await?))
            {
                return Err("plugin_manager/parallel_slots_busy".into());
            }
            self.validate_parallel_candidate(&pkg.manifest)?;
            changes.push((pkg, grants));
            mounted_shas.insert(id.clone(), current.sha256.clone());
        }
        if changes.is_empty() {
            return Ok(None);
        }
        let batch = self
            .kernel
            .defer_lifecycle(changes.iter().map(|(p, _)| p.manifest.id.as_str()))
            .map_err(|e| e.to_string())?;
        let result: Result<(), String> = batch
            .view()
            .run(async {
                for (pkg, grants) in changes {
                    let id = &pkg.manifest.id;
                    if !drains.contains_key(id) {
                        batch.preserve_executions(id).map_err(|e| e.to_string())?;
                    }
                    if self
                        .runtime()
                        .plugin_registry()
                        .direct_dependents(id)
                        .is_empty()
                    {
                        self.kernel
                            .unload_plugin(id, false)
                            .await
                            .map_err(|e| e.to_string())?;
                    } else {
                        batch
                            .retire_provider_with_drains(
                                &pkg.manifest,
                                drains.get(id).map_or(&[], std::slice::from_ref),
                            )
                            .map_err(|e| e.to_string())?;
                    }
                    self.mount_installed_package(pkg, Some(grants), true)
                        .await?;
                    self.revalidate_mount(pkg)?;
                }
                Ok(())
            })
            .await;
        if let Err(err) = result {
            batch.rollback().await;
            return Err(err);
        }
        Ok(Some(batch))
    }

    /// Reject eviction before advancing durable desired state. Rollback can
    /// swap the same two artifacts while either still has live references.
    pub(super) async fn check_cluster_parallel_slots(
        &self,
        old: &ClusterDesiredPackageRecord,
        manifest: &PluginManifestV2,
        next_sha: &str,
    ) -> Result<(), String> {
        const BUSY: &str = "plugin_manager/parallel_slots_busy";
        if !manifest.runtime.parallel || old.current_dir_sha256 == next_sha {
            return Ok(());
        }
        let id = &manifest.id;
        if self.kernel.retired_generations(id) >= 2 {
            return Err(BUSY.into());
        }
        let Some(evicted) = old
            .previous_dir_sha256
            .as_deref()
            .filter(|sha| *sha != next_sha)
        else {
            return Ok(());
        };
        if self.kernel.has_retired_executions(id)
            || self.cluster_artifact_in_use(manifest, evicted).await?
        {
            return Err(BUSY.into());
        }
        Ok(())
    }

    pub(super) async fn cluster_artifact_in_use(
        &self,
        manifest: &PluginManifestV2,
        digest: &str,
    ) -> Result<bool, String> {
        let id = &manifest.id;
        Ok(self.has_ui_references(id, digest)
            || (agistack_runtime::session_module(manifest)
                && self
                    .kernel
                    .session_artifacts()
                    .map_err(|e| e.to_string())?
                    .in_use(id, digest)
                    .await
                    .map_err(|e| e.to_string())?)
            || self
                .kernel
                .policy_in_use(manifest, digest)
                .await
                .map_err(|e| e.to_string())?)
    }
}
