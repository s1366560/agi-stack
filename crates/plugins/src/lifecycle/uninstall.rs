//! Uninstall execution, local plugin source resolution, and RAII staging cleanup.

use std::path::{Component, Path, PathBuf};

use serde_json::json;

use crate::agipkg;
use crate::manager::PluginManager;
use crate::manifest::load_package_manifest;
use crate::task_queue::{TaskCompletion, TaskContext};

impl PluginManager {
    pub(super) async fn execute_uninstall_task(
        &self,
        ctx: TaskContext,
        plugin_id: &str,
    ) -> Result<TaskCompletion, String> {
        ctx.report(
            25,
            "unmounting",
            Some(format!("Unloading plugin '{plugin_id}'")),
        );
        ctx.check_cancelled()?;

        let serial = self.lock_profile().await?;
        self.check_component_owner(plugin_id)?;
        // Safe Mode skips automatic migration, but an explicit removal must
        // still preserve the complete pre-change ledger before publication.
        if self.external_plugins_disabled() {
            self.ledger
                .write()
                .map_err(|_| crate::config::commit::RECOVERY_PENDING)?
                .migrate_locked(&self.ledger_path)?;
        }
        let mut tx = self.begin_patch(None)?;
        if self.has_instances(plugin_id) {
            return Err("plugin_manager/row_conflict".into());
        }
        tx.next.remove_plugin(plugin_id);
        let manifest = self
            .packages
            .read()
            .ok()
            .and_then(|packages| packages.get(plugin_id).map(|pkg| pkg.manifest.clone()))
            .ok_or_else(|| format!("plugin '{plugin_id}' is not installed"))?;
        let durable = self
            .kernel
            .retains_policy(&manifest)
            .map_err(|e| e.to_string())?;
        let _admission = durable
            .then(|| self.kernel.freeze_policy_runs(plugin_id))
            .transpose()
            .map_err(|_| "plugin_manager/parallel_slots_busy: policy run in progress")?;
        let mut retiring = Vec::new();
        if agistack_runtime::session_module(&manifest) || durable {
            let release = self
                .release_view(plugin_id)
                .ok_or("missing session release")?;
            for digest in std::iter::once(release.artifact).chain(release.previous_artifact) {
                let in_use = if durable {
                    self.kernel
                        .policy_in_use(&manifest, &digest)
                        .await
                        .map_err(|e| e.to_string())?
                } else {
                    self.kernel
                        .session_artifacts()
                        .map_err(|e| e.to_string())?
                        .in_use(plugin_id, &digest)
                        .await
                        .map_err(|e| e.to_string())?
                };
                retiring.push(digest);
                if in_use {
                    return Err(
                        "plugin_manager/parallel_slots_busy: session has unfinished work".into(),
                    );
                }
            }
        }
        self.recover_config(&manifest).await?;

        let was_active = self.runtime().plugin_registry().is_active(plugin_id);
        let had_desktop = super::manifest_declares_desktop_capabilities(&manifest)
            || self
                .kernel
                .permissions()
                .plugin_grants(plugin_id)
                .iter()
                .any(|cap| super::is_desktop_capability(cap));
        let change = self.stage_lifecycle(std::iter::once(plugin_id))?;
        let mut next = self
            .ledger
            .read()
            .map_err(|_| "package ledger unavailable")?
            .clone();
        let record = next.packages.remove(plugin_id);
        let seed = next
            .parallel
            .remove(plugin_id)
            .map(|release| release.installation)
            .or_else(|| record.and_then(|r| r.seed_installation.map(|s| s.id)))
            .filter(|id| id.starts_with("seed:"));
        next.pending_seed_retirement =
            seed.as_ref()
                .map(|installation| crate::log_store::PendingSeedRetirement {
                    plugin_id: plugin_id.to_owned(),
                    installation: installation.clone(),
                });
        let mut retirement_error = None;
        // The distribution envelope owns no user data. Removing it releases
        // both signed components back to standalone management atomically.
        let detach = plugin_id == agipkg::automations::ID;
        if detach {
            for id in agipkg::automations::COMPONENTS {
                let record = next
                    .packages
                    .get_mut(id)
                    .ok_or("missing automation component")?;
                if record.source != agipkg::automations::SOURCE {
                    return Err("automation component ownership changed".into());
                }
                self.open_artifact(id, record)?;
                record.source = "local".into();
                let release = next
                    .parallel
                    .get_mut(id)
                    .ok_or("missing component release")?;
                release.revision = tx.next.revision;
                if let Some(old) = &mut release.previous {
                    if old.source == agipkg::automations::SOURCE {
                        old.source = "local".into();
                    }
                }
            }
        }
        let publication = change
            .view()
            .run(async {
                if self.runtime().plugin_registry().is_active(plugin_id) {
                    self.kernel
                        .unload_plugin(plugin_id, false)
                        .await
                        .map_err(|e| e.to_string())?;
                }
                ctx.report(60, "removing", Some("Removing package directory".into()));
                let target_dir = self.installed_dir.join(plugin_id);
                let backup = self
                    .profile_dir
                    .join(format!("uninstall-{}", uuid::Uuid::new_v4()));
                let staged = target_dir.exists();
                if staged {
                    if let Err(error) = std::fs::rename(&target_dir, &backup) {
                        change.rollback().await;
                        return Err(format!("stage uninstall: {error}"));
                    }
                }
                let fence = if durable {
                    self.prepare_policy_change(&manifest, &retiring, None, &tx, &next)
                        .await
                } else {
                    Ok(true)
                };
                let mut leases = None;
                let commit = (|| {
                    if !fence? {
                        return Err(
                            "plugin_manager/parallel_slots_busy: policy run in progress".into()
                        );
                    }
                    let publish = || {
                        let mut publication = self.lock_install_publication()?;
                        publication.publish(tx, next)?;
                        publication.packages.remove(plugin_id);
                        if detach {
                            for id in agipkg::automations::COMPONENTS {
                                if let Some(row) = publication.packages.get_mut(id) {
                                    row.source = "local".into();
                                }
                            }
                        }
                        Ok::<_, String>(())
                    };
                    if let Some(installation) = &seed {
                        // A stale replica must never revoke a successor's leases.
                        let backend = self
                            .ui_leases
                            .backend()?
                            .ok_or("shared seed backend unavailable")?;
                        let mut published = false;
                        let result = backend.retire_seed_installation(
                            plugin_id,
                            installation,
                            Box::new(|| {
                                publish()?;
                                published = true;
                                Ok(())
                            }),
                        );
                        if !published {
                            result?;
                            return Err("shared seed retirement omitted publication".into());
                        }
                        // Never restore old files after a successful local commit.
                        retirement_error = result.err();
                        Ok(())
                    } else {
                        leases = self.stage_ui_revocation([plugin_id])?;
                        publish()
                    }
                })();
                if let Err(error) = commit {
                    if staged {
                        std::fs::rename(&backup, &target_dir)
                            .map_err(|_| crate::config::commit::RECOVERY_PENDING)?;
                    }
                    change.rollback().await;
                    self.restore_ui_revocation(leases, &error)?;
                    return Err(error);
                }
                let _backup = TempDirCleanup::new(backup);
                if manifest.runtime.parallel && !self.kernel.has_retired_executions(plugin_id) {
                    self.collect_unselected(plugin_id, None);
                }
                self.kernel.permissions().revoke_plugin_grants(plugin_id);
                // A shared seed's backend purges shared data under the same
                // lock as retirement. By now another pod may own a new seed.
                if seed.is_none() {
                    self.purge_config_secrets(plugin_id, &manifest).await;
                    if let Ok(storage) = self.kernel.storage_port() {
                        let _ = storage.purge_plugin(plugin_id).await;
                    }
                    if let Some(secrets) = self.kernel.secret_port() {
                        let _ = secrets.purge_plugin(plugin_id).await;
                    }
                }

                self.artifact_cache.invalidate_plugin(plugin_id);
                self.artifact_cache.invalidate_dir(&target_dir);
                if let Ok(mut pr) = self.pending_restarts.write() {
                    pr.retain(|item| item.plugin_id != plugin_id);
                }

                self.logs.record(
                    "info",
                    "uninstall",
                    Some(plugin_id),
                    Some(ctx.task_id()),
                    format!("Uninstalled plugin '{plugin_id}'"),
                    json!({}),
                );

                Ok::<_, String>((
                    change.commit(),
                    TaskCompletion {
                        summary_line: Some(format!("Uninstalled '{plugin_id}'")),
                        needs_restart: false,
                        needs_reload: true,
                    },
                ))
            })
            .await;
        let mut recovery = self.recover_policy_change().await;
        let (notify, result) = publication?;
        if seed.is_some() && recovery.is_ok() && retirement_error.is_none() {
            recovery = self.finish_seed_retirement(false).await;
        }
        self.kernel.events().revoke_executions(plugin_id);
        if was_active && had_desktop {
            self.revoke_desktop_leases_if_applicable(&[plugin_id.to_string()])
                .await;
        }
        if manifest.ui.native_companion.is_some() {
            self.notify_companion_uninstalled(plugin_id).await;
        }
        drop(serial);
        notify.await;
        recovery?;
        if let Some(error) = retirement_error {
            return Err(error);
        }
        Ok(result)
    }

    /// Called under the exclusive profile lock, after policy recovery has
    /// compared the original ledger bytes. A crash or lost database reply
    /// leaves an idempotent retry in the same ledger as the local removal.
    pub(crate) async fn finish_seed_retirement(&self, retry: bool) -> Result<(), String> {
        use crate::config::commit::RECOVERY_PENDING;

        let pending = {
            let ledger = self.ledger.read().map_err(|_| RECOVERY_PENDING)?;
            let Some(pending) = &ledger.pending_seed_retirement else {
                return Ok(());
            };
            if self.profile_name != "cloud"
                || !agistack_runtime::is_valid_plugin_id(&pending.plugin_id)
                || !pending.installation.starts_with("seed:")
                || ledger.packages.contains_key(&pending.plugin_id)
                || ledger.parallel.contains_key(&pending.plugin_id)
            {
                return Err(RECOVERY_PENDING.into());
            }
            pending.clone()
        };
        let backend = self.ui_leases.backend()?.ok_or(RECOVERY_PENDING)?;
        if retry {
            backend.retire_seed_installation(
                &pending.plugin_id,
                &pending.installation,
                Box::new(|| Ok(())),
            )?;
        }
        if backend.uses_local_seed_vault() {
            if let Some(secrets) = self.kernel.secret_port() {
                secrets
                    .purge_plugin(&pending.plugin_id)
                    .await
                    .map_err(|_| RECOVERY_PENDING)?;
            }
        }
        let mut ledger = self.ledger.write().map_err(|_| RECOVERY_PENDING)?;
        let mut next = ledger.clone();
        next.pending_seed_retirement = None;
        next.save(&self.ledger_path)?;
        *ledger = next;
        Ok(())
    }
}

const MAX_LOCAL_ARCHIVE_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) enum LocalPluginSource {
    Directory(PathBuf),
    Archive(PathBuf),
}

fn is_supported_local_archive_name(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".agipkg")
        || lower.ends_with(".tar.gz")
        || lower.ends_with(".tgz")
        || lower.ends_with(".zip")
}

pub(crate) fn resolve_local_source(spec: &str) -> Result<Option<LocalPluginSource>, String> {
    let stripped = spec
        .strip_prefix("file://localhost")
        .or_else(|| spec.strip_prefix("file://"))
        .or_else(|| spec.strip_prefix("file:"));
    let candidate = PathBuf::from(stripped.unwrap_or(spec));
    // Explicit local paths stay local even when the file is missing. Leave
    // bare IDs, scoped packages and remote URLs for the market resolver.
    let unresolved = || {
        if stripped.is_some()
            || matches!(
                candidate.components().next(),
                Some(
                    Component::RootDir
                        | Component::Prefix(_)
                        | Component::CurDir
                        | Component::ParentDir
                )
            )
        {
            Err("unable to resolve plugin spec: expected a local directory or archive".into())
        } else {
            Ok(None)
        }
    };
    let Ok(meta) = std::fs::symlink_metadata(&candidate) else {
        return unresolved();
    };
    if meta.file_type().is_symlink() {
        return Err(format!(
            "refusing to install local plugin from symlink '{}'",
            candidate.display()
        ));
    }
    if meta.is_dir() {
        return Ok(Some(LocalPluginSource::Directory(candidate)));
    }
    if meta.is_file() && is_supported_local_archive_name(&candidate) {
        return Ok(Some(LocalPluginSource::Archive(candidate)));
    }
    // Non-archive local files (e.g. file:///etc/passwd) are never opened or read.
    unresolved()
}

/// Reject symlinks, limit legacy archives to 16 MiB and portable packages to 64 MiB.
pub(crate) fn read_local_archive_bounded(path: &Path) -> Result<Vec<u8>, String> {
    if agipkg::is_package(&path.to_string_lossy()) {
        agipkg::read_archive(path)
    } else {
        agipkg::read_file(path, MAX_LOCAL_ARCHIVE_BYTES)
    }
}

pub(super) fn guess_plugin_id_from_spec(spec: &str) -> String {
    if let Ok(Some(src)) = resolve_local_source(spec) {
        match src {
            LocalPluginSource::Directory(p) => {
                if let Ok(m) = load_package_manifest(&p) {
                    return m.id;
                }
                if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                    return name.to_string();
                }
            }
            LocalPluginSource::Archive(p) => {
                if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                    let lower = name.to_ascii_lowercase();
                    let stripped = if lower.ends_with(".tar.gz") || lower.ends_with(".agipkg") {
                        &name[..name.len() - 7]
                    } else if lower.ends_with(".tgz") || lower.ends_with(".zip") {
                        &name[..name.len() - 4]
                    } else {
                        name
                    };
                    if !stripped.is_empty() {
                        return stripped.to_string();
                    }
                }
            }
        }
    }
    spec.to_string()
}

/// RAII cleanup guard ensuring temporary staging, backup, and inspect directories
/// are always removed on early `?` returns, cancellations, or unwinds.
pub(crate) struct TempDirCleanup(Option<PathBuf>);

impl TempDirCleanup {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    pub(crate) fn keep(mut self) {
        self.0 = None;
    }

    pub(crate) fn cleanup_now(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

impl Drop for TempDirCleanup {
    fn drop(&mut self) {
        self.cleanup_now();
    }
}

#[cfg(test)]
mod tests {
    use super::resolve_local_source;

    #[test]
    fn unresolved_file_specs_never_fall_back_to_market_lookup() {
        let root = tempfile::tempdir().unwrap();
        let text = root.path().join("readme.txt");
        std::fs::write(&text, "not a package").unwrap();
        for spec in [
            root.path().join("missing.agipkg").display().to_string(),
            text.display().to_string(),
            "./missing-local-package.agipkg".into(),
            "../missing-local-directory".into(),
            format!("file://{}", text.display()),
            format!("file:{}", root.path().join("missing.agipkg").display()),
        ] {
            assert!(
                matches!(
                    resolve_local_source(&spec),
                    Err(message) if message.contains("expected a local directory or archive")
                ),
                "{spec}"
            );
        }
        for spec in [
            "acme.sample",
            "acme.sample@1.2.3",
            "@scope/sample@1.2.3",
            "https://example.org/sample.agipkg",
            "oci://example.org/acme/sample:latest",
        ] {
            assert!(resolve_local_source(spec).unwrap().is_none());
        }
    }
}
