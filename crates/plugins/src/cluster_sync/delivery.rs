//! Pin a queued review to the authenticated directory and the installation it
//! replaces. Only the desired-state CAS can make the recalculated grants live.
use std::collections::BTreeMap;
use std::time::Duration;

use agistack_runtime::{permission_matches, upgrade::PluginDrain, PluginManifestV2};

use super::reconciler::build_patch_from_snapshot;
use crate::agipkg::PackageTrust;
use crate::cluster_backend::{
    ClusterDesiredPackageRecord, ClusterDesiredRowRecord, ClusterDesiredSnapshot, ClusterTaskRecord,
};
use crate::fiber_bridge::{InstalledPackageState, PluginUpdateReviewDto};
use crate::lifecycle::install::{
    delivery::validate_data_transition,
    intent::replacement_grants,
    parallel::parallel_checks::{adapter_cutover, classify_replacement, validate_consumers},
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
        let _lock = self.lock_profile().await?;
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
            classify_replacement(&before, manifest, &approved, binding.is_none())?;
        } else if art.signer_key_id != trust.signer_key_id && review.is_none() {
            return Err("publisher change requires review".into());
        }
        if manifest.delivery.is_some() || before.delivery.is_some() {
            validate_consumers(&before, manifest, &self.kernel.active_manifests())?;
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
            old_grants,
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
        row.granted_permissions_json = (row.granted_permissions_json.is_some()
            || grants != manifest.permissions.required)
            .then(|| serde_json::json!(grants));
        row.updated_at_ms = super::now_millis();
        Ok(row)
    }

    /// Each replica closes admission only on the exact activation being
    /// replaced. A failed staging attempt drops the guards and reopens it.
    pub(super) async fn drain_cluster_migrations(
        &self,
        packages: &BTreeMap<String, InstalledPackageState>,
    ) -> Result<Vec<PluginDrain>, String> {
        let mut guards = Vec::new();
        for (id, pkg) in packages {
            let Some(before) = self.kernel.active_manifest(id) else {
                continue;
            };
            validate_data_transition(&before, &pkg.manifest)?;
            if !adapter_cutover(&before, &pkg.manifest) {
                continue;
            }
            if self.has_instances(id) || self.kernel.has_retired_executions(id) {
                return Err("plugin_manager/parallel_slots_busy".into());
            }
            let guard = tokio::time::timeout(Duration::from_secs(30), self.kernel.drain_plugin(id))
                .await
                .map_err(|_| "plugin_manager/parallel_slots_busy: active calls")?
                .map_err(|err| err.to_string())?;
            guards.push(guard);
        }
        Ok(guards)
    }
}
