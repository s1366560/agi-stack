use super::*;
use std::path::Path;

impl PluginManager {
    pub(in crate::lifecycle::uninstall) fn cleanup_files(
        &self,
        id: &str,
        row: &RetiredInstallation,
        seed: bool,
    ) -> Result<(), String> {
        let generation = uuid::Uuid::parse_str(&row.generation).map_err(|_| STALE)?;
        if let Some(digest) = &row.installed_dir_digest {
            if self.installed_dir.is_symlink() {
                return Err(STALE.into());
            }
            self.remove_verified(&self.installed_dir.join(id), digest, generation, 0)?;
        }
        for (i, digest) in row.artifacts.iter().enumerate() {
            let elected = {
                let ledger = self.ledger.read().map_err(|_| STALE)?;
                ledger
                    .packages
                    .values()
                    .chain(ledger.parallel.values().filter_map(|p| p.previous.as_ref()))
                    .any(|record| &record.sha256 == digest)
            };
            if elected {
                continue;
            }
            if self.has_ui_references(id, digest) {
                // Another replica may have rejoined with the same digest and
                // a fresh seed identity before this stale replica caught up.
                if seed {
                    continue;
                }
                return Err(PENDING.into());
            }
            let path = self.artifact_dir(digest)?;
            if path.try_exists().map_err(|_| PENDING)? && agipkg::unchanged(&path, digest).is_err()
            {
                self.logs.record(
                    "warn",
                    "uninstall",
                    Some(id),
                    None,
                    "Left an unverified artifact in quarantine",
                    serde_json::json!({}),
                );
                continue;
            }
            self.remove_verified(&path, digest, generation, i + 1)?;
        }
        if !row.artifacts.is_empty() {
            self.collect_unselected(id, None);
        }
        Ok(())
    }

    // A crash partway through recursive deletion leaves a private, generation-
    // specific directory. A retry never confuses it with a new installation.
    fn remove_verified(
        &self,
        path: &Path,
        digest: &str,
        generation: uuid::Uuid,
        index: usize,
    ) -> Result<(), String> {
        let trash = self
            .profile_dir
            .join(format!(".retiring-{generation}-{index}"));
        if path.is_symlink() || trash.is_symlink() {
            return Err(STALE.into());
        }
        if path.try_exists().map_err(|_| PENDING)? {
            agipkg::unchanged(path, digest)?;
            fs::rename(path, &trash).map_err(|_| PENDING)?;
            self.artifact_cache.invalidate_dir(path);
        }
        if trash.try_exists().map_err(|_| PENDING)? {
            fs::remove_dir_all(trash).map_err(|_| PENDING)?;
        }
        Ok(())
    }
}
