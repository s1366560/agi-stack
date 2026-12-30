//! Keep the signed manifest and its children with a local preview until
//! bootstrap has checked every required provider in the ordered batch.
use super::{agipkg, PluginInspectResult, PluginManager, PluginManifestV2, TempDirCleanup};
use crate::lifecycle::install::read_local_archive_bounded;

pub(crate) struct InspectedArchive {
    pub preview: PluginInspectResult,
    pub manifest: PluginManifestV2,
    pub components: Vec<PluginManifestV2>,
}

impl PluginManager {
    pub(crate) async fn inspect_local_archive(
        &self,
        archive_path: std::path::PathBuf,
        bootstrap: bool,
    ) -> Result<InspectedArchive, String> {
        let inspect_dir = self
            .profile_dir
            .join("staging")
            .join(format!("inspect-{}", uuid::Uuid::new_v4().simple()));
        let _inspect_guard = TempDirCleanup::new(inspect_dir.clone());
        let target_for_extract = inspect_dir.clone();
        tokio::task::spawn_blocking(move || {
            let bytes = read_local_archive_bounded(&archive_path)?;
            agipkg::extract(
                &bytes,
                &target_for_extract,
                agipkg::is_package(&archive_path.to_string_lossy()),
            )
        })
        .await
        .map_err(|e| format!("local archive inspect task failed: {e}"))??;
        self.inspect_with_manifests(&inspect_dir, None, None, bootstrap)
            .await
    }
}
