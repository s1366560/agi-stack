//! Signed updates are reviewed against effective grants, including previous revocations.
//! Only the host computes capabilities. The client echoes a preview, never a grant list.
use super::*;
use crate::{agipkg::PackageTrust, PluginUpdateReviewDto as Review};
use agistack_runtime::{permission_matches, PluginManifestV2};
use futures::{stream, StreamExt, TryStreamExt};
use std::{
    collections::BTreeSet,
    sync::atomic::{AtomicU64, Ordering},
};

const STALE: &str = "plugin update changed, check updates and review again";
const TRUST: &str = "update requires trusted signed packages";

struct ReviewBasis {
    version: String,
    signer: String,
    grants: Vec<String>,
    notification_granted: bool,
    digest: String,
}

pub(super) struct Approval {
    review: Review,
    revision: u64,
    // The FIFO advances this only on successful publication within this exact batch.
    expected: Arc<AtomicU64>,
}

impl Approval {
    pub(super) fn committed(&self) {
        self.expected.fetch_add(1, Ordering::SeqCst);
    }
}

fn signer(trust: &PackageTrust) -> Result<&str, String> {
    if !trust.trusted || !trust.portable || trust.risk_accepted {
        return Err(TRUST.into());
    }
    trust
        .signer_key_id
        .as_deref()
        .filter(|k| !k.is_empty())
        .ok_or_else(|| TRUST.into())
}

impl PluginManager {
    /// Reopen the installed release so a revoked publisher or modified installation
    /// cannot serve as the basis for an approval, even after preview.
    fn review_basis(&self, id: &str) -> Result<ReviewBasis, String> {
        let pkg = self.disk_package_for(id);
        let (record, parallel) = {
            let ledger = self.ledger.read().map_err(|_| STALE)?;
            (
                ledger.packages.get(id).ok_or(STALE)?.clone(),
                ledger.parallel.contains_key(id),
            )
        };
        let previous = signer(record.package_trust.as_ref().ok_or(TRUST)?)?;
        let (old, binding) = if let Some(pkg) = &pkg {
            let (old, binding) = if parallel {
                let saved = self.open_artifact(id, &record)?;
                (saved.manifest, saved.package_binding)
            } else {
                self.read_installed(&pkg.dir)?
            };
            if old != pkg.manifest || old.id != id || pkg.package_binding != binding {
                return Err(STALE.into());
            }
            (old, binding)
        } else {
            let (old, binding) = self.skipped_guest(id).ok_or(STALE)?;
            (old, Some(binding))
        };
        let patch = self.patch.read().map_err(|_| STALE)?;
        let grants = patch.granted_permissions_for(id, &old.permissions.required);
        let state = serde_json::to_vec(&(
            &record,
            pkg.is_some(),
            binding.ok_or(STALE)?,
            patch.is_enabled(id, true),
            &grants,
        ))
        .map_err(|_| STALE)?;
        Ok(ReviewBasis {
            version: old.version,
            signer: previous.to_owned(),
            notification_granted: old.ui.notifications.is_some()
                && grants
                    .iter()
                    .any(|g| g == agistack_runtime::manifest::PERM_UI_NOTIFY),
            grants,
            digest: crate::market_download::sha256_hex(&state),
        })
    }

    fn review_token(review: &Review, basis: &str, revision: u64) -> Result<String, String> {
        let mut unsigned = review.clone();
        unsigned.review_token.clear();
        // The only editable field. The signed declaration, prior grant and
        // release identity remain bound to this exact review.
        unsigned.allow_notifications = None;
        let bytes =
            serde_json::to_vec(&("update-v1", unsigned, basis, revision)).map_err(|_| STALE)?;
        Ok(crate::market_download::sha256_hex(&bytes))
    }

    pub(crate) fn update_review(
        &self,
        candidate: &PluginManifestV2,
        trust: &PackageTrust,
        digest: &str,
    ) -> Result<Review, String> {
        self.review_at(candidate, trust, digest, self.patch_revision()?, None)
    }

    pub(crate) fn review_at(
        &self,
        candidate: &PluginManifestV2,
        trust: &PackageTrust,
        digest: &str,
        revision: u64,
        rollback: Option<u64>,
    ) -> Result<Review, String> {
        let signer_key_id = signer(trust)?.to_owned();
        let basis = self.review_basis(&candidate.id)?;
        // Rollbacks refer to the retained signed artifact, including a prior
        // build of the same version. Their reviews cannot authorize an update.
        let basis_digest = match rollback {
            Some(release) => format!("rollback-v1:{release}:{}", basis.digest),
            None if SemVer::parse(&candidate.version)? > SemVer::parse(&basis.version)? => {
                basis.digest
            }
            None => return Err(STALE.into()),
        };
        let missing_permissions = candidate
            .permissions
            .required
            .iter()
            .filter(|p| !basis.grants.iter().any(|g| permission_matches(g, p)))
            .cloned()
            .collect();
        let mut review = Review {
            plugin_id: candidate.id.clone(),
            current_version: basis.version,
            target_version: candidate.version.clone(),
            previous_signer_key_id: basis.signer,
            signer_key_id,
            expected_sha256: digest.to_owned(),
            missing_permissions,
            permissions_optional: Some(candidate.permissions.optional.clone()),
            notification_granted: candidate
                .ui
                .notifications
                .as_ref()
                .map(|_| basis.notification_granted),
            allow_notifications: None,
            review_token: String::new(),
        };
        review.review_token = Self::review_token(&review, &basis_digest, revision)?;
        Ok(review)
    }

    /// Called after archive verification, while holding the profile lock.
    pub(super) fn verify_approval<'a>(
        &self,
        manifest: &PluginManifestV2,
        trust: &PackageTrust,
        digest: Option<&str>,
        approval: &'a Approval,
        rollback: Option<u64>,
    ) -> Result<Vec<&'a str>, String> {
        if self.patch_revision()? != approval.expected.load(Ordering::SeqCst) {
            return Err(STALE.into());
        }
        let mut actual = self.review_at(
            manifest,
            trust,
            digest.ok_or(STALE)?,
            approval.revision,
            rollback,
        )?;
        actual.allow_notifications = approval.review.allow_notifications;
        if actual != approval.review {
            return Err(STALE.into());
        }
        Ok(approval
            .review
            .missing_permissions
            .iter()
            .map(String::as_str)
            .collect())
    }

    pub(crate) fn validate_review(&self, review: &Review, revision: u64) -> Result<(), String> {
        let basis = self.review_basis(&review.plugin_id)?;
        if (review.allow_notifications.is_some() && review.notification_granted.is_none())
            || review.current_version != basis.version
            || review.previous_signer_key_id != basis.signer
            || review.review_token != Self::review_token(review, &basis.digest, revision)?
        {
            return Err(STALE.into());
        }
        Ok(())
    }

    /// Use the retained files even when the market is offline. The review
    /// expires on either a profile change or a change of the selected release.
    pub fn rollback_review(&self, id: &str, release: u64) -> Result<Review, String> {
        crate::task_queue::package_step(|| {
            let previous = self.rollback_target(id, release)?;
            let pkg = self.open_artifact(id, &previous)?;
            // Even an unchanged grant set needs a target version and a pinned preview.
            self.review_at(
                &pkg.manifest,
                previous.package_trust.as_ref().ok_or(TRUST)?,
                pkg.package_binding.as_deref().ok_or(STALE)?,
                self.patch_revision()?,
                Some(release),
            )
        })
    }

    pub fn enqueue_confirmed_rollback(
        self: &Arc<Self>,
        id: &str,
        release: u64,
        review: Review,
    ) -> Result<PluginTaskSnapshot, String> {
        let revision = self.patch_revision()?;
        if self.rollback_review(id, release)? != review {
            return Err(STALE.into());
        }
        self.queue_rollback(
            id,
            release,
            Some(Approval {
                review,
                revision,
                expected: Arc::new(AtomicU64::new(revision)),
            }),
        )
    }

    pub fn enqueue_confirmed_update(
        self: &Arc<Self>,
        id: &str,
        request: PluginUpdateRequest,
        review: Review,
    ) -> Result<PluginTaskSnapshot, String> {
        if review.plugin_id != id
            || request.expected_sha256.as_ref() != Some(&review.expected_sha256)
            || request
                .target_version
                .as_ref()
                .is_some_and(|v| v != &review.target_version)
            || request.allow_incompatible
            || request.accept_risk
            || request.allow_downgrade
            || request.force
        {
            return Err(STALE.into());
        }
        let revision = self.patch_revision()?;
        self.validate_review(&review, revision)?;
        self.queue_update(
            id,
            request,
            UpdateExecutionOptions {
                allow_notifications: review.allow_notifications,
                approval: Some(Approval {
                    review,
                    revision,
                    expected: Arc::new(AtomicU64::new(revision)),
                }),
                ..Default::default()
            },
        )
    }

    pub async fn preview_updates(&self, ids: Vec<String>) -> Result<Vec<Review>, String> {
        let candidates = self.selected_updates(&ids).await?;
        let revision = self.patch_revision()?;
        // A large archive must not hold a download slot after another
        // review finishes. Restore the catalog order before returning.
        let mut reviews: Vec<_> = stream::iter(candidates.into_iter().enumerate())
            .map(|(position, candidate)| async move {
                self.inspect_update_candidate(&candidate)
                    .await
                    .map(|review| (position, review))
            })
            .buffer_unordered(4)
            .try_collect()
            .await?;
        if revision != self.patch_revision()? {
            return Err(STALE.into());
        }
        reviews.sort_unstable_by_key(|(position, _)| *position);
        Ok(reviews.into_iter().map(|(_, review)| review).collect())
    }

    /// Preview a batch of updates without failing the entire request when one
    /// plugin download, trust check, or compatibility check fails.
    pub async fn preview_updates_batch(
        &self,
        ids: Vec<String>,
    ) -> Result<crate::PluginUpdatePreviewBatch, String> {
        let candidates = self.selected_updates(&ids).await?;
        let revision = self.patch_revision()?;
        let outcomes: Vec<_> = stream::iter(candidates.into_iter().enumerate())
            .map(|(position, candidate)| async move {
                let id = candidate.plugin_id.clone();
                let ver = candidate.latest_version.clone();
                match self.inspect_update_candidate(&candidate).await {
                    Ok(review) => (position, Ok(review)),
                    Err(error) => (
                        position,
                        Err(crate::PluginUpdatePreviewError {
                            plugin_id: id,
                            target_version: Some(ver),
                            error,
                        }),
                    ),
                }
            })
            .buffer_unordered(4)
            .collect()
            .await;
        if revision != self.patch_revision()? {
            return Err(STALE.into());
        }
        let mut reviews = Vec::new();
        let mut errors = Vec::new();
        for (pos, outcome) in outcomes {
            match outcome {
                Ok(review) => reviews.push((pos, review)),
                Err(error) => errors.push((pos, error)),
            }
        }
        reviews.sort_unstable_by_key(|(pos, _)| *pos);
        errors.sort_unstable_by_key(|(pos, _)| *pos);
        Ok(crate::PluginUpdatePreviewBatch {
            reviews: reviews.into_iter().map(|(_, r)| r).collect(),
            errors: errors.into_iter().map(|(_, e)| e).collect(),
        })
    }

    async fn inspect_update_candidate(
        &self,
        candidate: &crate::PluginUpdateCandidate,
    ) -> Result<Review, String> {
        let id = &candidate.plugin_id;
        let spec = format!("{id}@{}", candidate.latest_version);
        let remote = self
            .market
            .resolve_remote_download_preferring_index(&spec, Some(&candidate.index_id))
            .await?
            .ok_or_else(|| format!("no market archive for {spec}"))?;
        let report = self
            .inspect_remote(&remote, true)
            .await
            .map_err(|e| format!("{spec}: {e}"))?;
        if report.compatibility.state == CompatibilityState::Incompatible {
            return Err(format!("{spec} is incompatible, inspect separately"));
        }
        let review = report
            .update_review
            .ok_or_else(|| format!("{spec}: {}", report.entry_error.as_deref().unwrap_or(TRUST)))?;
        if review.plugin_id != *id
            || review.target_version != candidate.latest_version
            || review.current_version != candidate.current_version
        {
            return Err(STALE.into());
        }
        Ok(review)
    }

    async fn selected_updates(
        &self,
        ids: &[String],
    ) -> Result<Vec<crate::PluginUpdateCandidate>, String> {
        let wanted: BTreeSet<_> = ids.iter().collect();
        if self.external_plugins_disabled() || ids.is_empty() || wanted.len() != ids.len() {
            return Err("expected a non-empty selection of distinct plugin updates".into());
        }
        let candidates: Vec<_> = self
            .check_updates(false)
            .await?
            .into_iter()
            .filter(|item| wanted.contains(&item.plugin_id))
            .collect();
        if candidates.len() != ids.len() {
            return Err(STALE.into());
        }
        Ok(candidates)
    }

    pub async fn enqueue_confirmed_updates(
        self: &Arc<Self>,
        reviews: Vec<Review>,
    ) -> Result<Vec<PluginTaskSnapshot>, String> {
        self.ensure_writes_allowed()?;
        let ids: Vec<_> = reviews.iter().map(|r| r.plugin_id.clone()).collect();
        let candidates = self.selected_updates(&ids).await?;
        let mut pending = Vec::new();
        // Validate the entire selection before placing the first item on the FIFO.
        for candidate in candidates {
            let id = candidate.plugin_id;
            let review = reviews.iter().find(|r| r.plugin_id == id).ok_or(STALE)?;
            if review.target_version != candidate.latest_version
                || review.current_version != candidate.current_version
            {
                return Err(STALE.into());
            }
            let spec = format!("{id}@{}", candidate.latest_version);
            let remote = self
                .market
                .resolve_remote_download_preferring_index(&spec, Some(&candidate.index_id))
                .await?
                .ok_or(STALE)?;
            let peeked = self.peek_candidate_manifest(&remote);
            pending.push((review.clone(), remote, peeked));
        }
        let _serial = self.lock_profile().await?;
        let revision = self.patch_revision()?;
        let expected = Arc::new(AtomicU64::new(revision));
        crate::task_queue::package_step(|| {
            pending
                .iter()
                .try_for_each(|(review, _, _)| self.validate_review(review, revision))
        })?;

        // Build dependency-aware batch plan using cached candidate manifests
        // (providers first; lockstep breaking edges merged into atomic groups).
        let mut by_id = std::collections::BTreeMap::new();
        let mut nodes = Vec::with_capacity(pending.len());
        for (order, (review, remote, candidate)) in pending.into_iter().enumerate() {
            let current = self
                .manifest_for(&review.plugin_id)
                .or_else(|| self.skipped_guest(&review.plugin_id).map(|(m, _)| m));
            if let Some(current) = current {
                nodes.push(super::batch_group::BatchNode {
                    id: review.plugin_id.clone(),
                    order,
                    current,
                    candidate,
                });
            }
            by_id.insert(review.plugin_id.clone(), (review, remote));
        }
        let planned = if nodes.len() == by_id.len() && nodes.len() > 1 {
            super::batch_group::plan_update_batch(&nodes)
        } else {
            by_id
                .keys()
                .cloned()
                .map(super::batch_group::PlannedUnit::Single)
                .collect()
        };

        let mut jobs = Vec::with_capacity(planned.len());
        for unit in planned {
            match unit {
                super::batch_group::PlannedUnit::Single(id) => {
                    let Some((review, remote)) = by_id.remove(&id) else {
                        continue;
                    };
                    jobs.push(self.prepare_update(
                        &review.plugin_id,
                        PluginUpdateRequest {
                            target_version: Some(review.target_version.clone()),
                            expected_sha256: Some(review.expected_sha256.clone()),
                            ..Default::default()
                        },
                        UpdateExecutionOptions {
                            allow_notifications: review.allow_notifications,
                            approval: Some(Approval {
                                review: review.clone(),
                                revision,
                                expected: expected.clone(),
                            }),
                            pinned_remote: Some(remote),
                            ..Default::default()
                        },
                    )?);
                }
                super::batch_group::PlannedUnit::AtomicGroup(member_ids) => {
                    let mut group_specs = Vec::with_capacity(member_ids.len());
                    for id in member_ids {
                        if let Some((review, remote)) = by_id.remove(&id) {
                            group_specs.push(super::batch_group::GroupUpdateSpec {
                                approval: Approval {
                                    review: review.clone(),
                                    revision,
                                    expected: expected.clone(),
                                },
                                review,
                                remote,
                            });
                        }
                    }
                    if group_specs.len() >= 2 {
                        jobs.push(self.prepare_atomic_update_group(group_specs)?);
                    } else if let Some(single) = group_specs.pop() {
                        jobs.push(self.prepare_update(
                            &single.review.plugin_id,
                            PluginUpdateRequest {
                                target_version: Some(single.review.target_version.clone()),
                                expected_sha256: Some(single.review.expected_sha256.clone()),
                                ..Default::default()
                            },
                            UpdateExecutionOptions {
                                allow_notifications: single.review.allow_notifications,
                                approval: Some(single.approval),
                                pinned_remote: Some(single.remote),
                                ..Default::default()
                            },
                        )?);
                    }
                }
            }
        }
        self.tasks.enqueue_batch(jobs)
    }
}
