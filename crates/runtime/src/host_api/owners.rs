use super::{HostKernel, PluginManifestV2};

impl HostKernel {
    /// Active product roots, including installations with only a child enabled.
    pub fn active_plugin_owners(&self) -> Vec<String> {
        self.active_manifests
            .read()
            .map(|g| g.owner_ids().cloned().collect())
            .unwrap_or_default()
    }

    pub fn active_manifests(&self) -> Vec<PluginManifestV2> {
        let mut manifests: Vec<_> = self
            .active_manifests
            .read()
            .map(|g| g.values().map(|e| e.manifest.clone()).collect())
            .unwrap_or_default();
        manifests.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        manifests
    }

    pub fn active_manifest(&self, plugin_id: &str) -> Option<PluginManifestV2> {
        self.active_manifests
            .read()
            .ok()
            .and_then(|g| g.get(plugin_id).map(|e| e.manifest.clone()))
    }
}
