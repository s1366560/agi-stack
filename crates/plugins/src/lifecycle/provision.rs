//! Explicit, local, install-only bootstrap for profiles without an HTTP API.
use super::install::product::Feature;
use crate::{agipkg, CompatibilityState, PluginInstallRequest, PluginManager, PluginTaskStatus};
use agistack_runtime::plugin_owner;
use std::{collections::BTreeSet, path::PathBuf, sync::Arc};

impl PluginManager {
    pub(crate) fn ensure_provisionable(
        &self,
        id: &str,
        preview: &crate::PluginInspectResult,
    ) -> Result<(), String> {
        if self.external_plugins_disabled() {
            return Err("external plugins disabled".into());
        }
        if id != preview.id {
            return Err(format!("expected {id}, got {}", preview.id));
        }
        self.ensure_not_retired(id)
    }

    /// A shared Cloud seed can leave a local cleanup marker after a lost
    /// commit reply. Recover it through the normal exclusive profile lock
    /// before consulting the installation-only guard or scanning stale files.
    pub(super) async fn recover_seed_before_provisioning(&self) -> Result<(), String> {
        let pending = self
            .ledger
            .read()
            .map_err(|_| "package ledger unavailable")?
            .pending_seed_retirement
            .is_some();
        if pending {
            drop(self.lock_profile().await?);
        }
        Ok(())
    }

    /// A bundle or transitive dependency cannot silently restore a plugin
    /// after uninstall. Check before planning and again under the commit lock.
    pub(super) fn ensure_not_retired(&self, id: &str) -> Result<(), String> {
        if self
            .ledger
            .read()
            .map_err(|_| "package ledger unavailable")?
            .retired
            .contains_key(id)
        {
            return Err(format!("{id} requires explicit reinstall"));
        }
        Ok(())
    }

    /// Preserve inactive packages and surface a repair action for directories
    /// skipped by the boot scanner. Never replace them in an install-only flow.
    pub(super) fn blocked_install(&self, id: &str) -> Result<Option<String>, String> {
        if !agistack_runtime::is_valid_plugin_id(id) {
            return Err("invalid plugin id".into());
        }
        if self.parallel_entry(id).is_some() && self.manifest_for(id).is_none() {
            return Ok(Some(format!(
                "{id} requires explicit repair: invalid default artifact"
            )));
        }
        let dir = self.installed_dir.join(id);
        if !dir.try_exists().map_err(|e| e.to_string())? || self.manifest_for(id).is_some() {
            return Ok(None);
        }
        let reason = self
            .read_installed(&dir)
            .err()
            .unwrap_or_else(|| "package was not loaded".into());
        Ok(Some(format!("{id} requires explicit repair: {reason}")))
    }

    /// Inspect the complete input before the first FIFO mutation. A present
    /// package, including a disabled or quarantined one, is never overwritten.
    pub async fn provision_missing(self: &Arc<Self>, files: &[PathBuf]) -> Result<(), String> {
        self.provision_selected(files, None).await
    }

    pub(super) async fn provision_selected(
        self: &Arc<Self>,
        files: &[PathBuf],
        selected: Option<&BTreeSet<String>>,
    ) -> Result<(), String> {
        if !files.is_empty() {
            self.recover_seed_before_provisioning().await?;
        }
        let mut pending = Vec::new();
        let mut seen = BTreeSet::new();
        let mut inputs = Vec::new();
        // Keep the signed sources alive until the FIFO operation has finished.
        let mut bundled = BTreeSet::new();
        let mut staging = Vec::new();
        for file in files {
            if file.extension().is_some_and(|ext| ext == "agibundle") {
                let path = file.clone();
                let profile = self.profile_dir.clone();
                let (dir, members) = tokio::task::spawn_blocking(move || {
                    let bundle = agipkg::bundle::load(&path, &profile)?;
                    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
                    let mut paths = Vec::new();
                    for (id, bytes) in bundle.members {
                        let path = dir.path().join(format!("{id}.agipkg"));
                        agipkg::write_atomic(&path, &bytes)?;
                        paths.push(path);
                    }
                    Ok::<_, String>((dir, paths))
                })
                .await
                .map_err(|_| "failed to read plugin bundle")??;
                staging.push(dir);
                for member in members {
                    let id = member
                        .file_stem()
                        .and_then(|n| n.to_str())
                        .ok_or("invalid component")?;
                    if selected.is_none_or(|requested| requested.contains(id)) {
                        bundled.insert(id.to_owned());
                        inputs.push(member);
                    }
                }
            } else {
                inputs.push(file.clone());
            }
        }
        for file in &inputs {
            if !file.is_file() || file.extension().is_none_or(|s| s != "agipkg") {
                return Err("--plugin-package requires a local .agipkg or .agibundle".into());
            }
            let path = file.canonicalize().map_err(|e| e.to_string())?;
            let spec = path
                .to_str()
                .ok_or("package path must be UTF-8")?
                .to_owned();
            let archive = self.inspect_local_archive(path, true).await?;
            let preview = &archive.preview;
            if !preview.trusted
                || !preview.entries_valid
                || preview.compatibility.state == CompatibilityState::Incompatible
            {
                return Err(preview.entry_error.clone().unwrap_or_else(|| {
                    format!("untrusted or incompatible package: {}", preview.id)
                }));
            }
            if !seen.insert(preview.id.clone()) {
                return Err(format!("duplicate bootstrap package: {}", preview.id));
            }
            if preview.installed {
                continue;
            }
            self.ensure_not_retired(&preview.id)?;
            if let Some(reason) = self.blocked_install(&preview.id)? {
                return Err(reason);
            }
            // v1 distributions may include serial, declarative plugins.
            // Only parallel Wasm products support a shared execution branch.
            if preview.kind != agistack_runtime::PluginRuntimeKind::WasmModule
                || !archive.manifest.runtime.parallel
            {
                bundled.remove(&preview.id);
            }
            pending.push((spec, archive));
        }

        use crate::agipkg::automations::{COMPONENTS, ID};
        if seen.contains(ID)
            && COMPONENTS.iter().any(|id| {
                seen.contains(*id)
                    || (self.manifest_for(ID).is_none() && self.manifest_for(id).is_some())
            })
        {
            return Err("Use a single automation archive. Existing component adoption requires an explicit installation".into());
        }
        let mut ordered = Vec::new();
        let mut provided = BTreeSet::new();
        let mut providers = self.kernel.active_manifests();
        while !pending.is_empty() {
            let available =
                |dep: &String| provided.contains(dep) || self.kernel.is_dependency_satisfied(dep);
            let Some(index) = pending
                .iter()
                .position(|(_, p)| p.preview.dependencies.iter().all(available))
            else {
                let missing = pending
                    .iter()
                    .flat_map(|(_, p)| &p.preview.dependencies)
                    .filter(|d| !available(d))
                    .collect::<BTreeSet<_>>();
                return Err(format!(
                    "missing, disabled or cyclic plugin dependencies: {missing:?}"
                ));
            };
            let (spec, archive) = pending.remove(index);
            let preview = archive.preview;
            // Fresh components start disabled. Their requirements affect the
            // order, but their own capabilities cannot satisfy other packages.
            for component in &archive.components {
                Self::validate_parallel_with_providers(component, providers.clone())?;
            }
            providers.push(archive.manifest);
            provided.insert(preview.id.clone());
            provided.extend(preview.provides);
            ordered.push((
                spec,
                preview.id,
                preview.package_sha256.ok_or("missing preview digest")?,
            ));
        }
        // One signed product occupies one FIFO slot. Resolve the external
        // dependencies of its components before creating the private branch.
        let mut remaining = ordered;
        while !remaining.is_empty() {
            let (spec, id, digest) = remaining.remove(0);
            let owner = plugin_owner(&id);
            let task = if bundled.contains(&id)
                && remaining
                    .iter()
                    .any(|(_, other, _)| bundled.contains(other) && plugin_owner(other) == owner)
            {
                let mut features = vec![Feature {
                    spec,
                    id: id.clone(),
                    digest,
                }];
                while let Some(index) = remaining.iter().position(|(_, other, _)| {
                    bundled.contains(other) && plugin_owner(other) == owner
                }) {
                    let (spec, id, digest) = remaining.remove(index);
                    features.push(Feature { spec, id, digest });
                }
                self.enqueue_product(features)?
            } else {
                self.enqueue_bootstrap_package(
                    PluginInstallRequest {
                        spec,
                        accept_risk: false,
                        allow_incompatible: false,
                        risk_reason: None,
                    },
                    None,
                    Some(digest),
                )?
            };
            let done = self
                .tasks
                .wait_for(&task.id, 120_000)
                .await
                .ok_or("bootstrap task missing")?;
            if done.status != PluginTaskStatus::Done {
                return Err(format!(
                    "bootstrap {id}: {}",
                    done.error.unwrap_or(done.stage)
                ));
            }
        }
        Ok(())
    }
}
