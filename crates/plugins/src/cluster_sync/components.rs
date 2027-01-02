//! A distribution envelope and its independently scoped execution identities
//! enter PG through one revision fence, including on bootstrap and rollback.
use serde_json::json;

use super::delivery::Replacement;
use super::install_review::Expected;
use super::now_millis;
use super::task_worker::VerifiedUploadPayload;
use crate::agipkg::automations::{COMPONENTS, ID, SOURCE};
use crate::cluster_backend::{
    ClusterDesiredMutation, ClusterDesiredPackageRecord, ClusterDesiredRowRecord,
    ClusterDesiredSnapshot, ClusterRowSource, ClusterTaskOperation, ClusterTaskRecord,
};
use crate::manager::PluginManager;
use crate::manifest::CompatibilityState;

// Before Cloud supported release ownership, an installation could contain
// a no-op parent alongside independently installed members. Preserve their
// ownership even when the embedded versions happen to be byte-identical.
// Remember the decision after the last standalone member is uninstalled.
const LEGACY_DETACHED: &str = "detached:legacy:";

fn detached(package: &ClusterDesiredPackageRecord) -> bool {
    package.plugin_id == ID && package.source.starts_with(LEGACY_DETACHED)
}

pub(super) fn standalone(snap: &ClusterDesiredSnapshot, id: &str) -> Result<(), String> {
    if snap
        .packages
        .iter()
        .any(|p| p.plugin_id == id && p.source == SOURCE)
    {
        return Err(format!("release {id} is managed by {ID}"));
    }
    Ok(())
}

pub(super) fn detach(
    snap: &ClusterDesiredSnapshot,
) -> Result<Vec<ClusterDesiredPackageRecord>, String> {
    let mut detached = Vec::new();
    for member in COMPONENTS {
        // Older Cloud workers could install only the envelope. Never
        // appropriate or delete a standalone package on their behalf.
        if let Some(old) = snap
            .packages
            .iter()
            .find(|p| p.plugin_id == member && p.source == SOURCE)
        {
            let mut release = old.clone();
            release.source = "local".into();
            release.parallel_revision = increment(old)?;
            release.updated_at_ms = now_millis();
            detached.push(release);
        }
    }
    Ok(detached)
}

fn increment(old: &ClusterDesiredPackageRecord) -> Result<i64, String> {
    old.parallel_revision
        .checked_add(1)
        .ok_or_else(|| "release revision overflow".into())
}

impl VerifiedUploadPayload {
    pub(super) fn desired(
        &self,
        previous: Option<&ClusterDesiredPackageRecord>,
    ) -> Result<ClusterDesiredPackageRecord, String> {
        let mut package = if let Some(old) = previous {
            let mut next = old.clone();
            if old.current_archive_sha256 != self.archive_sha256 {
                next.previous_archive_sha256 = Some(old.current_archive_sha256.clone());
                next.previous_dir_sha256 = Some(old.current_dir_sha256.clone());
                next.previous_version = Some(old.current_version.clone());
                next.parallel_revision = increment(old)?;
            } else if detached(old) || (self.source_label == SOURCE && old.source != SOURCE) {
                next.parallel_revision = increment(old)?;
            }
            next
        } else {
            return Ok(ClusterDesiredPackageRecord {
                plugin_id: self.manifest.id.clone(),
                installation_id: format!("inst-{}", uuid::Uuid::new_v4().simple()),
                parallel_revision: 1,
                current_archive_sha256: self.archive_sha256.clone(),
                current_dir_sha256: self.dir_sha256.clone(),
                current_version: self.manifest.version.clone(),
                previous_archive_sha256: None,
                previous_dir_sha256: None,
                previous_version: None,
                source: self.source_label.clone(),
                unavailable_optional_json: json!([]),
                updated_at_ms: now_millis(),
            });
        };
        package
            .current_archive_sha256
            .clone_from(&self.archive_sha256);
        package.current_dir_sha256.clone_from(&self.dir_sha256);
        package.current_version.clone_from(&self.manifest.version);
        package.source.clone_from(&self.source_label);
        package.updated_at_ms = now_millis();
        Ok(package)
    }

    pub(super) fn initial_row(&self) -> ClusterDesiredRowRecord {
        ClusterDesiredRowRecord {
            row_id: self.manifest.id.clone(),
            plugin_id: self.manifest.id.clone(),
            instance_key: None,
            source: ClusterRowSource::Installed,
            enabled: self.source_label != SOURCE,
            config_json: json!({}),
            config_revision: 1,
            granted_permissions_json: None,
            updated_at_ms: now_millis(),
        }
    }
}

impl PluginManager {
    pub(super) async fn check_envelope_transition(
        &self,
        old: &ClusterDesiredPackageRecord,
        signer: &str,
        version: &str,
        dir_sha: &str,
        rollback: bool,
    ) -> Result<(), String> {
        let rt = self
            .cluster_runtime()
            .ok_or("cluster backend unavailable")?;
        let art = rt
            .backend
            .state
            .get_artifact(&old.current_archive_sha256)
            .await?
            .ok_or("missing prior release")?;
        if !art.parallel
            || art.signer_key_id.as_deref() != Some(signer)
            || art.dir_sha256 != old.current_dir_sha256
        {
            return Err(
                "automation adoption requires a parallel release from the same publisher".into(),
            );
        }
        let before = semver::Version::parse(&old.current_version).map_err(|e| e.to_string())?;
        let after = semver::Version::parse(version).map_err(|e| e.to_string())?;
        if (!rollback && after < before) || (after == before && dir_sha != old.current_dir_sha256) {
            return Err(format!(
                "automation release version conflict for {}",
                old.plugin_id
            ));
        }
        Ok(())
    }

    pub(super) async fn include_components(
        &self,
        snap: &ClusterDesiredSnapshot,
        task: &ClusterTaskRecord,
        children: &[(String, Vec<u8>)],
        mutation: &mut ClusterDesiredMutation,
    ) -> Result<Vec<VerifiedUploadPayload>, String> {
        if !children.is_empty()
            && task.operation != ClusterTaskOperation::Install
            && snap.packages.iter().any(detached)
        {
            return Err(format!(
                "reinstall {ID} to adopt standalone components or uninstall the detached envelope"
            ));
        }
        let mut uploads = Vec::new();
        let rollback = task.operation == ClusterTaskOperation::Rollback;
        for (id, bytes) in children {
            let old = snap.packages.iter().find(|p| p.plugin_id == *id);
            if old.is_some() && mutation.prevent_retained_reclaim {
                return Err("adoption requires explicit installation".into());
            }
            let child = self
                .verify_cluster_bytes(
                    bytes.clone(),
                    SOURCE.to_owned(),
                    Expected::Unpinned,
                    snap.head.trust_generation,
                )
                .await?;
            if child.manifest.id != *id
                || self.evaluate_manifest_compat(&child.manifest).state
                    == CompatibilityState::Incompatible
            {
                return Err(format!("incompatible component {id}"));
            }
            let row = if let Some(old) = old {
                self.check_envelope_transition(
                    old,
                    &child.signer_key_id,
                    &child.manifest.version,
                    &child.dir_sha256,
                    rollback,
                )
                .await?;
                if old.source == SOURCE && old.current_dir_sha256 == child.dir_sha256 {
                    // The envelope selects the exact archive, including its
                    // encoding. Reject a repack before committing a revision
                    // the replicas cannot mount or losing the rollback slot.
                    if old.current_archive_sha256 != child.archive_sha256 {
                        return Err(format!(
                            "component archive changed without a new version: {id}"
                        ));
                    }
                    continue;
                }
                self.check_cluster_parallel_slots(old, &child.manifest, &child.dir_sha256)
                    .await?;
                // Outer approval never confers any new permission on a child.
                let mut member = task.clone();
                member.plugin_id = id.clone();
                member.request_json = json!({});
                self.cluster_replacement_row(
                    snap,
                    old,
                    &member,
                    Replacement {
                        manifest: &child.manifest,
                        trust: &child.trust,
                        binding: (!rollback).then_some(child.binding.as_str()),
                    },
                )
                .await?
            } else {
                if snap
                    .rows
                    .iter()
                    .any(|r| r.row_id == *id || r.plugin_id == *id)
                {
                    return Err(format!("conflicting installation for {id}"));
                }
                child.initial_row()
            };
            mutation.upsert_rows.push(row);
            mutation.upsert_packages.push(child.desired(old)?);
            uploads.push(child);
        }
        Ok(uploads)
    }

    pub(super) async fn finish_release_batch(
        &self,
        snap: &ClusterDesiredSnapshot,
        mutation: &mut ClusterDesiredMutation,
        uploads: &[&VerifiedUploadPayload],
        retained: Option<&agistack_runtime::PluginManifestV2>,
    ) -> Result<(), String> {
        let rt = self
            .cluster_runtime()
            .ok_or("cluster backend unavailable")?;
        let candidates: Vec<_> = uploads
            .iter()
            .map(|p| &p.manifest)
            .chain(retained)
            .collect();
        self.validate_desired_releases(snap, mutation, &candidates)
            .await?;
        for payload in uploads {
            mutation
                .activate_artifacts
                .extend(self.reserve_and_upload_artifact(payload, &rt).await?);
        }
        Ok(())
    }
}

/// PG tracks one monotonic revision per installation. A component adopted
/// after standalone upgrades can legitimately be ahead of its envelope.
/// Bind the selections by the signed archive bytes, not the revision numbers.
pub(super) fn verify_component_selection(
    snap: &ClusterDesiredSnapshot,
    packages: &std::collections::BTreeMap<String, crate::fiber_bridge::InstalledPackageState>,
) -> Result<(), String> {
    let Some(parent) = packages.get(ID) else {
        if snap.packages.iter().any(|p| p.source == SOURCE) {
            return Err("missing automation release".into());
        }
        return Ok(());
    };
    if parent.source.starts_with(LEGACY_DETACHED) {
        if snap.packages.iter().any(|p| p.source == SOURCE) {
            return Err("detached envelope cannot manage components".into());
        }
        return Ok(());
    }
    for id in COMPONENTS {
        let child = snap
            .packages
            .iter()
            .find(|p| p.plugin_id == id && p.source == SOURCE)
            .ok_or("missing managed automation component")?;
        // ensure_verified_desired_package has already authenticated the whole
        // envelope and each selected package against the current trust store.
        let embedded =
            crate::agipkg::read_archive(&parent.dir.join(format!("backend/{id}.agipkg")))?;
        if crate::agipkg::sha256(&embedded) != child.current_archive_sha256 {
            return Err(format!("automation component selection mismatch for {id}"));
        }
    }
    Ok(())
}

impl PluginManager {
    /// Old writers committed the envelope independently of the children.
    /// Materialize dormant children only for a parent-only installation.
    /// A mixed installation remains detached until an explicit install.
    /// Return true to reread PG after our CAS or another replica's mutation.
    pub(super) async fn expand_legacy_envelope(
        &self,
        snap: &ClusterDesiredSnapshot,
        rt: &super::ClusterPluginRuntime,
    ) -> Result<bool, String> {
        use crate::cluster_backend::{ClusterCommitOutcome, ClusterSyncHintKind};
        let Some(parent) = snap.packages.iter().find(|p| p.plugin_id == ID) else {
            return Ok(false);
        };
        if self.external_plugins_disabled()
            || detached(parent)
            || snap.packages.iter().any(|p| p.source == SOURCE)
        {
            return Ok(false);
        }
        // Retired members still own their retained namespaces. The storage
        // transaction also checks this at commit so a concurrent retirement
        // cannot be reclaimed between this lookup and our CAS.
        let has_independent_member = snap
            .packages
            .iter()
            .any(|p| COMPONENTS.contains(&p.plugin_id.as_str()))
            || snap.rows.iter().any(|r| {
                COMPONENTS.contains(&r.plugin_id.as_str())
                    || COMPONENTS.contains(&r.row_id.as_str())
            })
            || (rt.backend.state.atomic_retirement()
                && rt
                    .backend
                    .state
                    .list_retired_data()
                    .await?
                    .iter()
                    .any(|r| COMPONENTS.contains(&r.plugin_id.as_str())));
        let staged = self.ensure_verified_desired_package(parent, rt).await?;
        let mut mutation = ClusterDesiredMutation {
            expected_desired_revision: snap.head.desired_revision,
            artifact_gc_grace_ms: rt.backend.config.artifact_gc_grace_ms,
            prevent_retained_reclaim: true,
            ..Default::default()
        };
        if has_independent_member {
            let mut envelope = parent.clone();
            envelope.source = format!("{LEGACY_DETACHED}{}", parent.source);
            envelope.parallel_revision = increment(parent)?;
            envelope.updated_at_ms = now_millis();
            mutation.upsert_packages.push(envelope);
        } else {
            for id in COMPONENTS {
                let bytes = crate::agipkg::read_archive(
                    &staged.state.dir.join(format!("backend/{id}.agipkg")),
                )?;
                let child = self
                    .verify_cluster_bytes(
                        bytes,
                        SOURCE.into(),
                        Expected::Unpinned,
                        snap.head.trust_generation,
                    )
                    .await?;
                if child.manifest.id != id
                    || self.evaluate_manifest_compat(&child.manifest).state
                        == CompatibilityState::Incompatible
                    || staged
                        .ledger_rec
                        .package_trust
                        .as_ref()
                        .and_then(|trust| trust.signer_key_id.as_ref())
                        != Some(&child.signer_key_id)
                {
                    return Err(format!("incompatible managed component: {id}"));
                }
                // Dormant members may depend on a not-yet-installed provider.
                // cluster_toggle_scope validates the full graph before activation.
                mutation.upsert_rows.push(child.initial_row());
                mutation.upsert_packages.push(child.desired(None)?);
                mutation
                    .activate_artifacts
                    .extend(self.reserve_and_upload_artifact(&child, rt).await?);
            }
        }
        self.revalidate_mount(&staged.state)?;
        if let ClusterCommitOutcome::Committed(head) =
            rt.backend.state.commit_desired_mutation(&mutation).await?
        {
            self.notify_cluster_hint(
                head.desired_revision,
                head.trust_generation,
                ClusterSyncHintKind::DesiredRevision,
            )
            .await;
        }
        Ok(true)
    }
}
