//! Zero-trust local artifact fetch (seed-dir first, else S3), canonical `.agipkg`
//! verification against PostgreSQL `plugin_trusted_publishers`, and local `emptyDir` materialization.

use std::path::Path;

use crate::agipkg::{self, PackageTrust};
use crate::cluster_backend::{
    ClusterArtifactGcState, ClusterDesiredPackageRecord, MAX_CLUSTER_ARCHIVE_BYTES,
};
use crate::diagnostics::{compute_dir_sha256, copy_dir_safe};
use crate::fiber_bridge::InstalledPackageState;
use crate::lifecycle::install::TempDirCleanup;
use crate::log_store::{InstalledVersionRecord, ParallelRelease};
use crate::manager::PluginManager;
use crate::manifest::verify_package_entries;
use crate::market::read_package_readme;

pub(super) struct PendingNonParallelSwap {
    plugin_id: String,
    staging_dir: std::path::PathBuf,
    target_dir: std::path::PathBuf,
    staging_guard: TempDirCleanup,
}

pub(super) struct StagedDesiredPackage {
    pub(super) state: InstalledPackageState,
    pub(super) ledger_rec: InstalledVersionRecord,
    pub(super) parallel_rel: Option<ParallelRelease>,
    pub(super) pending_swap: Option<PendingNonParallelSwap>,
}

impl PluginManager {
    /// Fetch (seed-dir first, else untrusted S3), locally re-verify SHA-256, canonical `.agipkg`,
    /// `SIGNATURE.ed25519` against PG `plugin_trusted_publishers`, `dir_sha256`, and Cloud
    /// `accept_risk = false`. Parallel packages store into content-addressed `artifacts/`;
    /// non-parallel packages stay staged until all snapshot packages verify and the profile lock
    /// is held, then swap via [`Self::commit_non_parallel_swap`].
    pub(super) async fn ensure_verified_desired_package(
        &self,
        pkg: &ClusterDesiredPackageRecord,
        rt: &super::ClusterPluginRuntime,
    ) -> Result<StagedDesiredPackage, String> {
        let trusted_path = self.profile_dir.join("trusted_publishers.json");

        // Fast path: already verified locally at identical dir_sha256 and still trusted.
        if let Some((state, ledger_rec, parallel_rel)) = self.try_reuse_local_verified_package(pkg)
        {
            return Ok(StagedDesiredPackage {
                state,
                ledger_rec,
                parallel_rel,
                pending_swap: None,
            });
        }

        // Fetch raw archive bytes: check read-only --seed-plugins-dir by archive_sha256 first,
        // else fetch from S3 via PluginArtifactBlobStore::get_verified.
        let bytes = if let Some(seed_bytes) = self
            .try_read_seed_archive_by_sha256(&pkg.current_archive_sha256)
            .await
        {
            seed_bytes
        } else {
            let artifact = rt
                .backend
                .state
                .get_artifact(&pkg.current_archive_sha256)
                .await?
                .ok_or_else(|| {
                    format!(
                        "missing plugin artifact metadata '{}' for '{}'",
                        pkg.current_archive_sha256, pkg.plugin_id
                    )
                })?;
            if artifact.gc_state != ClusterArtifactGcState::Active {
                return Err(format!(
                    "plugin artifact '{}' for '{}' is not active (state={:?})",
                    pkg.current_archive_sha256, pkg.plugin_id, artifact.gc_state
                ));
            }
            rt.backend
                .blobs
                .get_verified(&pkg.current_archive_sha256, artifact.storage_generation)
                .await?
        };

        // Zero-trust local verification on every consuming replica (never trust S3 or PG blindly).
        if bytes.is_empty() || bytes.len() > MAX_CLUSTER_ARCHIVE_BYTES {
            return Err(format!(
                "invalid plugin archive size ({} bytes) for '{}'",
                bytes.len(),
                pkg.plugin_id
            ));
        }
        let actual_archive_sha = agipkg::sha256(&bytes);
        if actual_archive_sha != pkg.current_archive_sha256 {
            return Err(format!(
                "archive SHA-256 mismatch for '{}': expected {}, got {}",
                pkg.plugin_id, pkg.current_archive_sha256, actual_archive_sha
            ));
        }

        let staging_dir = self
            .profile_dir
            .join("staging")
            .join(format!("cluster-sync-{}", uuid::Uuid::new_v4().simple()));
        let mut staging_guard = TempDirCleanup::new(staging_dir.clone());
        let expected_plugin_id = pkg.plugin_id.clone();
        let expected_version = pkg.current_version.clone();
        let expected_dir_sha = pkg.current_dir_sha256.clone();
        let trusted_for_verify = trusted_path.clone();
        let extract_dest = staging_dir.clone();

        let verified =
            tokio::task::spawn_blocking(move || -> Result<agipkg::VerifiedPackage, String> {
                let verified = agipkg::verify(&bytes, Some(&trusted_for_verify))?;
                if verified.signer_key_id.is_none() || !verified.trusted {
                    return Err(format!(
                        "untrusted or unsigned plugin archive rejected in Cloud mode for '{}'",
                        expected_plugin_id
                    ));
                }
                if verified.manifest.id != expected_plugin_id
                    || verified.manifest.version != expected_version
                {
                    return Err(format!(
                        "plugin manifest identity/version mismatch: expected {}@{}, got {}@{}",
                        expected_plugin_id,
                        expected_version,
                        verified.manifest.id,
                        verified.manifest.version
                    ));
                }
                agipkg::extract(&bytes, &extract_dest, true)?;
                let dir_sha = compute_dir_sha256(&extract_dest)?;
                if dir_sha != expected_dir_sha {
                    return Err(format!(
                        "extracted dir_sha256 mismatch for '{}': expected {}, got {}",
                        expected_plugin_id, expected_dir_sha, dir_sha
                    ));
                }
                verify_package_entries(&extract_dest, &verified.manifest)?;
                Ok(verified)
            })
            .await
            .map_err(|e| format!("cluster package verification task failed: {e}"))??;

        // Enforce host contract & runtime validation locally before moving out of staging.
        let (manifest, trust) = self.read_candidate(&staging_dir)?;
        if !trust.portable || !trust.trusted || trust.signer_key_id.is_none() {
            return Err(format!(
                "zero-trust policy rejected '{}' (Cloud requires trusted signed .agipkg)",
                pkg.plugin_id
            ));
        }
        self.validate_package_runtime(&staging_dir, &manifest)
            .await?;
        let package_binding = Some(trust.binding(&staging_dir)?);

        let (final_dir, client_assets, readme, pending_swap) = if manifest.runtime.parallel {
            self.store_artifact(&staging_dir, &pkg.current_dir_sha256)?;
            let dir = self.artifact_dir(&pkg.current_dir_sha256)?;
            staging_guard.cleanup_now();
            self.artifact_cache.invalidate_plugin(&pkg.plugin_id);
            let assets = self.parallel_client_index(&dir, &manifest, &pkg.current_dir_sha256)?;
            let readme = read_package_readme(&dir);
            (dir, assets, readme, None)
        } else {
            let target_dir = self.installed_dir.join(&pkg.plugin_id);
            let assets = crate::ui::ClientAssetIndex::build(&staging_dir, &manifest)?;
            let readme = read_package_readme(&staging_dir);
            let swap = PendingNonParallelSwap {
                plugin_id: pkg.plugin_id.clone(),
                staging_dir,
                target_dir: target_dir.clone(),
                staging_guard,
            };
            (target_dir, assets, readme, Some(swap))
        };

        let state = InstalledPackageState {
            package_binding,
            client_assets,
            dir: final_dir,
            manifest: manifest.clone(),
            source: pkg.source.clone(),
            readme,
        };
        let ledger_rec = InstalledVersionRecord {
            plugin_id: pkg.plugin_id.clone(),
            version: pkg.current_version.clone(),
            previous_version: pkg.previous_version.clone(),
            source: pkg.source.clone(),
            installed_at_ms: pkg.updated_at_ms,
            updated_at_ms: pkg.updated_at_ms,
            sha256: pkg.current_dir_sha256.clone(),
            package_trust: Some(PackageTrust {
                portable: true,
                signer_key_id: verified.signer_key_id,
                trusted: true,
                risk_accepted: false,
                curated: false,
            }),
            seed_installation: None,
        };
        let parallel_rel = if manifest.runtime.parallel {
            let unavailable_optional: Vec<String> =
                serde_json::from_value(pkg.unavailable_optional_json.clone()).unwrap_or_default();
            let previous = match (
                pkg.previous_dir_sha256.as_ref(),
                pkg.previous_version.as_ref(),
            ) {
                (Some(prev_dir), Some(prev_ver)) => Some(InstalledVersionRecord {
                    plugin_id: pkg.plugin_id.clone(),
                    version: prev_ver.clone(),
                    previous_version: None,
                    source: pkg.source.clone(),
                    installed_at_ms: pkg.updated_at_ms,
                    updated_at_ms: pkg.updated_at_ms,
                    sha256: prev_dir.clone(),
                    package_trust: ledger_rec.package_trust.clone(),
                    seed_installation: None,
                }),
                _ => None,
            };
            Some(ParallelRelease {
                installation: pkg.installation_id.clone(),
                revision: pkg.parallel_revision.max(0) as u64,
                previous,
                unavailable_optional,
            })
        } else {
            None
        };
        Ok(StagedDesiredPackage {
            state,
            ledger_rec,
            parallel_rel,
            pending_swap,
        })
    }

    /// Commit a staged non-parallel package into `self.installed_dir/<plugin_id>` while the
    /// profile lock is held and after every desired package in the snapshot has verified.
    pub(super) fn commit_non_parallel_swap(
        &self,
        mut swap: PendingNonParallelSwap,
    ) -> Result<(), String> {
        let backup_dir = self
            .profile_dir
            .join("staging")
            .join(format!("sync-old-{}", uuid::Uuid::new_v4().simple()));
        let had_prev = swap.target_dir.exists();
        if had_prev {
            std::fs::rename(&swap.target_dir, &backup_dir)
                .map_err(|e| format!("stage previous installed dir: {e}"))?;
        }
        if let Err(err) = copy_dir_safe(&swap.staging_dir, &swap.target_dir) {
            let _ = std::fs::remove_dir_all(&swap.target_dir);
            if had_prev {
                let _ = std::fs::rename(&backup_dir, &swap.target_dir);
            }
            return Err(err);
        }
        if had_prev {
            let _ = std::fs::remove_dir_all(&backup_dir);
        }
        swap.staging_guard.cleanup_now();
        self.artifact_cache.invalidate_plugin(&swap.plugin_id);
        Ok(())
    }

    fn try_reuse_local_verified_package(
        &self,
        pkg: &ClusterDesiredPackageRecord,
    ) -> Option<(
        InstalledPackageState,
        InstalledVersionRecord,
        Option<ParallelRelease>,
    )> {
        let existing_pkg = self.packages.read().ok()?.get(&pkg.plugin_id)?.clone();
        let existing_rec = self
            .ledger
            .read()
            .ok()?
            .packages
            .get(&pkg.plugin_id)?
            .clone();
        if existing_rec.sha256 != pkg.current_dir_sha256
            || existing_pkg.manifest.version != pkg.current_version
        {
            return None;
        }
        // Re-check disk hash and current trusted_publishers.json!
        agipkg::unchanged(&existing_pkg.dir, &pkg.current_dir_sha256).ok()?;
        let (_, trust) = self.read_candidate(&existing_pkg.dir).ok()?;
        if !trust.portable || !trust.trusted || trust.signer_key_id.is_none() {
            return None;
        }
        let existing_parallel = self
            .ledger
            .read()
            .ok()?
            .parallel
            .get(&pkg.plugin_id)
            .cloned();
        let parallel_rel = if existing_pkg.manifest.runtime.parallel {
            let unavailable_optional: Vec<String> =
                serde_json::from_value(pkg.unavailable_optional_json.clone()).unwrap_or_default();
            let prev = existing_parallel.and_then(|p| p.previous);
            Some(ParallelRelease {
                installation: pkg.installation_id.clone(),
                revision: pkg.parallel_revision.max(0) as u64,
                previous: prev,
                unavailable_optional,
            })
        } else {
            None
        };
        Some((existing_pkg, existing_rec, parallel_rel))
    }

    async fn try_read_seed_archive_by_sha256(
        &self,
        expected_archive_sha256: &str,
    ) -> Option<Vec<u8>> {
        let seed_dir = self.seed_plugins_dir.read().ok()?.clone()?;
        let expected = expected_archive_sha256.to_string();
        tokio::task::spawn_blocking(move || find_seed_archive_by_sha256(&seed_dir, &expected))
            .await
            .ok()?
    }
}

pub(crate) fn find_seed_archive_by_sha256(
    seed_dir: &Path,
    expected_archive_sha256: &str,
) -> Option<Vec<u8>> {
    let entries = std::fs::read_dir(seed_dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.to_ascii_lowercase().ends_with(".agipkg") {
            continue;
        }
        let Ok(bytes) = agipkg::read_archive(&path) else {
            continue;
        };
        if agipkg::sha256(&bytes) == expected_archive_sha256 {
            return Some(bytes);
        }
    }
    None
}
