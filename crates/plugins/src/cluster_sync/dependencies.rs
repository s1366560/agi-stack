//! Validate both directions of a release against the exact desired revision
//! being committed. The worker's live registry may lag another writer.
use std::collections::{BTreeMap, BTreeSet};

use agistack_runtime::PluginManifestV2;

use crate::cluster_backend::{
    ClusterArtifactGcState, ClusterDesiredMutation, ClusterDesiredSnapshot,
};
use crate::lifecycle::install::parallel::parallel_checks::{
    accepts_dependency, check_dependencies, validate_consumers,
};
use crate::manager::PluginManager;
use crate::market_packs::provides;

impl PluginManager {
    // Use PG's signed package selection, including disabled rows, so that
    // enabling a row and updating an inactive rollback slot use the same graph.
    async fn desired_catalog(
        &self,
        snap: &ClusterDesiredSnapshot,
    ) -> Result<BTreeMap<String, PluginManifestV2>, String> {
        let rt = self
            .cluster_runtime()
            .ok_or("cluster backend unavailable")?;
        let mut catalog = BTreeMap::new();
        // Only statically registered factories can provide a capability
        // without an installed package in this snapshot.
        {
            let factories = self
                .native_factories
                .read()
                .map_err(|_| "native registry unavailable")?;
            for (id, factory) in factories.iter() {
                catalog.insert(id.clone(), factory.manifest());
            }
        }
        for pkg in &snap.packages {
            let id = &pkg.plugin_id;
            catalog.remove(id);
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
        for row in snap.rows.iter().filter(|row| row.plugin_id != row.row_id) {
            if let Some(mut manifest) = catalog.get(&row.plugin_id).cloned() {
                manifest.id.clone_from(&row.row_id);
                catalog.insert(row.row_id.clone(), manifest);
            }
        }
        Ok(catalog)
    }

    pub(super) async fn cluster_toggle_scope(
        &self,
        snap: &ClusterDesiredSnapshot,
        id: &str,
        enable: bool,
        cascade: bool,
    ) -> Result<Vec<String>, String> {
        let patch = super::projection::build_patch_from_snapshot(snap);
        let mut catalog = self.desired_catalog(snap).await?;
        if !catalog.contains_key(id)
            && !snap.rows.iter().any(|r| r.row_id == id)
            && !snap.packages.iter().any(|p| p.plugin_id == id)
        {
            return Err(format!("plugin '{id}' not found"));
        }
        let mut affected = vec![id.to_owned()];
        if enable && cascade {
            if let Some(previous) = patch.cascade_disabled_dependents.get(id) {
                affected.extend(
                    previous
                        .iter()
                        .filter(|p| catalog.contains_key(*p))
                        .cloned(),
                );
            }
        }
        catalog.retain(|key, _| {
            patch.is_enabled(
                key,
                snap.packages.iter().any(|p| p.plugin_id == *key) || self.is_default_enabled(key),
            ) || (enable && affected.contains(key))
        });
        if enable {
            let all: Vec<_> = catalog.into_values().collect();
            for key in &affected {
                let manifest = all
                    .iter()
                    .find(|m| &m.id == key)
                    .ok_or_else(|| format!("plugin '{key}' not found or untrusted"))?;
                let compat = self.evaluate_manifest_compat(manifest);
                if compat.state == crate::manifest::CompatibilityState::Incompatible {
                    return Err(format!(
                        "plugin '{key}' is incompatible: {}",
                        compat
                            .reason
                            .as_deref()
                            .unwrap_or("engine constraint mismatch")
                    ));
                }
                check_dependencies(
                    manifest,
                    &all,
                    &mut BTreeSet::new(),
                    &mut BTreeSet::new(),
                    &mut BTreeSet::new(),
                )?;
            }
            return Ok(affected);
        }
        removal_scope(&catalog, affected, cascade)
    }

    // A batch may disable the entire closure together. Validate its final
    // membership, independent of input row order, before committing the CAS.
    pub(super) async fn validate_cluster_membership(
        &self,
        snap: &ClusterDesiredSnapshot,
        mutation: &ClusterDesiredMutation,
    ) -> Result<(), String> {
        let mut next = snap.clone();
        next.rows.retain(|r| {
            !mutation.delete_rows.contains(&r.row_id)
                && !mutation.upsert_rows.iter().any(|v| v.row_id == r.row_id)
        });
        next.rows.extend(mutation.upsert_rows.iter().cloned());
        let patch = super::projection::build_patch_from_snapshot(&next);
        let all: Vec<_> = self
            .desired_catalog(&next)
            .await?
            .into_values()
            .filter(|m| {
                patch.is_enabled(
                    &m.id,
                    next.packages.iter().any(|pkg| pkg.plugin_id == m.id)
                        || self.is_default_enabled(&m.id),
                )
            })
            .collect();
        let mut done = BTreeSet::new();
        for m in &all {
            check_dependencies(
                m,
                &all,
                &mut BTreeSet::new(),
                &mut done,
                &mut BTreeSet::new(),
            )
            .map_err(|e| format!("{}: {e}", m.id))?;
        }
        Ok(())
    }

    pub(super) async fn validate_desired_releases(
        &self,
        snap: &ClusterDesiredSnapshot,
        mutation: &mut ClusterDesiredMutation,
        candidates: &[&PluginManifestV2],
    ) -> Result<(), String> {
        let mut patch = super::projection::build_patch_from_snapshot(snap);
        for row in &mutation.upsert_rows {
            patch.plugins.entry(row.row_id.clone()).or_default().enabled = Some(row.enabled);
        }
        let existing = self.desired_catalog(snap).await?;
        let is_enabled = |id: &str| {
            patch.is_enabled(
                id,
                snap.packages.iter().any(|pkg| pkg.plugin_id == id) || self.is_default_enabled(id),
            )
        };
        let mut catalog: BTreeMap<_, _> = existing
            .iter()
            .filter(|(id, _)| is_enabled(id))
            .map(|(id, m)| (id.clone(), m.clone()))
            .collect();
        let mut replaced = BTreeMap::new();
        let mut unique = BTreeSet::new();
        for &candidate in candidates {
            if !unique.insert(&candidate.id) {
                return Err(format!("duplicate release for {}", candidate.id));
            }
            if is_enabled(&candidate.id) {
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
            let mut missing = BTreeSet::new();
            check_dependencies(
                candidate,
                &all,
                &mut BTreeSet::new(),
                &mut BTreeSet::new(),
                &mut missing,
            )?;
            if let Some(old) = existing.get(&candidate.id).filter(|old| {
                old.runtime.parallel
                    && candidate.runtime.parallel
                    && snap.packages.iter().any(|p| p.plugin_id == candidate.id)
            }) {
                if self.uses_session_pair(candidate)? {
                    self.pair_can_share_mount(old, candidate)?;
                }
            }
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

// Only remove consumers that would lose their last compatible provider. An
// older writer may have admitted two providers; allow a repair that removes
// one without cascading into consumers of the surviving implementation.
fn removal_scope(
    catalog: &BTreeMap<String, PluginManifestV2>,
    mut affected: Vec<String>,
    cascade: bool,
) -> Result<Vec<String>, String> {
    let mut cursor = 0;
    while cursor < affected.len() {
        if let Some(provider) = catalog.get(&affected[cursor]) {
            for consumer in catalog.values() {
                if !affected.contains(&consumer.id)
                    && consumer.dependencies.iter().any(|d| {
                        !d.optional
                            && provides(provider, &d.target)
                            && !catalog.values().any(|candidate| {
                                !affected.contains(&candidate.id)
                                    && candidate.id != consumer.id
                                    && provides(candidate, &d.target)
                                    && accepts_dependency(consumer, d, candidate)
                            })
                    })
                {
                    if !cascade {
                        return Err(format!(
                            "required dependency: {} depends on {}",
                            consumer.id, provider.id
                        ));
                    }
                    affected.push(consumer.id.clone());
                }
            }
        }
        cursor += 1;
    }
    Ok(affected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agistack_runtime::{PluginDependencySpec, PluginRuntimeKind};

    #[test]
    fn repair_an_ambiguous_graph_without_retiring_a_supported_consumer() {
        let plugin =
            |id: &str| PluginManifestV2::new(id, id, "1.0.0", PluginRuntimeKind::Declarative);
        let target = "capability:notes";
        let mut a = plugin("test.alpha");
        a.provides.push(target.into());
        let mut b = plugin("test.beta");
        b.provides.push(target.into());
        let mut consumer = plugin("test.consumer");
        consumer.dependencies.push(PluginDependencySpec {
            target: target.into(),
            version_range: Some("^1.0".into()),
            optional: false,
        });
        let mut catalog = BTreeMap::from([
            (a.id.clone(), a.clone()),
            (b.id.clone(), b.clone()),
            (consumer.id.clone(), consumer.clone()),
        ]);
        for cascade in [false, true] {
            assert_eq!(
                removal_scope(&catalog, vec![a.id.clone()], cascade).unwrap(),
                [a.id.as_str()]
            );
        }
        catalog.get_mut(&b.id).unwrap().version = "2.0.0".into();
        assert!(removal_scope(&catalog, vec![a.id.clone()], false).is_err());
        assert_eq!(
            removal_scope(&catalog, vec![a.id.clone()], true).unwrap(),
            [a.id, consumer.id]
        );
    }
}
