//! Pin a queued review to the authenticated directory and the installation it
//! replaces. Only the desired-state CAS can make the recalculated grants live.
use std::collections::BTreeMap;
use std::time::Duration;

use agistack_runtime::{permission_matches, upgrade::PluginDrain, PluginManifestV2};

use super::parallel::canonical_grants;
use super::reconciler::build_patch_from_snapshot;
use crate::agipkg::PackageTrust;
use crate::cluster_backend::{
    ClusterArtifactGcState, ClusterDesiredPackageRecord, ClusterDesiredRowRecord,
    ClusterDesiredSnapshot, ClusterHeadRecord, ClusterTaskRecord,
};
use crate::config::patch::ProfilePatchFile;
use crate::fiber_bridge::{InstalledPackageState, PluginUpdateReviewDto};
use crate::lifecycle::install::{
    delivery::validate_data_transition,
    intent::replacement_grants,
    parallel::parallel_checks::{adapter_cutover, classify_replacement, ReplacementMode},
};
use crate::manager::PluginManager;
use crate::manifest::CompatibilityState;

const STALE: &str = "cluster update changed, review again";

pub(super) struct Replacement<'a> {
    pub(super) manifest: &'a PluginManifestV2,
    pub(super) trust: &'a PackageTrust,
    /// None only for a rollback to the exact signed slot.
    pub(super) binding: Option<&'a str>,
}

// Restrict the non-draining exception to reversing one reviewed literal
// endpoint addition. No event, service, runtime or execution grant changes.
// Callers have already checked the exact signed rollback slot.
pub(super) fn removes_only_registration(
    before: &PluginManifestV2,
    next: &PluginManifestV2,
    live: &[String],
    grants: &[String],
) -> bool {
    use agistack_runtime::{security::literal_route_grant, RouteAuthMode, RouteResponseMode};
    let Some([route]) = before.routes.strip_prefix(next.routes.as_slice()) else {
        return false;
    };
    let registration = format!("route:register:{}", route.path);
    if !literal_route_grant(&registration)
        || !matches!(route.method.as_str(), "POST" | "GET")
        || route.auth != RouteAuthMode::Required
        || route.response_mode != RouteResponseMode::Unary
        || route
            .permission
            .as_ref()
            .is_none_or(|p| p.is_empty() || p.contains('*'))
        || !before.permissions.required.contains(&registration)
        || !live.contains(&registration)
        || grants
            .iter()
            .any(|g| !live.contains(g) || permission_matches(g, &registration))
        || live
            .iter()
            .any(|g| *g != registration && !grants.contains(g))
        || next.routes.iter().any(|r| r.path == route.path)
    {
        return false;
    }
    let mut reduced = before.clone();
    reduced.routes.pop();
    reduced.permissions.required.retain(|g| *g != registration);
    reduced.version.clone_from(&next.version);
    reduced == *next
}

// Only the exact rollback slot may remove a previously published surface.
// Some paired route changes classify as normal in the restoring direction
// alone. They still need to close admission before dropping the old grant.
fn rollback_needs_drain(
    before: &PluginManifestV2,
    next: &PluginManifestV2,
    live: &[String],
    grants: &[String],
) -> Result<bool, String> {
    let approved: Vec<_> = grants.iter().map(String::as_str).collect();
    let mode = classify_replacement(before, next, &approved, true)?;
    if removes_only_registration(before, next, live, grants) {
        return Ok(false);
    }
    Ok(mode != ReplacementMode::Normal
        || live.iter().any(|g| !grants.contains(g))
        || classify_replacement(before, next, &approved, false) != Ok(ReplacementMode::Normal))
}

impl PluginManager {
    pub(super) async fn cluster_replacement_row(
        &self,
        snap: &ClusterDesiredSnapshot,
        pkg: &ClusterDesiredPackageRecord,
        task: &ClusterTaskRecord,
        target: Replacement<'_>,
    ) -> Result<ClusterDesiredRowRecord, String> {
        let Replacement {
            manifest,
            trust,
            binding,
        } = target;
        let id = &manifest.id;
        let mut row = snap
            .rows
            .iter()
            .find(|r| &r.row_id == id)
            .cloned()
            .ok_or(STALE)?;
        let rt = self.cluster_runtime().ok_or(STALE)?;
        let art = rt
            .backend
            .state
            .get_artifact(&pkg.current_archive_sha256)
            .await?
            .ok_or(STALE)?;
        let before: PluginManifestV2 =
            serde_json::from_value(art.manifest_json).map_err(|_| STALE)?;
        if before.id != *id
            || before.version != pkg.current_version
            || art.dir_sha256 != pkg.current_dir_sha256
            || (before.runtime.parallel && !manifest.runtime.parallel)
        {
            return Err(STALE.into());
        }
        validate_data_transition(&before, manifest)?;
        if (manifest.delivery.is_some() || binding.is_none())
            && self.evaluate_manifest_compat(manifest).state == CompatibilityState::Incompatible
        {
            return Err("replacement incompatible with this host".into());
        }

        // A different replica may have performed the previous install. Never
        // form a review from a local projection behind the fenced PG snapshot.
        let review: Option<PluginUpdateReviewDto> = task
            .request_json
            .get("review")
            .map(|v| serde_json::from_value(v.clone()))
            .transpose()
            .map_err(|_| STALE)?
            .flatten();
        if review.is_some() && self.patch_revision()? != snap.head.desired_revision as u64 {
            Box::pin(self.reconcile_from_cluster_once()).await?;
        }
        let _lock = self.lock_cluster_profile().await?;
        let mut approved = Vec::new();
        // An install over an existing release can have a standalone consent
        // decision. The worker already verified the package binding and CAS.
        let mut notifications =
            binding.and_then(|_| task.request_json["allow_notifications"].as_bool());
        if let Some(review) = &review {
            let rev = task
                .request_json
                .get("review_revision")
                .and_then(|v| v.as_u64())
                .ok_or(STALE)?;
            if self.patch_revision()? != snap.head.desired_revision as u64
                || (task.batch_id.is_none() && self.patch_revision()? != rev)
                || (review.allow_notifications.is_some()
                    && !crate::lifecycle::permissions::declares_notifications(manifest))
            {
                return Err(STALE.into());
            }
            let mut actual = if let Some(binding) = binding {
                self.review_at(manifest, trust, binding, rev, None)?
            } else {
                self.rollback_review(id, pkg.parallel_revision as u64)?
            };
            actual.allow_notifications = review.allow_notifications;
            if &actual != review
                || actual.target_version != manifest.version
                || Some(&actual.signer_key_id) != trust.signer_key_id.as_ref()
            {
                return Err(STALE.into());
            }
            approved.extend(review.missing_permissions.iter().map(String::as_str));
            notifications = review.allow_notifications.or(notifications);
        }
        let cutover = adapter_cutover(&before, manifest);
        if cutover {
            if art.signer_key_id.is_none()
                || art.signer_key_id != trust.signer_key_id
                || snap
                    .rows
                    .iter()
                    .any(|r| &r.plugin_id == id && &r.row_id != id)
            {
                return Err(
                    "adapter migration requires one installation and the same trusted publisher"
                        .into(),
                );
            }
        } else if art.signer_key_id != trust.signer_key_id && review.is_none() {
            return Err("publisher change requires review".into());
        }
        if cutover || before.runtime.parallel {
            classify_replacement(&before, manifest, &approved, binding.is_none())?;
        }
        let patch = build_patch_from_snapshot(snap);
        let old_grants = patch.granted_permissions_for(id, &before.permissions.required);
        if binding.is_none()
            && notifications == Some(true)
            && (!crate::lifecycle::permissions::declares_notifications(&before)
                || !old_grants
                    .iter()
                    .any(|g| g == agistack_runtime::manifest::PERM_UI_NOTIFY))
        {
            return Err("rollback cannot create notification consent".into());
        }
        let grants = replacement_grants(
            manifest,
            Some(&before),
            old_grants.clone(),
            &approved,
            notifications,
        );
        if manifest
            .permissions
            .required
            .iter()
            .any(|p| !grants.iter().any(|g| permission_matches(g, p)))
        {
            return Err("replacement requires explicit permission review".into());
        }
        if binding.is_none()
            && rollback_needs_drain(&before, manifest, &old_grants, &grants)?
            && (self.kernel.has_retired_executions(id)
                || self
                    .cluster_artifact_in_use(&before, &pkg.current_dir_sha256)
                    .await?)
        {
            return Err("plugin_manager/parallel_slots_busy".into());
        }
        row.granted_permissions_json = (row.granted_permissions_json.is_some()
            || grants != manifest.permissions.required)
            .then(|| serde_json::json!(grants));
        row.updated_at_ms = super::now_millis();
        Ok(row)
    }

    /// Restore only the retained artifact of this exact installation. A lower
    /// version number or an arbitrary removal of permissions is not a rollback.
    pub(super) fn restores_cluster_slot(
        &self,
        id: &str,
        from: &str,
        to: &str,
        installation: &str,
        revision: u64,
    ) -> bool {
        self.ledger.read().ok().is_some_and(|old| {
            old.packages.get(id).is_some_and(|p| p.sha256 == from)
                && old.parallel.get(id).is_some_and(|release| {
                    release.installation == installation
                        && release.revision < revision
                        && release.previous.as_ref().is_some_and(|p| p.sha256 == to)
                })
        })
    }

    /// Only defer the precise grant changes implied by a migration or a
    /// rollback. A separate withdrawal of consent takes immediate effect.
    pub(super) async fn pending_drained_replacement(
        &self,
        snap: &ClusterDesiredSnapshot,
        patch: &ProfilePatchFile,
        id: &str,
        signer: Option<&str>,
    ) -> Result<bool, String> {
        let Some(pkg) = snap.packages.iter().find(|p| p.plugin_id == id) else {
            return Ok(false);
        };
        let Some(rt) = self.cluster_runtime() else {
            return Ok(false);
        };
        let Some(mounted) = rt
            .mounted_packages
            .read()
            .map_err(|_| STALE)?
            .get(id)
            .cloned()
        else {
            return Ok(false);
        };
        if mounted.installation != pkg.installation_id
            || mounted.dir_sha256 == pkg.current_dir_sha256
            || signer.is_none()
            || self.has_instances(id)
        {
            return Ok(false);
        }
        let Some(before) = self.kernel.active_manifest(id) else {
            return Ok(false);
        };
        let art = rt
            .backend
            .state
            .get_artifact(&pkg.current_archive_sha256)
            .await?
            .ok_or(STALE)?;
        if art.gc_state != ClusterArtifactGcState::Active
            || art.signer_key_id.as_deref() != signer
            || art.plugin_id != id
            || art.archive_sha256 != pkg.current_archive_sha256
            || art.dir_sha256 != pkg.current_dir_sha256
            || art.version != pkg.current_version
        {
            return Ok(false);
        }
        let next: PluginManifestV2 =
            serde_json::from_value(art.manifest_json).map_err(|_| STALE)?;
        let restoring = pkg.previous_dir_sha256.as_ref() == Some(&mounted.dir_sha256)
            && self.restores_cluster_slot(
                id,
                &mounted.dir_sha256,
                &pkg.current_dir_sha256,
                &pkg.installation_id,
                pkg.parallel_revision.max(0) as u64,
            );
        if next.id != id
            || next.version != pkg.current_version
            || !(restoring || adapter_cutover(&before, &next))
            || validate_data_transition(&before, &next).is_err()
        {
            return Ok(false);
        }
        let grants = canonical_grants(patch, id, &next);
        let approved: Vec<_> = next
            .permissions
            .required
            .iter()
            .map(String::as_str)
            .collect();
        if classify_replacement(&before, &next, &approved, true).is_err() {
            return Ok(false);
        }
        let mut expected = replacement_grants(
            &next,
            Some(&before),
            self.kernel.permissions().plugin_grants(id),
            &approved,
            None,
        );
        expected.sort_unstable();
        Ok(expected == grants)
    }

    /// Recheck each locally verified pair. Lagging replicas can skip one or
    /// more intermediate releases, including the first adapter migration.
    pub(super) async fn drain_cluster_migrations(
        &self,
        packages: &BTreeMap<String, InstalledPackageState>,
        ledger: &crate::log_store::InstalledVersionsLedger,
        mounted: &BTreeMap<String, String>,
        patch: &ProfilePatchFile,
        head: &ClusterHeadRecord,
        drain_timeout: Duration,
    ) -> Result<Option<BTreeMap<String, PluginDrain>>, String> {
        let mut guards = BTreeMap::new();
        for (id, pkg) in packages {
            let Some(before) = self.kernel.active_manifest(id) else {
                continue;
            };
            let Some(digest) = mounted.get(id) else {
                // A different installation cannot inherit the old authority.
                continue;
            };
            validate_data_transition(&before, &pkg.manifest)?;
            let current = ledger.packages.get(id).ok_or(STALE)?;
            if current.sha256 == *digest {
                continue;
            }
            let migration = adapter_cutover(&before, &pkg.manifest);
            let restoring = ledger.parallel.get(id).is_some_and(|release| {
                release
                    .previous
                    .as_ref()
                    .is_some_and(|p| p.sha256 == *digest)
                    && self.restores_cluster_slot(
                        id,
                        digest,
                        &current.sha256,
                        &release.installation,
                        release.revision,
                    )
            });
            if !migration && !restoring {
                continue;
            }
            let grants = canonical_grants(patch, id, &pkg.manifest);
            if migration {
                let approved: Vec<_> = grants.iter().map(String::as_str).collect();
                classify_replacement(&before, &pkg.manifest, &approved, true)?;
            } else if !rollback_needs_drain(
                &before,
                &pkg.manifest,
                &self.kernel.permissions().plugin_grants(id),
                &grants,
            )? {
                continue;
            }
            if !self.same_mounted_publisher(id, digest, current) {
                return Err("drained replacement requires the same trusted publisher".into());
            }
            if self.has_instances(id)
                || self.kernel.has_retired_executions(id)
                || self.cluster_artifact_in_use(&before, digest).await?
            {
                return Err("plugin_manager/parallel_slots_busy".into());
            }
            let Some(guard) =
                tokio::time::timeout(drain_timeout, self.drain_current_snapshot(id, head))
                    .await
                    .map_err(|_| "plugin_manager/parallel_slots_busy: active calls")??
            else {
                return Ok(None);
            };
            guards.insert(id.clone(), guard);
        }
        Ok(Some(guards))
    }

    // Only drained replacements poll. A reconcile holds the single-flight lock
    // while waiting for existing calls, so LISTEN cannot deliver a later
    // disable in this interval. Check once more at drain completion.
    async fn drain_current_snapshot(
        &self,
        id: &str,
        head: &ClusterHeadRecord,
    ) -> Result<Option<PluginDrain>, String> {
        let rt = self.cluster_runtime().ok_or(STALE)?;
        let drain = self.kernel.drain_plugin(id);
        tokio::pin!(drain);
        loop {
            let drained = tokio::select! {
                guard = &mut drain => Some(guard.map_err(|e| e.to_string())?),
                _ = tokio::time::sleep(Duration::from_millis(250)) => None,
            };
            let current = rt.backend.state.get_head().await?.ok_or(STALE)?;
            if current.desired_revision != head.desired_revision
                || current.trust_generation != head.trust_generation
                || self.external_plugins_disabled()
            {
                return Ok(None);
            }
            if drained.is_some() {
                return Ok(drained);
            }
        }
    }
}
