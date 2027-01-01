//! Validate both directions of a release against the exact desired revision
//! being committed. The worker's live registry may lag another writer.
use std::collections::{BTreeMap, BTreeSet};

use agistack_runtime::PluginManifestV2;

use crate::cluster_backend::{
    ClusterArtifactGcState, ClusterDesiredMutation, ClusterDesiredSnapshot,
};
use crate::lifecycle::install::parallel::parallel_checks::{
    check_dependencies, validate_consumers,
};
use crate::manager::PluginManager;
use crate::market_packs::provides;

impl PluginManager {
    pub(super) async fn validate_desired_releases(
        &self,
        snap: &ClusterDesiredSnapshot,
        mutation: &mut ClusterDesiredMutation,
        candidates: &[&PluginManifestV2],
    ) -> Result<(), String> {
        let rt = self
            .cluster_runtime()
            .ok_or("cluster backend unavailable")?;
        let mut enabled = BTreeMap::new();
        for row in snap.rows.iter().chain(&mutation.upsert_rows) {
            enabled.insert(row.row_id.as_str(), row.enabled);
        }
        let mut catalog = BTreeMap::new();
        // Only statically registered factories can provide a capability
        // without an installed package in this snapshot.
        {
            let factories = self
                .native_factories
                .read()
                .map_err(|_| "native registry unavailable")?;
            for (id, factory) in factories.iter() {
                if enabled
                    .get(id.as_str())
                    .copied()
                    .unwrap_or_else(|| self.is_default_enabled(id))
                {
                    catalog.insert(id.clone(), factory.manifest());
                }
            }
        }
        for pkg in &snap.packages {
            let id = &pkg.plugin_id;
            catalog.remove(id);
            if !enabled.get(id.as_str()).copied().unwrap_or(true) {
                continue;
            }
            let artifact = rt
                .backend
                .state
                .get_artifact(&pkg.current_archive_sha256)
                .await?
                .ok_or_else(|| format!("missing dependency metadata for {id}"))?;
            let manifest: PluginManifestV2 = serde_json::from_value(artifact.manifest_json)
                .map_err(|e| format!("invalid dependency metadata for {id}: {e}"))?;
            if artifact.gc_state != ClusterArtifactGcState::Active
                || artifact.archive_sha256 != pkg.current_archive_sha256
                || artifact.dir_sha256 != pkg.current_dir_sha256
                || artifact.plugin_id != *id
                || artifact.version != pkg.current_version
                || manifest.id != *id
                || manifest.version != pkg.current_version
            {
                return Err(format!("stale dependency metadata for {id}"));
            }
            if snap
                .trusted_publishers
                .iter()
                .any(|publisher| Some(&publisher.key_id) == artifact.signer_key_id.as_ref())
            {
                catalog.insert(id.clone(), manifest);
            }
        }
        let mut replaced = BTreeMap::new();
        let mut unique = BTreeSet::new();
        for &candidate in candidates {
            if !unique.insert(&candidate.id) {
                return Err(format!("duplicate release for {}", candidate.id));
            }
            if enabled.get(candidate.id.as_str()).copied().unwrap_or(true) {
                if let Some(old) = catalog.insert(candidate.id.clone(), candidate.clone()) {
                    replaced.insert(candidate.id.clone(), old);
                }
            }
        }
        let all: Vec<_> = catalog.into_values().collect();
        for &candidate in candidates {
            if let Some(old) = replaced.get(&candidate.id) {
                validate_consumers(old, candidate, &all)?;
            }
            for target in &candidate.provides {
                if all
                    .iter()
                    .any(|other| other.id != candidate.id && provides(other, target))
                {
                    return Err(format!("conflicting provider for {target}"));
                }
            }
            let mut missing = BTreeSet::new();
            check_dependencies(
                candidate,
                &all,
                &mut BTreeSet::new(),
                &mut BTreeSet::new(),
                &mut missing,
            )?;
            if let Some(row) = mutation
                .upsert_packages
                .iter_mut()
                .find(|p| p.plugin_id == candidate.id)
            {
                row.unavailable_optional_json = serde_json::json!(missing);
            }
        }
        Ok(())
    }
}
