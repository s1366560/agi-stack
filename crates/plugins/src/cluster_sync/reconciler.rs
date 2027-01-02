//! `ReplicaSyncWorker`: zero-trust local verification & materialization from `--seed-plugins-dir`
//! or untrusted S3 blobs, security-first publisher/plugin revocation, `LISTEN` + backoff reconnect
//! + unconditional full reconcile, and periodic `15s +/- 20%` jitter reconciliation.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

pub(super) use super::projection::build_patch_from_snapshot;
use agistack_runtime::PluginManifestV2;

use super::{now_millis, sanitize_cluster_error};
use crate::agipkg::{TrustedPublisherEntry, TrustedPublisherStore};
use crate::cluster_backend::{
    ClusterBootstrapStatus, ClusterCompatExemptionRecord, ClusterDesiredSnapshot,
    ClusterMarketIndexRecord, ClusterReplicaReadiness, ClusterSyncHintKind, ClusterSyncPhase,
    SyncBrokerEvent,
};
use crate::config::patch::ProfilePatchFile;
use crate::fiber_bridge::InstalledPackageState;
use crate::log_store::InstalledVersionsLedger;
use crate::manager::PluginManager;
use crate::manifest::CompatibilityExemption;
use crate::market::{MarketIndexConfig, MarketIndexKind};

mod revocations;

impl PluginManager {
    /// Reconcile this replica's local `emptyDir`, `trusted_publishers.json`, `profile.patch.yaml`,
    /// `installed-versions.json`, `ClientAssetIndex`, and `HostKernel` to authoritative PG state.
    pub async fn reconcile_from_cluster_once(&self) -> Result<ClusterReplicaReadiness, String> {
        self.reconcile_with_drain_timeout(Duration::from_secs(30))
            .await
    }

    pub(super) async fn reconcile_with_drain_timeout(
        &self,
        drain_timeout: Duration,
    ) -> Result<ClusterReplicaReadiness, String> {
        let rt = self
            .cluster_runtime()
            .ok_or_else(|| "cluster backend is not attached".to_string())?;
        let _reconcile_guard = rt.reconcile_lock.lock().await;

        let mut attempts = 0;
        let (snap, next_patch, revocations) = loop {
            let snap = self.cluster_load_snapshot().await?;
            let cur_readiness = rt.readiness_snapshot();
            rt.update_readiness(|r| {
                r.desired_revision = snap.head.desired_revision;
                if r.phase != ClusterSyncPhase::Bootstrapping
                    && r.phase != ClusterSyncPhase::Draining
                    && (r.applied_revision < snap.head.desired_revision
                        || r.applied_trust_generation < snap.head.trust_generation)
                {
                    r.phase = ClusterSyncPhase::Syncing;
                }
            });

            // Apply trust and authorization changes before fetching artifacts from S3.
            self.sync_local_trusted_publishers(&snap)?;
            self.sync_local_compat_exemptions(&snap.compat_exemptions);
            self.sync_local_market_indexes(&snap.market_indexes, snap.head.desired_revision);

            if cur_readiness.applied_trust_generation != snap.head.trust_generation {
                self.artifact_cache.bump_trust_store_generation();
            }
            let next_patch = build_patch_from_snapshot(&snap);
            let revocations = self
                .enforce_security_first_revocations(&snap, &next_patch)
                .await;

            let prepared = match revocations {
                Ok(()) => self.expand_legacy_envelope(&snap, &rt).await,
                Err(error) => Err(error),
            };
            match prepared {
                Ok(true) if attempts < super::task_worker::MAX_COMMIT_RETRIES => {
                    attempts += 1;
                    continue;
                }
                Ok(true) => {
                    break (
                        snap,
                        next_patch,
                        Err("legacy envelope migration retries exhausted".into()),
                    )
                }
                Ok(false) => break (snap, next_patch, Ok(())),
                Err(error) => break (snap, next_patch, Err(error)),
            }
        };

        // If first-boot bootstrap is Pending/Running/Failed and no desired revision exists yet,
        // never falsely transition `boot_synced = true` with 0 plugins.
        let wants_defaults = !rt
            .boot_default_plugins
            .read()
            .map(|v| v.is_empty())
            .unwrap_or(true);
        if snap.head.desired_revision == 0 && wants_defaults {
            match snap.head.bootstrap_status {
                ClusterBootstrapStatus::Pending | ClusterBootstrapStatus::Running => {
                    let readiness = rt.readiness_snapshot();
                    let _ = self.push_cluster_heartbeat_once().await;
                    return Ok(readiness);
                }
                ClusterBootstrapStatus::Failed => {
                    let detail = snap
                        .head
                        .bootstrap_meta_json
                        .get("error")
                        .and_then(|v| v.as_str())
                        .map(sanitize_cluster_error)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "cluster default plugin bootstrap failed".to_string());
                    rt.update_readiness(|r| {
                        r.boot_synced = false;
                        r.degraded = true;
                        r.last_error = Some(detail.clone());
                        if r.phase != ClusterSyncPhase::Draining {
                            r.phase = ClusterSyncPhase::Degraded;
                        }
                    });
                    let _ = self.push_cluster_heartbeat_once().await;
                    return Err(detail);
                }
                ClusterBootstrapStatus::Completed => {}
            }
        }

        // Step 2: Materialize & zero-trust locally re-verify every desired package from
        // --seed-plugins-dir (if SHA-256 matches) or untrusted S3 transport.
        let applied = match revocations {
            Ok(()) => {
                self.apply_desired_snapshot_locked(&snap, &rt, next_patch, drain_timeout)
                    .await
            }
            Err(error) => Err(error),
        };
        match applied {
            Ok(()) => {
                let now = now_millis();
                rt.update_readiness(|r| {
                    r.applied_revision = snap.head.desired_revision;
                    r.desired_revision = snap.head.desired_revision;
                    r.applied_trust_generation = snap.head.trust_generation;
                    r.degraded = false;
                    r.last_error = None;
                    r.last_sync_ms = now;
                    if r.phase != ClusterSyncPhase::Draining {
                        r.phase = ClusterSyncPhase::Synced;
                    }
                    if r.applied_revision >= r.boot_desired_revision {
                        r.boot_synced = true;
                    }
                });
                let _ = self.push_cluster_heartbeat_once().await;
                Ok(rt.readiness_snapshot())
            }
            Err(err) => {
                let clean_err = sanitize_cluster_error(&err);
                tracing::warn!(
                    error = %clean_err,
                    desired_revision = snap.head.desired_revision,
                    "cluster replica plugin sync failed; marking replica degraded"
                );
                rt.update_readiness(|r| {
                    r.degraded = true;
                    r.last_error = Some(clean_err.clone());
                    if r.phase != ClusterSyncPhase::Draining {
                        r.phase = ClusterSyncPhase::Degraded;
                    }
                });
                let _ = self.push_cluster_heartbeat_once().await;
                Err(clean_err)
            }
        }
    }

    fn sync_local_trusted_publishers(&self, snap: &ClusterDesiredSnapshot) -> Result<(), String> {
        let entries: Vec<TrustedPublisherEntry> = snap
            .trusted_publishers
            .iter()
            .map(|p| TrustedPublisherEntry {
                key_id: p.key_id.clone(),
                public_key_ed25519: p.public_key_ed25519.clone(),
                label: if p.label.trim().is_empty() {
                    None
                } else {
                    Some(p.label.clone())
                },
            })
            .collect();
        let store = TrustedPublisherStore::for_profile(&self.profile_dir);
        let current = store.list().unwrap_or_default();
        if current != entries {
            store.replace(&entries)?;
            self.artifact_cache.bump_trust_store_generation();
        }
        Ok(())
    }

    fn sync_local_compat_exemptions(&self, records: &[ClusterCompatExemptionRecord]) {
        if let Ok(mut guard) = self.compatibility.write() {
            guard.exemptions.clear();
            for rec in records {
                guard.exemptions.insert(
                    rec.plugin_id.clone(),
                    CompatibilityExemption {
                        plugin_id: rec.plugin_id.clone(),
                        allowed_version: rec.allowed_version.clone(),
                        host_api_version: rec.host_api_version.clone(),
                        reason: "cluster exemption".to_string(),
                        granted_at_ms: rec.created_at_ms,
                    },
                );
            }
            let _ = guard.save(&self.compat_path);
        }
    }

    fn sync_local_market_indexes(
        &self,
        records: &[ClusterMarketIndexRecord],
        desired_revision: i64,
    ) {
        if records.is_empty() && desired_revision == 0 {
            return;
        }
        let converted: Vec<MarketIndexConfig> = records
            .iter()
            .map(|rec| MarketIndexConfig {
                id: rec.index_id.clone(),
                name: rec.index_id.clone(),
                url: rec.url.clone(),
                kind: match rec.kind.as_str() {
                    "builtin" => MarketIndexKind::Builtin,
                    "dsh_hub_api" => MarketIndexKind::DshHubApi,
                    "local_dir" => MarketIndexKind::LocalDir,
                    _ => MarketIndexKind::DshV1,
                },
                enabled: rec.enabled,
                priority: rec.priority,
                public_key: rec.public_key.clone(),
            })
            .collect();
        let _ = self.market.replace_indexes(converted);
    }

    async fn apply_desired_snapshot_locked(
        &self,
        snap: &ClusterDesiredSnapshot,
        rt: &super::ClusterPluginRuntime,
        next_patch: ProfilePatchFile,
        drain_timeout: Duration,
    ) -> Result<(), String> {
        let mut next_packages: BTreeMap<String, InstalledPackageState> = BTreeMap::new();
        let mut next_ledger = InstalledVersionsLedger::default();
        let mut next_mounted = BTreeMap::new();
        let mut prev_dir_shas: BTreeMap<String, String> = BTreeMap::new();
        let mut pending_swaps = Vec::new();

        // A lagging pod can miss an entire uninstall and reinstall. Equal
        // bytes do not permit reusing the old activation, grants or settings.
        // The projected ledger may already reflect a failed mount attempt.
        if let Ok(mounted) = rt.mounted_packages.read() {
            for pkg in &snap.packages {
                if let Some(old) = mounted.get(&pkg.plugin_id) {
                    if old.installation == pkg.installation_id {
                        prev_dir_shas.insert(pkg.plugin_id.clone(), old.dir_sha256.clone());
                    }
                }
            }
        }

        let external_disabled = self.external_plugins_disabled();
        if !external_disabled {
            for pkg in &snap.packages {
                let staged = self.ensure_verified_desired_package(pkg, rt).await?;
                next_packages.insert(pkg.plugin_id.clone(), staged.state);
                next_ledger
                    .packages
                    .insert(pkg.plugin_id.clone(), staged.ledger_rec);
                if let Some(rel) = staged.parallel_rel {
                    next_ledger.parallel.insert(pkg.plugin_id.clone(), rel);
                }
                if let Some(swap) = staged.pending_swap {
                    pending_swaps.push(swap);
                }
                next_mounted.insert(
                    pkg.plugin_id.clone(),
                    super::MountedPackage {
                        installation: pkg.installation_id.clone(),
                        dir_sha256: pkg.current_dir_sha256.clone(),
                        archive_sha256: pkg.current_archive_sha256.clone(),
                    },
                );
            }
            super::components::verify_component_selection(snap, &next_packages)?;
        }

        // Acquire profile lock first, then commit deferred non-parallel directory swaps and
        // atomically swap local patch + ledger + packages projection.
        let serial = self.lock_cluster_profile().await?;
        let Some(drains) = self
            .drain_cluster_migrations(
                &next_packages,
                &next_ledger,
                &prev_dir_shas,
                &next_patch,
                &snap.head,
                drain_timeout,
            )
            .await?
        else {
            drop(serial);
            rt.trigger_reconcile();
            let latest = self.cluster_load_snapshot().await?;
            self.enforce_security_first_revocations(&latest, &build_patch_from_snapshot(&latest))
                .await?;
            return Err("adapter migration superseded by newer cluster state".into());
        };
        for swap in pending_swaps {
            self.commit_non_parallel_swap(swap)?;
        }

        // Remove stale non-desired directories from installed_dir.
        let desired_pkg_set: BTreeSet<&str> = if external_disabled {
            BTreeSet::new()
        } else {
            snap.packages.iter().map(|p| p.plugin_id.as_str()).collect()
        };
        if let Ok(entries) = std::fs::read_dir(&self.installed_dir) {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    if !desired_pkg_set.contains(name) && entry.path().is_dir() {
                        let _ = std::fs::remove_dir_all(entry.path());
                    }
                }
            }
        }

        let old_patch = self
            .patch
            .read()
            .map(|p| p.current.clone())
            .unwrap_or_default();
        let staged = self
            .stage_cluster_parallel(
                &next_patch,
                &next_ledger,
                &next_packages,
                &mut prev_dir_shas,
                &drains,
            )
            .await?;
        if let Err(err) =
            self.replace_cluster_projection(next_patch.clone(), next_ledger, next_packages)
        {
            if let Some(batch) = staged {
                batch.rollback().await;
            }
            return Err(err);
        }
        let published = staged.map(|batch| (self.post_commit.reserve(), batch.commit()));
        // The old rows are now permanently retired. A later error mounting an
        // unrelated package must never reopen their admission gates.
        for drain in drains.into_values() {
            drain.commit();
        }

        // The draft committed even if a later, unrelated row fails to mount.
        // Retrying against the old digest would tear down the new activation
        // and its consumers a second time. Do not advance replica readiness yet.
        if published.is_some() {
            if let Ok(mut mounted) = rt.mounted_packages.write() {
                for (id, release) in &next_mounted {
                    if prev_dir_shas.get(id) == Some(&release.dir_sha256) {
                        mounted.insert(id.clone(), release.clone());
                    }
                }
            }
        }

        let result = self
            .reconcile_mounted_rows(
                snap,
                external_disabled,
                &desired_pkg_set,
                &old_patch,
                &next_patch,
                &prev_dir_shas,
            )
            .await;
        if result.is_ok() {
            if let Ok(mut mounted) = rt.mounted_packages.write() {
                *mounted = next_mounted;
            }
        }
        drop(serial);
        let replaced = published.is_some();
        if let Some((ticket, notify)) = published {
            ticket.run(notify).await;
        }
        if result? || replaced {
            self.kernel.notify_ui_changed().await;
        }
        Ok(())
    }

    async fn reconcile_mounted_rows(
        &self,
        snap: &ClusterDesiredSnapshot,
        external_disabled: bool,
        desired_pkg_set: &BTreeSet<&str>,
        old_patch: &ProfilePatchFile,
        next_patch: &ProfilePatchFile,
        prev_dir_shas: &BTreeMap<String, String>,
    ) -> Result<bool, String> {
        // Reconcile mounted HostKernel fibers against the authoritative projection.
        let mut ui_changed = false;
        let desired_row_ids: BTreeSet<String> = snap
            .rows
            .iter()
            .map(|r| r.row_id.clone())
            .chain(desired_pkg_set.iter().map(|p| (*p).to_string()))
            .collect();

        // 1. Unload any active disk plugin or removed/disabled row.
        let active_ids: Vec<String> = self
            .kernel
            .context()
            .plugin_registry()
            .active_component_ids();
        for active_id in active_ids {
            let row = snap.rows.iter().find(|r| r.row_id == active_id);
            let backing_pkg = self
                .instance_package(&active_id)
                .or_else(|| row.map(|r| r.plugin_id.clone()))
                .unwrap_or_else(|| active_id.clone());
            let is_native = self
                .native_factories
                .read()
                .ok()
                .is_some_and(|f| f.contains_key(&backing_pkg))
                && !desired_pkg_set.contains(backing_pkg.as_str());
            let should_be_enabled = match row {
                Some(r) => r.enabled && (is_native || !external_disabled),
                None if is_native => {
                    active_id == backing_pkg
                        && next_patch.is_enabled(&active_id, self.is_default_enabled(&active_id))
                }
                None => desired_pkg_set.contains(active_id.as_str()),
            };
            if !should_be_enabled || (!is_native && !desired_row_ids.contains(&active_id)) {
                let _ = self.kernel.unload_plugin(&active_id, false).await;
                self.kernel.events().revoke_executions(&active_id);
                let _ = self.revoke_ui_leases(&active_id);
                ui_changed = true;
            }
        }

        // 2. Retire changed providers and their dependents before mounting any rows.
        // A consumer may precede its provider in the snapshot and still be active here.
        let mut enabled_targets: Vec<(String, PluginManifestV2, Vec<String>)> = Vec::new();
        for (id, manifest, _) in self.all_known_manifests() {
            let row = snap.rows.iter().find(|r| r.row_id == id);
            let enabled = match row {
                Some(r) => r.enabled,
                None => next_patch.is_enabled(&id, self.is_default_enabled(&id)),
            };
            if !enabled {
                continue;
            }
            let grants = super::parallel::canonical_grants(next_patch, &id, &manifest);
            if self.runtime().plugin_registry().is_active(&id) {
                let pkg_id = self.instance_package(&id).unwrap_or_else(|| id.clone());
                let dir_changed = snap.packages.iter().any(|p| {
                    p.plugin_id == pkg_id
                        && prev_dir_shas.get(&pkg_id) != Some(&p.current_dir_sha256)
                });
                if dir_changed || self.kernel.permissions().plugin_grants(&id) != grants {
                    let unloaded = self
                        .kernel
                        .unload_plugin(&id, true)
                        .await
                        .map_err(|e| e.to_string())?;
                    let replaced = dir_changed && !prev_dir_shas.contains_key(&pkg_id);
                    if replaced {
                        // Other pods may already be serving the new installation.
                        let _ = self.revoke_prior_ui_installations(&pkg_id);
                    }
                    for retired in unloaded {
                        self.kernel.events().revoke_executions(&retired);
                        if !replaced {
                            let _ = self.revoke_ui_leases(&retired);
                        }
                    }
                }
            }
            enabled_targets.push((id, manifest, grants));
        }

        // 3. Mount all inactive rows in dependency order, then sync unchanged rows' config.
        let mut remaining = enabled_targets;
        while !remaining.is_empty() {
            let before = remaining.len();
            let mut deferred = Vec::new();
            for (row_id, manifest, desired_grants) in remaining {
                let deps_ok = manifest
                    .required_dependency_targets()
                    .iter()
                    .all(|dep| self.kernel.is_dependency_satisfied(dep));
                if !deps_ok {
                    deferred.push((row_id, manifest, desired_grants));
                    continue;
                }
                if !self.runtime().plugin_registry().is_active(&row_id) {
                    self.activate_registered(&row_id, Some(desired_grants), false)
                        .await?;
                    ui_changed = true;
                } else {
                    // Already active at same artifact & grants: live-sync config if changed.
                    let old_row_cfg = old_patch
                        .plugins
                        .get(&row_id)
                        .and_then(|r| r.config.as_ref());
                    let new_row_cfg = next_patch
                        .plugins
                        .get(&row_id)
                        .and_then(|r| r.config.as_ref());
                    let old_cfg_rev = old_patch.config_revision(&row_id);
                    let new_cfg_rev = next_patch.config_revision(&row_id);
                    if old_row_cfg != new_row_cfg || old_cfg_rev != new_cfg_rev {
                        let mut cfg = next_patch.config_for(
                            &row_id,
                            &self.kernel.effective_settings(&manifest).defaults,
                        );
                        self.hydrate_config_secrets(&row_id, &manifest, &mut cfg)
                            .await;
                        let ns = format!("plugin:{row_id}");
                        let settings = self.kernel.context().settings();
                        let prev_live = settings.revision(&ns);
                        let _ = settings.update_checked(&ns, cfg, prev_live);
                    }
                }
            }
            if deferred.len() == before {
                return Err(format!(
                    "unsatisfied plugin dependencies during cluster sync: {}",
                    deferred
                        .into_iter()
                        .map(|(id, _, _)| id)
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            remaining = deferred;
        }

        Ok(ui_changed)
    }
}

fn jittered_interval(base: Duration, jitter_fraction: f64, seed: u64) -> Duration {
    let base_ms = base.as_millis().max(10) as f64;
    let frac = jitter_fraction.clamp(0.0, 0.5);
    // Deterministic hash-derived jitter in [-frac, +frac] without extra RNG crates.
    let mixed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
    let norm = ((mixed >> 33) as f64) / ((u32::MAX as f64).max(1.0)); // [0.0, 1.0]
    let offset = (norm * 2.0 - 1.0) * frac;
    let ms = (base_ms * (1.0 + offset)).round().max(10.0) as u64;
    Duration::from_millis(ms)
}

/// Main `ReplicaSyncWorker` loop:
/// 1. Runs initial boot reconcile.
/// 2. Subscribes to `PluginSyncHintBroker` (`LISTEN agistack_plugin_sync`).
/// 3. Handles hints (`DesiredRevision`, `TrustPublishers`, `NetworkPolicy`, `TaskUpdated`).
/// 4. On `Disconnected` or subscribe error, applies exponential backoff (`1s -> 2s -> ... -> 30s`),
///    reconnects, and unconditionally runs full reconcile + `on_network_policy_hint`.
/// 5. Independently runs periodic `15s +/- 20%` jitter reconciliation even when `NOTIFY` is dead.
pub(super) async fn run_replica_sync_loop(pm: Arc<PluginManager>) {
    let Some(rt) = pm.cluster_runtime() else {
        return;
    };
    let mut shutdown_rx = rt.shutdown.subscribe();

    // Initial boot reconcile pass.
    let _ = pm.reconcile_from_cluster_once().await;

    let mut backoff = rt
        .backend
        .config
        .reconnect_base_delay
        .max(Duration::from_millis(20));
    let max_backoff = rt.backend.config.reconnect_max_delay.max(backoff);
    let mut jitter_tick: u64 = 1;
    let mut periodic_deadline = tokio::time::Instant::now()
        + jittered_interval(
            rt.backend.config.periodic_reconcile_interval,
            rt.backend.config.periodic_jitter_fraction,
            jitter_tick,
        );

    loop {
        if *shutdown_rx.borrow() {
            return;
        }
        match rt.backend.broker.subscribe().await {
            Ok(mut stream) => {
                backoff = rt
                    .backend
                    .config
                    .reconnect_base_delay
                    .max(Duration::from_millis(20));
                // Unconditional full reconcile & network policy refresh after every connect
                // (closes boot-window, initial-subscribe-error, and disconnect gaps).
                let _ = pm.reconcile_from_cluster_once().await;
                if let Some(cb) = &rt.backend.on_network_policy_hint {
                    (cb)().await;
                }

                loop {
                    tokio::select! {
                        event = stream.next_event() => {
                            match event {
                                SyncBrokerEvent::Hint(env) => {
                                    if env.kind == ClusterSyncHintKind::NetworkPolicy {
                                        if let Some(cb) = &rt.backend.on_network_policy_hint {
                                            (cb)().await;
                                        }
                                        continue;
                                    }
                                    if env.project_id == rt.backend.project_id
                                        && env.profile_name == pm.profile_name
                                    {
                                        if env.kind == ClusterSyncHintKind::TaskUpdated {
                                            rt.task_wake.notify_one();
                                        }
                                        let snap = rt.readiness_snapshot();
                                        if env.desired_revision > snap.applied_revision
                                            || env.trust_generation > snap.applied_trust_generation
                                            || env.kind == ClusterSyncHintKind::TrustPublishers
                                        {
                                            let _ = pm.reconcile_from_cluster_once().await;
                                        }
                                    }
                                }
                                SyncBrokerEvent::Disconnected(reason) => {
                                    tracing::warn!(reason = %reason, "plugin sync LISTEN disconnected; reconnecting with backoff");
                                    break;
                                }
                            }
                        }
                        _ = rt.reconcile_wake.notified() => {
                            let _ = pm.reconcile_from_cluster_once().await;
                        }
                        _ = tokio::time::sleep_until(periodic_deadline) => {
                            jitter_tick = jitter_tick.wrapping_add(1);
                            periodic_deadline = tokio::time::Instant::now()
                                + jittered_interval(
                                    rt.backend.config.periodic_reconcile_interval,
                                    rt.backend.config.periodic_jitter_fraction,
                                    jitter_tick,
                                );
                            let _ = pm.reconcile_from_cluster_once().await;
                        }
                        changed = shutdown_rx.changed() => {
                            if changed.is_err() || *shutdown_rx.borrow() {
                                return;
                            }
                        }
                    }
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "plugin sync LISTEN subscribe failed; retrying with backoff");
            }
        }

        // Exponential backoff before reconnecting while still honoring periodic reconcile & shutdown.
        let reconnect_at = tokio::time::Instant::now() + backoff;
        backoff = (backoff.saturating_mul(2)).min(max_backoff);
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(reconnect_at) => break,
                _ = rt.reconcile_wake.notified() => {
                    let _ = pm.reconcile_from_cluster_once().await;
                }
                _ = tokio::time::sleep_until(periodic_deadline) => {
                    jitter_tick = jitter_tick.wrapping_add(1);
                    periodic_deadline = tokio::time::Instant::now()
                        + jittered_interval(
                            rt.backend.config.periodic_reconcile_interval,
                            rt.backend.config.periodic_jitter_fraction,
                            jitter_tick,
                        );
                    let _ = pm.reconcile_from_cluster_once().await;
                }
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        return;
                    }
                }
            }
        }
    }
}
