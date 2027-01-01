//! Parallel installs use the same FIFO, profile transaction and publisher
//! checks as ordinary installs. Only the pointer changes at commit.
use std::{collections::BTreeSet, future::Future};

use agistack_runtime::{permission_matches, PluginManifestV2};

#[path = "parallel_checks.rs"]
pub(crate) mod parallel_checks;
use parallel_checks::{
    can_drain_legacy, check_dependencies, classify_replacement, validate_consumers, ReplacementMode,
};

use super::intent::InstallIntent;
use super::*;
use crate::config::transaction::PatchTransaction;
use crate::log_store::{InstalledVersionsLedger, ParallelRelease};
use crate::market_packs::provides;

mod automation_components;

pub(super) struct Candidate<'a> {
    pub seed_installation: Option<crate::log_store::SeedInstallation>,
    pub rollback: bool,
    pub repair: Option<&'a PluginManifestV2>,
    pub manifest: PluginManifestV2,
    pub source: &'a str,
    pub staging_dir: &'a Path,
    pub trust: agipkg::PackageTrust,
    pub sha256: String,
    pub intent: InstallIntent,
    pub approved: &'a [&'a str],
    pub package_binding: Option<String>,
}

struct Prepared {
    package: InstalledPackageState,
    intent: InstallIntent,
    retain: bool,
    cutover: bool,
    retiring: Vec<String>,
    sha256: String,
    missing: Vec<String>,
    _admission: Option<agistack_runtime::host_api::PolicyRunGuard>,
}

const BUSY: &str =
    "plugin_manager/parallel_slots_busy: prepared, waiting for previous tasks or panels to finish";
const STALE: &str = "plugin_manager/revision_conflict";

use crate::lifecycle::companion::PostPublishCompanionNotice;

impl PluginManager {
    pub(super) fn check_release_transition(
        &self,
        manifest: &PluginManifestV2,
        expected: Option<u64>,
    ) -> Result<(), String> {
        let id = &manifest.id;
        let ledger = self
            .ledger
            .read()
            .map_err(|_| "package ledger unavailable")?;
        let release = ledger.parallel.get(id);
        if expected.is_some_and(|revision| release.is_none_or(|r| r.revision != revision)) {
            return Err(STALE.into());
        }
        if release.is_some() && !manifest.runtime.parallel {
            return Err("parallel installation requires an explicitly compatible release".into());
        }
        if release.is_none()
            && ledger
                .packages
                .get(id)
                .is_some_and(|r| self.has_ui_references(id, &r.sha256))
        {
            return Err(
                "plugin_manager/parallel_slots_busy: a panel requires this legacy dependency"
                    .into(),
            );
        }
        Ok(())
    }

    /// Re-open the exact previously signed files, without a network request
    /// or a new market selection. A queued rollback must never cross an install.
    pub fn enqueue_rollback(
        self: &Arc<Self>,
        id: &str,
        expected_revision: u64,
    ) -> Result<PluginTaskSnapshot, String> {
        self.queue_rollback(id, expected_revision, None)
    }

    pub(super) fn rollback_target(
        &self,
        id: &str,
        expected_revision: u64,
    ) -> Result<InstalledVersionRecord, String> {
        if self.external_plugins_disabled() {
            return Err("external plugins disabled".into());
        }
        self.check_component_owner(id)?;
        let ledger = self
            .ledger
            .read()
            .map_err(|_| "package ledger unavailable")?;
        let release = ledger.parallel.get(id).ok_or("no parallel release")?;
        if release.revision != expected_revision {
            return Err(STALE.into());
        }
        release
            .previous
            .clone()
            .ok_or_else(|| "no previous parallel release".into())
    }

    pub(super) fn queue_rollback(
        self: &Arc<Self>,
        id: &str,
        expected_revision: u64,
        approval: Option<approval::Approval>,
    ) -> Result<PluginTaskSnapshot, String> {
        let previous = self.rollback_target(id, expected_revision)?;
        let manager = self.clone();
        let id = id.to_owned();
        self.tasks.enqueue(
            PluginTaskKind::Update,
            id.clone(),
            format!("rollback:{}", previous.sha256),
            move |ctx| async move {
                let pkg = manager.open_artifact(&id, &previous)?;
                let req = PluginInstallRequest {
                    spec: id.clone(),
                    allow_incompatible: false,
                    accept_risk: false,
                    risk_reason: None,
                };
                let options = UpdateExecutionOptions {
                    approval,
                    expected_release: Some(expected_revision),
                    allow_downgrade: true,
                    force: true,
                    ..Default::default()
                };
                manager
                    .finalize_staged_install(
                        &ctx,
                        &pkg.dir,
                        StagedInstallMeta {
                            source_label: &previous.source,
                            req: &req,
                            download: None,
                            binding: agipkg::InstallBinding {
                                update_id: Some(&id),
                                expected_sha256: pkg.package_binding.as_deref(),
                            },
                            options: &options,
                        },
                    )
                    .await
            },
        )
    }

    pub(super) async fn install_parallel(
        &self,
        ctx: &TaskContext,
        mut tx: PatchTransaction,
        candidate: Candidate<'_>,
    ) -> Result<
        (
            impl Future<Output = ()> + Send + 'static,
            Option<PostPublishCompanionNotice>,
            TaskCompletion,
        ),
        String,
    > {
        let mut next = self
            .ledger
            .read()
            .map_err(|_| "package ledger unavailable")?
            .clone();
        let mut staged = if candidate.manifest.id == agipkg::automations::ID {
            self.prepare_components(&candidate, &mut tx, &mut next, ctx)
                .await?
        } else {
            Vec::new()
        };
        staged.push(self.prepare_release(ctx, &tx, &mut next, candidate).await?);
        self.publish_releases(ctx, tx, next, staged).await
    }

    async fn prepare_release(
        &self,
        ctx: &TaskContext,
        tx: &PatchTransaction,
        next: &mut InstalledVersionsLedger,
        candidate: Candidate<'_>,
    ) -> Result<Prepared, String> {
        let Candidate {
            seed_installation,
            rollback,
            repair,
            manifest,
            source,
            staging_dir,
            trust,
            sha256,
            intent,
            approved,
            package_binding,
        } = candidate;
        let id = &manifest.id;
        if manifest
            .permissions
            .required
            .iter()
            .any(|p| !intent.grants.iter().any(|g| permission_matches(g, p)))
        {
            return Err("parallel release requires additional permissions".into());
        }
        let missing = self.validate_release_dependencies(&manifest, intent.enabled, repair)?;
        let current = next.packages.get(id);
        let prior = next.parallel.get(id);
        let predecessor = self.disk_package_for(id);
        let cutover = self.requires_cutover(
            &manifest,
            current,
            predecessor.as_ref().map(|p| &p.manifest).or(repair),
            &trust,
        )?;
        self.check_retained_owner(&manifest, &trust, &sha256)?;
        let now = Utc::now().timestamp_millis();
        let record = InstalledVersionRecord {
            plugin_id: id.clone(),
            version: manifest.version.clone(),
            previous_version: current.and_then(|old| {
                if old.version != manifest.version {
                    Some(old.version.clone())
                } else {
                    old.previous_version.clone()
                }
            }),
            source: source.to_owned(),
            installed_at_ms: current.map_or(now, |old| old.installed_at_ms),
            updated_at_ms: now,
            sha256: sha256.clone(),
            package_trust: Some(trust),
            seed_installation,
        };
        ctx.report(60, "preparing", Some("Verifying immutable release".into()));
        if intent.enabled {
            self.validate_parallel_imports(&manifest)?;
        }
        self.store_artifact(staging_dir, &sha256)?;
        #[cfg(test)]
        crate::config::transaction::parallel_crash::interrupt(&self.profile_dir, "artifact");
        let package = self.open_artifact_cached(id, &record)?;
        if manifest != package.manifest || package.package_binding != package_binding {
            return Err("package or publisher changed during staging".into());
        }
        let same = current.is_some_and(|r| r.sha256 == sha256);
        let previous = prior.and_then(|p| p.previous.as_ref());
        let evicted = previous.filter(|r| !same && r.sha256 != sha256);
        // A retiring request can write its first durable checkpoint just
        // before it exits. Wait briefly (<= 250ms) when retiring executions are
        // the sole blocker, then observe drain before reading persistent pins.
        let exec_still_busy = self
            .wait_retired_executions_if_sole_blocker(
                id,
                &manifest,
                same,
                prior.is_some(),
                previous.is_some(),
                evicted.map(|r| r.sha256.as_str()),
            )
            .await?;
        if exec_still_busy {
            self.collect_unselected(id, Some(&sha256));
            return Err(BUSY.into());
        }
        let session_busy =
            if let Some(r) = evicted.filter(|_| agistack_runtime::session_module(&manifest)) {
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
                .policy_in_use(&manifest, &old.sha256)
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
            self.collect_unselected(id, Some(&sha256));
            if panel_busy
                && manifest
                    .ui
                    .slots
                    .iter()
                    .any(|s| s.slot == "workspace.rightbar")
            {
                return Err("plugin_manager/parallel_slots_busy: workspace layout".into());
            }
            return Err(BUSY.into());
        }
        let mut release = ParallelRelease {
            revision: tx.next.revision,
            installation: prior
                .map(|p| p.installation.clone())
                .or_else(|| record.seed_installation.as_ref().map(|s| s.id.clone()))
                .or_else(|| current?.seed_installation.as_ref().map(|s| s.id.clone()))
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            previous: if same {
                previous.cloned()
            } else if prior.is_some() {
                current.cloned()
            } else {
                None
            },
            unavailable_optional: missing.clone(),
        };
        let legacy = prior.is_none() && current.is_some();
        // A serial adapter has no parallel ledger row. Its first migration
        // must still pass the same contract checks before publication.
        if prior.is_some() || cutover {
            if let Some(before) = predecessor.as_ref().map(|p| &p.manifest).or(repair) {
                let restoring = rollback && previous.is_some_and(|saved| saved.sha256 == sha256);
                let mode = classify_replacement(before, &manifest, approved, restoring)?;
                match mode {
                    ReplacementMode::Normal => {}
                    ReplacementMode::StreamToStandalone => {
                        if self.kernel.has_retired_executions(id) {
                            self.collect_unselected(id, Some(&sha256));
                            return Err(BUSY.into());
                        }
                    }
                    ReplacementMode::StandaloneToStreamRollback => {
                        self.kernel
                            .preflight_guest_service(&manifest)
                            .map_err(|e| e.to_string())?;
                        if self.kernel.has_retired_executions(id)
                            || current.is_some_and(|r| self.has_ui_references(id, &r.sha256))
                        {
                            self.collect_unselected(id, Some(&sha256));
                            return Err(BUSY.into());
                        }
                    }
                    ReplacementMode::ShrinkingRollback => {
                        let current_sha = current.map(|r| r.sha256.as_str());
                        let ui_busy =
                            current_sha.is_some_and(|sha| self.has_ui_references(id, sha));
                        let exec_busy = self.kernel.has_retired_executions(id);
                        let session_busy = match current_sha
                            .filter(|_| agistack_runtime::session_module(&manifest))
                        {
                            Some(sha) => self
                                .kernel
                                .session_artifacts()
                                .map_err(|e| e.to_string())?
                                .in_use(id, sha)
                                .await
                                .map_err(|e| e.to_string())?,
                            None => false,
                        };
                        let policy_busy = match current_sha {
                            Some(sha) => self
                                .kernel
                                .policy_in_use(&manifest, sha)
                                .await
                                .map_err(|e| e.to_string())?,
                            None => false,
                        };
                        if ui_busy || exec_busy || session_busy || policy_busy {
                            self.collect_unselected(id, Some(&sha256));
                            return Err(BUSY.into());
                        }
                    }
                }
            }
        }
        // A prior host can have installed an opt-in build in the old location.
        // Import it only after checking its original record, signer and digest.
        if let Some(old) = current.filter(|_| legacy && !same && repair.is_none()) {
            let path = self.installed_dir.join(id);
            let (old_manifest, _) = self.read_installed(&path)?;
            if old_manifest.runtime.parallel {
                self.store_artifact(&path, &old.sha256)?;
                self.open_artifact(id, old)?;
                release.previous = Some(old.clone());
            }
        }
        // A signed service changing journal authority must not load either
        // guest under the other's permissions. Block new runs before checking
        // pins and keep admission frozen through publication. The remote store
        // rechecks retirement atomically during prepare_policy_change.
        let mut retiring: Vec<_> = evicted.map(|r| r.sha256.clone()).into_iter().collect();
        let mut _admission = None;
        // A skipped guest cannot be a runnable rollback slot. Drain every
        // reference before retiring it with the normal journal transaction.
        if repair.is_some() {
            let old = current.ok_or(STALE)?;
            _admission = Some(self.kernel.freeze_policy_runs(id).map_err(|_| BUSY)?);
            if self.kernel.has_retired_executions(id)
                || self.has_ui_references(id, &old.sha256)
                || self
                    .kernel
                    .policy_in_use(&manifest, &old.sha256)
                    .await
                    .map_err(|e| e.to_string())?
            {
                return Err(BUSY.into());
            }
            retiring.push(old.sha256.clone());
            release.previous = None;
        }
        if let Some(old) = release.previous.as_ref() {
            let retained = self
                .kernel
                .retains_policy(&manifest)
                .map_err(|e| e.to_string())?;
            let check = retained
                || (agistack_runtime::session_module(&manifest) && (!intent.enabled || legacy));
            if check && self.open_session_predecessor(&manifest, old)?.is_none() {
                _admission = Some(self.kernel.freeze_policy_runs(id).map_err(|_| BUSY)?);
                if self
                    .kernel
                    .policy_in_use(&manifest, &old.sha256)
                    .await
                    .map_err(|e| e.to_string())?
                {
                    return Err(BUSY.into());
                }
                retiring.push(old.sha256.clone());
            }
        }
        let drain_legacy = legacy
            && self
                .kernel
                .active_manifest(id)
                .is_some_and(|old| can_drain_legacy(&old, &manifest, approved));
        let retain = cutover || release.previous.is_some() || prior.is_some() || drain_legacy;
        next.retired.remove(id);
        next.parallel.insert(id.clone(), release);
        next.packages.insert(id.clone(), record);
        ctx.check_cancelled()?;
        Ok(Prepared {
            package,
            intent,
            retain,
            cutover,
            retiring,
            sha256,
            missing,
            _admission,
        })
    }

    // Admissions remain frozen through one durable profile/ledger publication.
    // Only workflows has a durable policy journal in the automation pair.
    async fn publish_releases(
        &self,
        ctx: &TaskContext,
        tx: PatchTransaction,
        next: InstalledVersionsLedger,
        releases: Vec<Prepared>,
    ) -> Result<
        (
            impl Future<Output = ()> + Send + 'static,
            Option<PostPublishCompanionNotice>,
            TaskCompletion,
        ),
        String,
    > {
        let drains = self
            .drain_cutovers(
                ctx,
                releases
                    .iter()
                    .filter(|r| r.cutover)
                    .map(|r| r.package.manifest.id.as_str()),
            )
            .await?;
        let change =
            self.stage_lifecycle(releases.iter().map(|r| r.package.manifest.id.as_str()))?;
        for row in &releases {
            let id = &row.package.manifest.id;
            if !row.cutover
                && row.retain
                && self.runtime().plugin_registry().is_active(id)
                && row.intent.enabled
            {
                change.preserve_executions(id)?;
            }
        }
        // Only standalone installs can attach a native companion. Capture its
        // previous state before the staged view publishes the replacement.
        let companion_notice = releases.iter().find_map(|row| {
            let manifest = &row.package.manifest;
            manifest
                .ui
                .native_companion
                .as_ref()
                .map(|_| PostPublishCompanionNotice {
                    manifest: manifest.clone(),
                    dir: Some(row.package.dir.clone()),
                    enabled: row.intent.enabled,
                    was_active: self.runtime().plugin_registry().is_active(&manifest.id),
                })
        });
        let result: Result<(), String> = change
            .view()
            .run(async {
                for row in &releases {
                    let manifest = &row.package.manifest;
                    let id = &manifest.id;
                    let registry = self.runtime().plugin_registry();
                    let was_active = registry.is_active(id);
                    if was_active
                        && row.retain
                        && row.intent.enabled
                        && !registry.direct_dependents(id).is_empty()
                    {
                        change.retire_provider(manifest, &drains)?;
                    } else if was_active {
                        self.kernel
                            .unload_plugin(id, false)
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                    if row.intent.enabled {
                        self.mount_installed_package(
                            &row.package,
                            Some(row.intent.grants.clone()),
                            was_active,
                        )
                        .await?;
                    } else {
                        self.kernel.permissions().revoke_plugin_grants(id);
                    }
                    ctx.check_cancelled()?;
                    self.revalidate_mount(&row.package)?;
                }
                for row in &releases {
                    let manifest = &row.package.manifest;
                    let sha256 = &next.packages[&manifest.id].sha256;
                    if !self
                        .prepare_policy_change(manifest, &row.retiring, Some(sha256), &tx, &next)
                        .await?
                    {
                        return Err(BUSY.into());
                    }
                }
                Ok(())
            })
            .await;
        let mut staged = Some(change);
        let committed = result.and_then(|()| {
            let mut publication = self.lock_install_publication()?;
            ctx.begin_commit()?;
            publication.publish(tx, next)?;
            for row in &releases {
                publication
                    .packages
                    .insert(row.package.manifest.id.clone(), row.package.clone());
            }
            Ok(staged.take().expect("single publication").commit())
        });
        let notify = match committed {
            Ok(notify) => notify,
            Err(error) => {
                if let Some(change) = staged {
                    change.rollback().await;
                }
                return Err(format!("parallel mount failed (rolled back): {error}"));
            }
        };
        for drain in drains {
            drain.commit();
        }
        let mut summary = String::new();
        for row in &releases {
            let manifest = &row.package.manifest;
            let id = &manifest.id;
            self.artifact_cache.invalidate_plugin(id);
            self.collect_unselected(id, None);
            summary = format!(
                "Installed '{}' v{} ({})",
                id,
                manifest.version,
                if row.intent.enabled {
                    "active"
                } else {
                    "disabled"
                }
            );
            self.logs.record(
                "info",
                "install",
                Some(id),
                Some(ctx.task_id()),
                summary.clone(),
                json!({"version":manifest.version,"artifact":row.sha256,
                    "unavailable_optional":row.missing}),
            );
        }
        Ok((
            notify,
            companion_notice,
            TaskCompletion {
                needs_restart: false,
                needs_reload: false,
                summary_line: Some(summary),
            },
        ))
    }

    fn validate_release_dependencies(
        &self,
        manifest: &PluginManifestV2,
        enabled: bool,
        repair: Option<&PluginManifestV2>,
    ) -> Result<Vec<String>, String> {
        if enabled {
            return self.validate_parallel_candidate(manifest);
        }
        // A cascade can take both ends of an existing edge offline. Activation
        // checks the full signed manifest again before granting authority.
        let mut candidate = manifest.clone();
        if let Some(previous) = self.manifest_for(&manifest.id).as_ref().or(repair) {
            candidate.dependencies.retain(|dep| {
                dep.optional
                    || !previous.dependencies.contains(dep)
                    || self.kernel.is_dependency_satisfied(&dep.target)
                    || provides(manifest, &dep.target)
            });
        }
        self.validate_parallel_candidate(&candidate)
    }

    pub(crate) fn validate_parallel_candidate(
        &self,
        manifest: &PluginManifestV2,
    ) -> Result<Vec<String>, String> {
        Self::validate_parallel_with_providers(manifest, self.kernel.active_manifests())
    }

    pub(in crate::lifecycle) fn validate_parallel_with_providers(
        manifest: &PluginManifestV2,
        mut all: Vec<PluginManifestV2>,
    ) -> Result<Vec<String>, String> {
        if let Some(old) = all.iter().find(|p| p.id == manifest.id) {
            validate_consumers(old, manifest, &all)?;
        }
        all.retain(|m| m.id != manifest.id);
        for provided in &manifest.provides {
            if all.iter().any(|other| provides(other, provided)) {
                return Err(format!("conflicting provider for {provided}"));
            }
        }
        all.push(manifest.clone());
        let mut missing = BTreeSet::new();
        check_dependencies(
            manifest,
            &all,
            &mut BTreeSet::new(),
            &mut BTreeSet::new(),
            &mut missing,
        )?;
        Ok(missing.into_iter().collect())
    }

    /// Wait up to 250ms (25ms intervals) for retiring executions to drain when
    /// retiring executions are the sole blocker preventing a parallel release.
    pub(crate) async fn wait_retired_executions_if_sole_blocker(
        &self,
        id: &str,
        manifest: &PluginManifestV2,
        same: bool,
        prior_present: bool,
        previous_present: bool,
        evicted_sha: Option<&str>,
    ) -> Result<bool, String> {
        let exec_blocked = || {
            !same
                && ((evicted_sha.is_some() && self.kernel.has_retired_executions(id))
                    || self.kernel.retired_generations(id) >= 2
                    || (prior_present
                        && !previous_present
                        && self.kernel.has_retired_executions(id)))
        };
        if !exec_blocked() {
            return Ok(false);
        }
        // Only wait when retiring executions are the sole blocker.
        let panel_busy = evicted_sha.is_some_and(|sha| self.has_ui_references(id, sha));
        if panel_busy {
            return Ok(true);
        }
        if let Some(sha) = evicted_sha {
            if agistack_runtime::session_module(manifest)
                && self
                    .kernel
                    .session_artifacts()
                    .map_err(|e| e.to_string())?
                    .in_use(id, sha)
                    .await
                    .map_err(|e| e.to_string())?
            {
                return Ok(true);
            }
            if self
                .kernel
                .policy_in_use(manifest, sha)
                .await
                .map_err(|e| e.to_string())?
            {
                return Ok(true);
            }
        }
        for _ in 0..10 {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            if !exec_blocked() {
                return Ok(false);
            }
        }
        Ok(exec_blocked())
    }

    /// Reclaim expired and idle non-session UI leases pinning `evicted_sha`
    /// while the caller already holds `config_serial` + `ProfileLock`, then
    /// re-check whether any UI reference still pins `evicted_sha`.
    pub(crate) fn try_reclaim_evicted_ui_leases_locked(&self, id: &str, evicted_sha: &str) -> bool {
        let min_idle = self
            .auto_reclaim_idle_ms
            .load(std::sync::atomic::Ordering::Acquire);
        let _ = self.reclaim_evicted_idle_leases_locked(id, evicted_sha, min_idle);
        self.has_ui_references(id, evicted_sha)
    }
}

#[path = "parallel_routes.rs"]
mod parallel_routes;
#[cfg(test)]
#[path = "parallel_settings_tests.rs"]
mod parallel_settings_tests;
#[path = "parallel_ui.rs"]
mod parallel_ui;

#[cfg(test)]
#[path = "parallel_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "parallel/tests.rs"]
mod delivery_tests;
