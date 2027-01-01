//! Atomic lockstep dependency-group installation for plugin updates.
use std::collections::BTreeSet;
use std::sync::Arc;

use agistack_runtime::{is_valid_plugin_id, permission_matches, PluginManifestV2};
use chrono::Utc;
use serde_json::json;

#[path = "batch_group_plan.rs"]
mod plan;
pub(super) use plan::{plan_update_batch, BatchNode, PlannedUnit};

use super::approval::Approval;
use super::parallel::parallel_checks::{
    check_dependencies, classify_replacement, validate_consumers, ReplacementMode,
};
use super::{
    agipkg, compute_dir_sha256, download_remote_archive, verify_package_entries,
    InstalledVersionRecord, PluginManager, PluginTaskKind, TaskCompletion, TaskContext,
    TempDirCleanup,
};
use crate::log_store::ParallelRelease;
use crate::manifest::CompatibilityState;
use crate::market_packs::provides;
use crate::task_queue::PreparedTask;
use crate::{PluginUpdateReviewDto, ResolvedRemotePackage};

const GROUP_BUSY: &str =
    "plugin_manager/parallel_slots_busy: prepared, waiting for previous tasks or panels to finish";

pub(super) struct GroupUpdateSpec {
    pub review: PluginUpdateReviewDto,
    pub remote: ResolvedRemotePackage,
    pub approval: Approval,
}

impl PluginManager {
    /// Extract the manifest from a cached reviewed archive without consuming it
    /// from `reviewed_archives`. Returns `None` if unavailable or unreadable.
    pub(super) fn peek_candidate_manifest(
        &self,
        remote: &ResolvedRemotePackage,
    ) -> Option<PluginManifestV2> {
        let bytes = self.reviewed_archives.peek(remote)?;
        let portable = remote.requires_portable_package();
        let dir = self
            .profile_dir
            .join("staging")
            .join(format!("peek-{}", uuid::Uuid::new_v4().simple()));
        let _cleanup = TempDirCleanup::new(dir.clone());
        agipkg::extract(&bytes, &dir, portable).ok()?;
        crate::manifest::load_package_manifest(&dir).ok()
    }

    // A release envelope carries its own atomic publication. The dependency
    // group installer operates on individual releases and cannot unpack it.
    pub(super) fn check_atomic_group_member(&self, id: &str) -> Result<(), String> {
        if id == agipkg::automations::ID {
            return Err("update automations as a single release".into());
        }
        self.check_component_owner(id)
    }

    pub(super) fn prepare_atomic_update_group(
        self: &Arc<Self>,
        members: Vec<GroupUpdateSpec>,
    ) -> Result<PreparedTask, String> {
        for member in &members {
            self.check_atomic_group_member(&member.review.plugin_id)?;
        }
        let group_id = format!(
            "pgroup-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        );
        let task_members: Vec<(String, String)> = members
            .iter()
            .map(|m| {
                (
                    m.review.plugin_id.clone(),
                    format!("{}@{}", m.review.plugin_id, m.review.target_version),
                )
            })
            .collect();
        let mgr = Arc::clone(self);
        Ok(PreparedTask::new_group(
            PluginTaskKind::Update,
            group_id,
            task_members,
            move |ctx| async move { mgr.execute_parallel_group_task(ctx, members).await },
        ))
    }

    async fn execute_parallel_group_task(
        &self,
        ctx: TaskContext,
        members: Vec<GroupUpdateSpec>,
    ) -> Result<TaskCompletion, String> {
        ctx.report(
            10,
            "staging",
            Some(format!(
                "Staging atomic dependency group ({} plugins)",
                members.len()
            )),
        );
        ctx.check_cancelled()?;

        struct StagedMember<'a> {
            spec: GroupUpdateSpec,
            _staging: TempDirCleanup,
            staging_dir: std::path::PathBuf,
            manifest: PluginManifestV2,
            trust: agipkg::PackageTrust,
            package_binding: Option<String>,
            sha256: String,
            _preflight: crate::lifecycle::disk_rows::ProcessPreflightGuard<'a>,
            pre_staged: crate::lifecycle::disk_rows::PreStagedArtifactGuard<'a>,
        }

        let mut staged = Vec::with_capacity(members.len());
        for spec in members {
            ctx.check_cancelled()?;
            let staging_dir = self
                .profile_dir
                .join("staging")
                .join(format!("stage-{}", uuid::Uuid::new_v4().simple()));
            let _ = std::fs::remove_dir_all(&staging_dir);
            let staging_guard = TempDirCleanup::new(staging_dir.clone());
            let bytes = match self.reviewed_archives.take(&spec.remote) {
                Some(bytes) => bytes,
                None => {
                    download_remote_archive(
                        &spec.remote.url,
                        spec.remote.expected_sha256.as_deref(),
                    )
                    .await?
                }
            };
            let target = staging_dir.clone();
            let portable = spec.remote.requires_portable_package();
            tokio::task::spawn_blocking(move || agipkg::extract(&bytes, &target, portable))
                .await
                .map_err(|e| format!("archive extraction task failed: {e}"))??;

            let (manifest, trust) = self.authorize_install(
                &staging_dir,
                Some(&spec.remote),
                false,
                false,
                Some(&spec.review.plugin_id),
            )?;
            if !is_valid_plugin_id(&manifest.id) {
                return Err(format!("invalid plugin id '{}'", manifest.id));
            }
            if !manifest.runtime.parallel {
                return Err(format!(
                    "atomic dependency group requires parallel releases ('{}' is non-parallel)",
                    manifest.id
                ));
            }
            let package_binding = Some(trust.binding(&staging_dir)?);
            if package_binding.as_deref() != Some(spec.review.expected_sha256.as_str()) {
                return Err("package or publisher trust changed since inspection".into());
            }
            verify_package_entries(&staging_dir, &manifest)?;
            let preflight = self
                .prepare_runtime_for_install(&staging_dir, &manifest, &trust, false, false)
                .await?;
            let sha256 = compute_dir_sha256(&staging_dir)?;
            let pre_staged = self.prestage_parallel_artifact(
                &staging_dir,
                &manifest,
                &trust,
                &spec.remote.source_label,
                &sha256,
            )?;
            staged.push(StagedMember {
                spec,
                _staging: staging_guard,
                staging_dir,
                manifest,
                trust,
                package_binding,
                sha256,
                _preflight: preflight,
                pre_staged,
            });
        }

        ctx.report(
            45,
            "preparing",
            Some("Validating atomic group under lock".into()),
        );
        let serial = self.lock_install_profile(true).await?;
        ctx.check_cancelled()?;
        if self.external_plugins_disabled() {
            return Err("external plugins disabled".into());
        }

        let mut tx = self.begin_patch(None)?;
        let mut next = self
            .ledger
            .read()
            .map_err(|_| "package ledger unavailable")?
            .clone();
        let now = Utc::now().timestamp_millis();

        struct PreparedMember {
            id: String,
            manifest: PluginManifestV2,
            package: crate::fiber_bridge::InstalledPackageState,
            intent: super::intent::InstallIntent,
            was_active: bool,
            retain: bool,
            cutover: bool,
            retiring: Vec<String>,
            sha256: String,
            companion_dir: Option<std::path::PathBuf>,
        }

        let mut prepared = Vec::with_capacity(staged.len());
        let group_ids: BTreeSet<String> = staged.iter().map(|s| s.manifest.id.clone()).collect();

        let mut admissions = Vec::new();

        for item in &staged {
            let id = &item.manifest.id;
            // A queued review may predate adoption. Recheck under the profile lock.
            self.check_atomic_group_member(id)?;
            self.prevent_downgrade(id, &item.trust)?;
            self.check_release_transition(&item.manifest, None)?;
            let approved = self.verify_approval(
                &item.manifest,
                &item.trust,
                item.package_binding.as_deref(),
                &item.spec.approval,
                None,
            )?;
            if compute_dir_sha256(&item.staging_dir)? != item.sha256 {
                return Err("package changed while awaiting checkpoint".into());
            }
            let compat = self.evaluate_manifest_compat(&item.manifest);
            if compat.state == CompatibilityState::Incompatible {
                return Err(format!(
                    "plugin '{}' v{} is incompatible: {}",
                    item.manifest.id,
                    item.manifest.version,
                    compat
                        .reason
                        .as_deref()
                        .unwrap_or("engine constraint mismatch")
                ));
            }
            let intent = self
                .install_intent(
                    &item.manifest,
                    &mut tx.next,
                    &approved,
                    item.spec.review.allow_notifications,
                    None,
                )
                .await?;
            if item
                .manifest
                .permissions
                .required
                .iter()
                .any(|p| !intent.grants.iter().any(|g| permission_matches(g, p)))
            {
                return Err("parallel release requires additional permissions".into());
            }
            if intent.enabled {
                self.validate_parallel_imports(&item.manifest)?;
            }
            let current = next.packages.get(id).cloned();
            let predecessor = self.disk_package_for(id);
            let cutover = self.requires_cutover(
                &item.manifest,
                current.as_ref(),
                predecessor.as_ref().map(|p| &p.manifest),
                &item.trust,
            )?;
            self.check_retained_owner(&item.manifest, &item.trust, &item.sha256)?;
            let prior = next.parallel.get(id).cloned();
            let record = InstalledVersionRecord {
                plugin_id: id.clone(),
                version: item.manifest.version.clone(),
                previous_version: current.as_ref().and_then(|old| {
                    if old.version != item.manifest.version {
                        Some(old.version.clone())
                    } else {
                        old.previous_version.clone()
                    }
                }),
                source: item.spec.remote.source_label.clone(),
                installed_at_ms: current.as_ref().map_or(now, |old| old.installed_at_ms),
                updated_at_ms: now,
                sha256: item.sha256.clone(),
                package_trust: Some(item.trust.clone()),
                seed_installation: None,
            };
            self.store_artifact(&item.staging_dir, &item.sha256)?;
            let package = self.open_artifact_cached(id, &record)?;
            if item.manifest != package.manifest || package.package_binding != item.package_binding
            {
                return Err("package or publisher changed during staging".into());
            }
            let same = current.as_ref().is_some_and(|r| r.sha256 == item.sha256);
            let previous = prior.as_ref().and_then(|p| p.previous.as_ref());
            let evicted = previous.filter(|r| !same && r.sha256 != item.sha256);
            let exec_still_busy = self
                .wait_retired_executions_if_sole_blocker(
                    id,
                    &item.manifest,
                    same,
                    prior.is_some(),
                    previous.is_some(),
                    evicted.map(|r| r.sha256.as_str()),
                )
                .await?;
            if exec_still_busy {
                self.collect_unselected(id, Some(&item.sha256));
                return Err(GROUP_BUSY.into());
            }
            let session_busy = if let Some(r) =
                evicted.filter(|_| agistack_runtime::session_module(&item.manifest))
            {
                self.kernel
                    .session_artifacts()
                    .map_err(|e| e.to_string())?
                    .in_use(id, &r.sha256)
                    .await
                    .map_err(|e| e.to_string())?
            } else {
                false
            };
            let pinned = match evicted {
                Some(old) => self
                    .kernel
                    .policy_in_use(&item.manifest, &old.sha256)
                    .await
                    .map_err(|e| e.to_string())?,
                None => false,
            };
            let mut panel_busy = evicted.is_some_and(|r| self.has_ui_references(id, &r.sha256));
            if panel_busy && !session_busy && !pinned {
                if let Some(old) = evicted {
                    panel_busy = self.try_reclaim_evicted_ui_leases_locked(id, &old.sha256);
                }
            }
            if session_busy || pinned || panel_busy {
                self.collect_unselected(id, Some(&item.sha256));
                return Err(GROUP_BUSY.into());
            }
            if prior.is_some() || cutover {
                if let Some(old) = &predecessor {
                    let mode =
                        classify_replacement(&old.manifest, &item.manifest, &approved, false)?;
                    if matches!(mode, ReplacementMode::StreamToStandalone)
                        && self.kernel.has_retired_executions(id)
                    {
                        self.collect_unselected(id, Some(&item.sha256));
                        return Err(GROUP_BUSY.into());
                    }
                }
            }
            let release = ParallelRelease {
                revision: tx.next.revision,
                installation: prior
                    .as_ref()
                    .map(|p| p.installation.clone())
                    .or_else(|| {
                        current
                            .as_ref()
                            .and_then(|c| c.seed_installation.as_ref().map(|s| s.id.clone()))
                    })
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                previous: if same {
                    previous.cloned()
                } else if prior.is_some() {
                    current.clone()
                } else {
                    None
                },
                unavailable_optional: Vec::new(),
            };
            let retain = cutover || release.previous.is_some() || prior.is_some();
            let mut retiring: Vec<String> = evicted.map(|r| r.sha256.clone()).into_iter().collect();
            if let Some(old) = release.previous.as_ref() {
                let retained = self
                    .kernel
                    .retains_policy(&item.manifest)
                    .map_err(|e| e.to_string())?;
                let check = retained
                    || (agistack_runtime::session_module(&item.manifest) && !intent.enabled);
                if check
                    && self
                        .open_session_predecessor(&item.manifest, old)?
                        .is_none()
                {
                    admissions.push(self.kernel.freeze_policy_runs(id).map_err(|_| GROUP_BUSY)?);
                    if self
                        .kernel
                        .policy_in_use(&item.manifest, &old.sha256)
                        .await
                        .map_err(|e| e.to_string())?
                    {
                        return Err(GROUP_BUSY.into());
                    }
                    retiring.push(old.sha256.clone());
                }
            }
            let was_active = self.runtime().plugin_registry().is_active(id);
            let companion_dir = item
                .manifest
                .ui
                .native_companion
                .is_some()
                .then(|| package.dir.clone());
            next.parallel.insert(id.clone(), release);
            next.retired.remove(id);
            next.packages.insert(id.clone(), record);
            prepared.push(PreparedMember {
                id: id.clone(),
                manifest: item.manifest.clone(),
                package,
                intent,
                was_active,
                retain,
                cutover,
                retiring,
                sha256: item.sha256.clone(),
                companion_dir,
            });
        }
        let _admissions = admissions;

        let mut policy_retainers = 0usize;
        for member in &prepared {
            if self
                .kernel
                .retains_policy(&member.manifest)
                .map_err(|e| e.to_string())?
            {
                policy_retainers += 1;
            }
        }
        if policy_retainers > 1 {
            return Err(
                "atomic dependency group supports at most one policy-retaining plugin".into(),
            );
        }

        // Validate the combined post-group dependency graph atomically.
        let mut combined_active = self.kernel.active_manifests();
        combined_active.retain(|m| !group_ids.contains(&m.id));
        for member in &prepared {
            if member.intent.enabled {
                combined_active.push(member.manifest.clone());
            }
        }
        for member in &prepared {
            if member.intent.enabled {
                for provided in &member.manifest.provides {
                    if combined_active
                        .iter()
                        .any(|other| other.id != member.id && provides(other, provided))
                    {
                        return Err(format!("conflicting provider for {provided}"));
                    }
                }
                let mut visiting = BTreeSet::new();
                let mut done = BTreeSet::new();
                let mut missing = BTreeSet::new();
                check_dependencies(
                    &member.manifest,
                    &combined_active,
                    &mut visiting,
                    &mut done,
                    &mut missing,
                )?;
                if let Some(rel) = next.parallel.get_mut(&member.id) {
                    rel.unavailable_optional = missing.into_iter().collect();
                }
                if let Some(old) = self.kernel.active_manifest(&member.id) {
                    validate_consumers(&old, &member.manifest, &combined_active)?;
                }
            }
        }

        ctx.report(
            70,
            "committing",
            Some("Committing atomic dependency group".into()),
        );
        let drains = self
            .drain_cutovers(
                &ctx,
                prepared.iter().filter(|r| r.cutover).map(|r| r.id.as_str()),
            )
            .await?;
        let change = self.stage_lifecycle(prepared.iter().map(|m| m.id.as_str()))?;
        for member in &prepared {
            if !member.cutover && member.retain && member.was_active && member.intent.enabled {
                change.preserve_executions(&member.id)?;
            }
        }

        // Unload active in-group members in current-graph consumers-first order
        // so inverted dependency edges never hit `ActiveDependents`.
        let teardown_order = {
            let mut remaining: Vec<usize> = prepared
                .iter()
                .enumerate()
                .filter(|(_, m)| m.was_active)
                .map(|(idx, _)| idx)
                .rev()
                .collect();
            let mut ordered = Vec::with_capacity(remaining.len());
            while !remaining.is_empty() {
                let remaining_ids: BTreeSet<&str> = remaining
                    .iter()
                    .map(|&idx| prepared[idx].id.as_str())
                    .collect();
                let pos = remaining.iter().position(|&idx| {
                    self.runtime()
                        .plugin_registry()
                        .direct_dependents(&prepared[idx].id)
                        .iter()
                        .all(|dep| !remaining_ids.contains(dep.as_str()))
                });
                let picked = remaining.remove(pos.unwrap_or(0));
                ordered.push(picked);
            }
            ordered
        };

        let mount_result: Result<(), String> = change
            .view()
            .run(async {
                for idx in teardown_order {
                    let member = &prepared[idx];
                    let has_remaining_dependents = !self
                        .runtime()
                        .plugin_registry()
                        .direct_dependents(&member.id)
                        .is_empty();
                    if member.retain && member.intent.enabled && has_remaining_dependents {
                        change.retire_provider(&member.manifest, &drains)?;
                    } else {
                        self.kernel
                            .unload_plugin(&member.id, false)
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                }
                // Mount enabled members in providers-first order.
                for member in &prepared {
                    if member.intent.enabled {
                        self.mount_installed_package(
                            &member.package,
                            Some(member.intent.grants.clone()),
                            member.was_active,
                        )
                        .await?;
                    } else {
                        self.kernel.permissions().revoke_plugin_grants(&member.id);
                    }
                    ctx.check_cancelled()?;
                    self.revalidate_mount(&member.package)?;
                    if !self
                        .prepare_policy_change(
                            &member.manifest,
                            &member.retiring,
                            Some(&member.sha256),
                            &tx,
                            &next,
                        )
                        .await?
                    {
                        return Err(GROUP_BUSY.into());
                    }
                }
                Ok(())
            })
            .await;

        let mut staged_change = Some(change);
        let committed = mount_result.and_then(|()| {
            let mut publication = self.lock_install_publication()?;
            ctx.begin_commit()?;
            publication.publish(tx, next)?;
            for member in &prepared {
                publication
                    .packages
                    .insert(member.id.clone(), member.package.clone());
            }
            Ok(staged_change.take().expect("single publication").commit())
        });
        let notify = match committed {
            Ok(notify) => {
                for item in &mut staged {
                    item.pre_staged.disarm();
                }
                notify
            }
            Err(error) => {
                if let Some(change) = staged_change {
                    change.rollback().await;
                }
                let _ = self.recover_policy_change().await;
                for item in &mut staged {
                    if error.starts_with("plugin_manager/parallel_slots_busy") {
                        item.pre_staged.disarm();
                    } else {
                        item.pre_staged.cleanup_now();
                    }
                }
                return Err(format!("atomic group mount failed (rolled back): {error}"));
            }
        };

        for drain in drains {
            drain.commit();
        }
        // Advance shared batch expected revision ONCE for the single atomic publish.
        if let Some(first) = staged.first() {
            first.spec.approval.committed();
        }
        for member in &prepared {
            self.artifact_cache.invalidate_plugin(&member.id);
            self.collect_unselected(&member.id, None);
        }
        let recovery = self.recover_policy_change().await;
        let names: Vec<String> = prepared
            .iter()
            .map(|m| format!("{}@{}", m.id, m.manifest.version))
            .collect();
        let summary = format!("Atomically updated group: {}", names.join(", "));
        self.logs.record(
            "info",
            "install",
            None,
            Some(ctx.task_id()),
            summary.clone(),
            json!({ "group": names }),
        );
        drop(serial);
        let mut warnings = Vec::new();
        for member in &prepared {
            if let Some(warn) = self
                .notify_companion_after_parallel_publish(
                    &member.id,
                    &member.manifest,
                    member.companion_dir.as_deref(),
                    member.intent.enabled,
                    member.was_active,
                )
                .await
            {
                warnings.push(warn);
            }
        }
        notify.await;
        recovery?;
        let final_summary = if warnings.is_empty() {
            summary
        } else {
            format!("{summary} (warning: {})", warnings.join("; "))
        };
        Ok(TaskCompletion {
            needs_restart: false,
            needs_reload: false,
            summary_line: Some(final_summary),
        })
    }
}
