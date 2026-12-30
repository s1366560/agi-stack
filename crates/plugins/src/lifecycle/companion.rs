//! Generic, plugin-agnostic native UI companion lifecycle hook for [`PluginManager`].
//!
//! Keeps `crates/runtime` 100% `wasm32`-clean by invoking an optional Host-attached
//! [`NativeCompanionHostHook`] whenever a plugin declaring `[ui.native_companion]`
//! activates, publishes a parallel upgrade, disables, or uninstalls.

use std::path::Path;
use std::sync::Arc;

use agistack_runtime::PluginManifestV2;
use async_trait::async_trait;
use serde_json::json;

use crate::manager::PluginManager;
use crate::program::{resolve_native_companion, Program};

/// Verified activation payload handed to [`NativeCompanionHostHook::on_companion_activated`].
#[derive(Debug, Clone)]
pub struct NativeCompanionActivation {
    pub plugin_id: String,
    pub generation: u64,
    pub program: Arc<Program>,
    pub locale: String,
    pub patch_revision: Option<u64>,
}

/// Plugin-agnostic Host lifecycle hook for plugins declaring `[ui.native_companion]`.
#[async_trait]
pub trait NativeCompanionHostHook: Send + Sync {
    async fn on_companion_activated(
        &self,
        activation: NativeCompanionActivation,
    ) -> Result<(), String>;

    async fn on_companion_disabled(&self, plugin_id: &str, patch_revision: Option<u64>);

    async fn on_companion_uninstalled(&self, plugin_id: &str);
}

impl PluginManager {
    /// Attaches the Host-side native UI companion lifecycle hook (Desktop profile only).
    pub fn attach_native_companion_hook(&self, hook: Arc<dyn NativeCompanionHostHook>) {
        if let Ok(mut slot) = self.native_companion_hook.write() {
            *slot = Some(hook);
        }
    }

    pub(crate) fn native_companion_hook(&self) -> Option<Arc<dyn NativeCompanionHostHook>> {
        self.native_companion_hook
            .read()
            .ok()
            .and_then(|g| g.clone())
    }

    pub(crate) fn manifest_has_native_companion(&self, plugin_id: &str) -> bool {
        self.manifest_for(plugin_id)
            .is_some_and(|m| m.ui.native_companion.is_some())
    }

    fn resolve_companion_locale(&self, plugin_id: &str, manifest: &PluginManifestV2) -> String {
        let cfg = self
            .runtime()
            .settings()
            .get_raw(&format!("plugin:{plugin_id}"))
            .or_else(|| {
                self.patch.read().ok().map(|p| {
                    p.config_for(
                        plugin_id,
                        &self.kernel.effective_settings(manifest).defaults,
                    )
                })
            });
        cfg.as_ref()
            .and_then(|v| {
                v.get("locale")
                    .or_else(|| v.get("language"))
                    .and_then(|s| s.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "en".to_owned())
    }

    /// Resolves and verifies the signed `[ui.native_companion]` binary for an
    /// active disk package and notifies the attached [`NativeCompanionHostHook`].
    pub(crate) async fn notify_companion_activated_for_package(
        &self,
        plugin_id: &str,
        manifest: &PluginManifestV2,
        package_dir: &Path,
    ) -> Result<(), String> {
        let Some(companion) = manifest.ui.native_companion.as_ref() else {
            return Ok(());
        };
        let Some(hook) = self.native_companion_hook() else {
            return Ok(());
        };
        let Some(generation) = self
            .runtime()
            .plugin_registry()
            .active_generation(plugin_id)
        else {
            return Ok(());
        };
        let Some(program) = resolve_native_companion(package_dir, companion)? else {
            return Ok(());
        };
        let locale = self.resolve_companion_locale(plugin_id, manifest);
        let patch_revision = self.patch_revision().ok();
        hook.on_companion_activated(NativeCompanionActivation {
            plugin_id: plugin_id.to_owned(),
            generation,
            program: Arc::new(program),
            locale,
            patch_revision,
        })
        .await
    }

    /// Notifies the attached companion hook if `plugin_id` is an active disk
    /// package declaring `[ui.native_companion]`.
    pub(crate) async fn notify_companion_activated_if_applicable(
        &self,
        plugin_id: &str,
    ) -> Result<(), String> {
        let Some(pkg) = self.disk_package_for(plugin_id) else {
            return Ok(());
        };
        if pkg.manifest.ui.native_companion.is_none() {
            return Ok(());
        }
        self.notify_companion_activated_for_package(plugin_id, &pkg.manifest, &pkg.dir)
            .await
    }

    pub(crate) async fn notify_companion_disabled(&self, plugin_id: &str) {
        if let Some(hook) = self.native_companion_hook() {
            hook.on_companion_disabled(plugin_id, self.patch_revision().ok())
                .await;
        }
    }

    pub(crate) async fn notify_companion_uninstalled(&self, plugin_id: &str) {
        if let Some(hook) = self.native_companion_hook() {
            hook.on_companion_uninstalled(plugin_id).await;
        }
    }

    pub(crate) async fn notify_companion_after_parallel_publish(
        &self,
        plugin_id: &str,
        manifest: &PluginManifestV2,
        package_dir: Option<&Path>,
        enabled: bool,
        was_active: bool,
    ) -> Option<String> {
        manifest.ui.native_companion.as_ref()?;
        if enabled {
            if let Some(dir) = package_dir {
                if let Err(err) = self
                    .notify_companion_activated_for_package(plugin_id, manifest, dir)
                    .await
                {
                    let msg = format!("Native companion activation failed after publish: {err}");
                    self.logs.record(
                        "error",
                        "lifecycle",
                        Some(plugin_id),
                        None,
                        msg.clone(),
                        json!({}),
                    );
                    return Some(msg);
                }
            }
        } else if was_active {
            self.notify_companion_disabled(plugin_id).await;
        }
        None
    }

    pub(crate) async fn apply_companion_publish_notice(
        &self,
        notice: PostPublishCompanionNotice,
        result: &mut crate::task_queue::TaskCompletion,
    ) {
        if let Some(warn) = self
            .notify_companion_after_parallel_publish(
                &notice.manifest.id,
                &notice.manifest,
                notice.dir.as_deref(),
                notice.enabled,
                notice.was_active,
            )
            .await
        {
            let base = result.summary_line.take().unwrap_or_default();
            result.summary_line = Some(format!("{base} (warning: {warn})"));
        }
    }
}

pub(crate) struct PostPublishCompanionNotice {
    pub manifest: PluginManifestV2,
    pub dir: Option<std::path::PathBuf>,
    pub enabled: bool,
    pub was_active: bool,
}

#[cfg(test)]
#[path = "companion_tests.rs"]
mod tests;
