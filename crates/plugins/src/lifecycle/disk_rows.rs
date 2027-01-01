//! Resolve the package once. The host binds every registration and capability
//! to the row ID, while retaining the package ID for its code and declarations.
use crate::config::patch::ProfilePatchFile;
use crate::execution::PackageZeroPrivilegePlugin;
use crate::fiber_bridge::InstalledPackageState;
use crate::manager::PluginManager;
use agistack_runtime::{PluginManifestV2, PluginRuntimeKind, ZeroPrivilegePlugin};
use std::path::Path;
use std::sync::Arc;

pub(super) fn guest_bytes(dir: &Path, manifest: &PluginManifestV2) -> Result<Vec<u8>, String> {
    use std::io::Read;
    const MAX_BYTES: u64 = 32 * 1024 * 1024;
    manifest.validate()?;
    let entry = manifest
        .runtime
        .entry
        .as_deref()
        .ok_or("missing module entry")?;
    let root = dir.canonicalize().map_err(|_| "invalid plugin directory")?;
    let path = crate::manifest::safe_join(&root, entry, "runtime.entry")?;
    let metadata = path.metadata().map_err(|_| "cannot inspect wasm entry")?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES {
        return Err("invalid wasm module size or file".into());
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|_| "cannot read wasm entry")?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("oversized wasm module".into());
    }
    Ok(bytes)
}

pub(crate) struct ProcessPreflightGuard<'a> {
    manager: &'a PluginManager,
    id: String,
}

impl Drop for ProcessPreflightGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.manager.process_preflights.lock() {
            guard.remove(&self.id);
        }
    }
}

pub(crate) struct PreStagedArtifactGuard<'a> {
    manager: &'a PluginManager,
    id: String,
    active: bool,
}

impl PreStagedArtifactGuard<'_> {
    pub(crate) fn disarm(&mut self) {
        self.active = false;
    }

    pub(crate) fn cleanup_now(&mut self) {
        if self.active {
            self.active = false;
            self.manager.collect_unselected(&self.id, None);
        }
    }
}

impl Drop for PreStagedArtifactGuard<'_> {
    fn drop(&mut self) {
        self.cleanup_now();
    }
}

impl PluginManager {
    /// Validate a candidate package runtime outside `ProfileLock`.
    /// For enabled process plugins eligible for activation, performs a single
    /// `Purpose::Preflight` warming `MountCache` so `ProcessPlugin::activate`
    /// under `ProfileLock` does not spawn a redundant second worker.
    pub(crate) async fn prepare_runtime_for_install<'a>(
        &'a self,
        package_dir: &Path,
        manifest: &PluginManifestV2,
        trust: &crate::agipkg::PackageTrust,
        allow_incompatible_exempt: bool,
        only_missing: bool,
    ) -> Result<ProcessPreflightGuard<'a>, String> {
        let guard = ProcessPreflightGuard {
            manager: self,
            id: manifest.id.clone(),
        };
        if manifest.runtime.is_process() {
            let bytes = guest_bytes(package_dir, manifest)?;
            let will_activate = self
                .patch
                .read()
                .ok()
                .is_some_and(|p| p.is_enabled(&manifest.id, true));
            let compat_ok = allow_incompatible_exempt
                || self.evaluate_manifest_compat(manifest).state
                    != crate::manifest::CompatibilityState::Incompatible;
            let skip_only_missing = only_missing && self.manifest_for(&manifest.id).is_some();
            if will_activate
                && compat_ok
                && !skip_only_missing
                && self.prevent_downgrade(&manifest.id, trust).is_ok()
            {
                let settings = self.kernel.effective_settings(manifest);
                let mut config = self
                    .patch
                    .read()
                    .map_err(|_| "profile patch unavailable")?
                    .config_for(&manifest.id, &settings.defaults);
                self.hydrate_config_secrets(&manifest.id, manifest, &mut config)
                    .await;
                let preflight =
                    crate::execution::process::preflight_process_module(manifest, &bytes, config)
                        .await?;
                if let Ok(mut map) = self.process_preflights.lock() {
                    map.insert(manifest.id.clone(), preflight);
                }
            } else {
                crate::validate_process_module(manifest, &bytes).await?;
            }
            return Ok(guard);
        }
        self.validate_package_runtime(package_dir, manifest).await?;
        Ok(guard)
    }

    /// Stage a newly seen signed parallel artifact and warm `ArtifactCache`
    /// BEFORE acquiring `ProfileLock`. The returned guard reclaims the
    /// unselected artifact unless disarmed after commit.
    pub(crate) fn prestage_parallel_artifact<'a>(
        &'a self,
        staging_dir: &Path,
        manifest: &PluginManifestV2,
        trust: &crate::agipkg::PackageTrust,
        source_label: &str,
        sha256: &str,
    ) -> Result<PreStagedArtifactGuard<'a>, String> {
        let mut guard = PreStagedArtifactGuard {
            manager: self,
            id: manifest.id.clone(),
            active: false,
        };
        if !(manifest.runtime.parallel
            && trust.trusted
            && trust.portable
            && trust.signer_key_id.is_some())
        {
            return Ok(guard);
        }
        let target = self.artifact_dir(sha256)?;
        if target == staging_dir || target.try_exists().map_err(|e| e.to_string())? {
            return Ok(guard);
        }
        self.store_artifact(staging_dir, sha256)?;
        guard.active = true;
        let candidate = crate::log_store::InstalledVersionRecord {
            plugin_id: manifest.id.clone(),
            version: manifest.version.clone(),
            previous_version: None,
            source: source_label.to_owned(),
            installed_at_ms: 0,
            updated_at_ms: 0,
            sha256: sha256.to_owned(),
            package_trust: Some(trust.clone()),
            seed_installation: None,
        };
        self.open_artifact_fresh(&manifest.id, &candidate)?;
        Ok(guard)
    }

    pub(crate) async fn validate_package_runtime(
        &self,
        package_dir: &Path,
        manifest: &PluginManifestV2,
    ) -> Result<(), String> {
        if manifest.runtime.is_process() {
            let bytes = guest_bytes(package_dir, manifest)?;
            return crate::validate_process_module(manifest, &bytes).await;
        }
        if manifest.runtime.kind == PluginRuntimeKind::WasmModule {
            return self.compile_guest(package_dir, manifest).await.map(drop);
        }
        if manifest.runtime.kind != PluginRuntimeKind::WasmJs {
            return Ok(());
        }
        let entry = manifest
            .runtime
            .entry
            .as_deref()
            .ok_or_else(|| format!("wasm_js plugin '{}' missing runtime.entry", manifest.id))?;
        let entry_path = package_dir.join(entry);
        let source = std::fs::read_to_string(&entry_path)
            .map_err(|e| format!("read plugin entry '{}': {e}", entry_path.display()))?;
        let ptc = Arc::clone(&self.ptc);
        let cache = self.profile_dir.join("cache/quickjs");
        tokio::task::spawn_blocking(move || {
            ptc.validate_js_syntax(&source)?;
            crate::wasm_host::prepare_plugin(
                ptc.as_ref(),
                &source,
                &agistack_runtime::JsExecQuota::default(),
                Some(&cache),
            )
            .map(|_| ())
        })
        .await
        .map_err(|e| format!("JS syntax validation task failed: {e}"))?
        .map_err(|e| e.to_string())
    }

    pub(crate) fn instance_source(&self, package: &str) -> Option<String> {
        self.packages
            .read()
            .ok()?
            .contains_key(package)
            .then(|| "installed".to_owned())
    }

    pub(crate) fn has_instances(&self, package: &str) -> bool {
        self.patch
            .read()
            .map_or(true, |patch| patch.instances().any(|(_, p)| p == package))
    }

    pub(crate) fn disk_package_for(&self, id: &str) -> Option<InstalledPackageState> {
        let patch = self.patch.read().ok()?;
        let package = match patch
            .plugins
            .get(id)
            .filter(|row| row.op.as_deref() == Some("insert"))
        {
            Some(row) if row.source.as_deref() == Some("installed") => row.plugin_id.as_deref()?,
            Some(_) => return None,
            None => id,
        };
        self.packages.read().ok()?.get(package).cloned()
    }

    pub(crate) async fn compile_guest(
        &self,
        dir: &std::path::Path,
        manifest: &PluginManifestV2,
    ) -> Result<Arc<dyn ZeroPrivilegePlugin>, String> {
        let ptc = Arc::clone(&self.ptc);
        let manifest = manifest.clone();
        let dir = dir.to_owned();
        tokio::task::spawn_blocking(move || {
            let bytes = guest_bytes(&dir, &manifest)?;
            ptc.compile_wasm_module(&bytes, manifest)
                .map_err(|e| e.to_string())
        })
        .await
        .map_err(|_| "wasm compiler unavailable")?
    }

    pub(crate) async fn disk_implementation(
        &self,
        pkg: &InstalledPackageState,
        replacing: bool,
    ) -> Result<Arc<dyn ZeroPrivilegePlugin>, String> {
        self.prepare_disk_implementation(pkg, replacing, false, None)
            .await
    }

    pub(crate) fn uses_session_pair(&self, manifest: &PluginManifestV2) -> Result<bool, String> {
        Ok(agistack_runtime::session_module(manifest)
            || self
                .kernel
                .retains_policy(manifest)
                .map_err(|e| e.to_string())?)
    }

    pub(crate) async fn prepare_disk_implementation(
        &self,
        pkg: &InstalledPackageState,
        replacing: bool,
        restoring: bool,
        desired: Option<&crate::log_store::ParallelRelease>,
    ) -> Result<Arc<dyn ZeroPrivilegePlugin>, String> {
        self.revalidate_mount(pkg)?;
        if pkg.manifest.runtime.parallel {
            self.validate_parallel_candidate(&pkg.manifest)?;
        }
        if pkg.manifest.runtime.kind == PluginRuntimeKind::NativeModule {
            return Err("disk package cannot load a native factory".into());
        }
        if pkg.manifest.runtime.is_process() {
            let bytes = crate::agipkg::process_module(pkg, &self.profile_dir)?;
            let preflight = self
                .process_preflights
                .lock()
                .ok()
                .and_then(|mut map| map.remove(&pkg.manifest.id));
            return Ok(Arc::new(crate::execution::process::ProcessPlugin::new(
                pkg.manifest.clone(),
                bytes,
                self.process_diagnostics.clone(),
                restoring,
                preflight,
            )));
        }
        let compiled = if self.uses_session_pair(&pkg.manifest)? {
            Some(self.compile_session_pair(pkg, desired).await?)
        } else if pkg.manifest.runtime.kind == PluginRuntimeKind::WasmModule {
            Some(self.compile_guest(&pkg.dir, &pkg.manifest).await?)
        } else {
            None
        };
        let signed_js = if pkg.manifest.runtime.bytecode_entry.is_some() {
            let profile = self.profile_dir.clone();
            let dir = pkg.dir.clone();
            tokio::task::spawn_blocking(move || crate::agipkg::trusted_bytecode(&dir, &profile))
                .await
                .map_err(|e| e.to_string())?
        } else {
            None
        };
        Ok(Arc::new(PackageZeroPrivilegePlugin {
            sidecars: self.sidecars.clone(),
            replacing,
            compiled,
            signed_js,
            package_dir: pkg.dir.clone(),
            manifest: pkg.manifest.clone(),
            ptc: Arc::clone(&self.ptc),
        }))
    }

    pub(crate) async fn activate_patch_candidate(
        &self,
        manifest: &PluginManifestV2,
        patch: &ProfilePatchFile,
        config: serde_json::Value,
        grants: Vec<String>,
    ) -> Result<(), String> {
        let id = &manifest.id;
        let package = patch
            .plugins
            .get(id)
            .and_then(|row| row.plugin_id.as_deref())
            .unwrap_or(id);
        let disk = self
            .packages
            .read()
            .map_err(|_| "plugin registry unavailable")?
            .get(package)
            .cloned();
        let plugin = match disk {
            Some(pkg) => self.disk_implementation(&pkg, false).await?,
            None => self
                .native_factories
                .read()
                .map_err(|_| "factory registry unavailable")?
                .get(package)
                .cloned()
                .ok_or("unknown plugin factory")?
                .build(),
        };
        let resource = self.resource_id_for(patch, id)?;
        self.mount_prepared(manifest, plugin, config, grants, &resource)
            .await
    }
}
