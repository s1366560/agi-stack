//! Zero-trust local artifact fetch (seed-dir first, else S3), canonical `.agipkg`
//! verification against PostgreSQL `plugin_trusted_publishers`, and local `emptyDir` materialization.

use std::path::{Path, PathBuf};

use agistack_runtime::PluginManifestV2;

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

#[cfg(test)]
#[path = "test_previous.rs"]
mod test_previous;

struct VerifiedStaging {
    dir: PathBuf,
    cleanup: TempDirCleanup,
    manifest: PluginManifestV2,
    trust: PackageTrust,
}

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
        let mut staged = match self.try_reuse_local_verified_package(pkg) {
            Some((state, ledger_rec)) => StagedDesiredPackage {
                state,
                ledger_rec,
                parallel_rel: None,
                pending_swap: None,
            },
            None => self.stage_current_package(pkg, rt).await?,
        };
        // The previous slot can change even if this replica already has the current
        // digest (e.g. after missing an upgrade and its rollback).
        if staged.state.manifest.runtime.parallel {
            let previous = self
                .verified_previous_slot(pkg, &staged.ledger_rec, &staged.state.manifest, rt)
                .await
                // A failed reconcile leaves the old ledger live. Its fast path
                // must never serve stale metadata for a newly rejected directory.
                .inspect_err(|_| self.artifact_cache.invalidate_plugin(&pkg.plugin_id))?;
            staged.parallel_rel = Some(ParallelRelease {
                installation: pkg.installation_id.clone(),
                revision: pkg.parallel_revision.max(0) as u64,
                previous,
                unavailable_optional: serde_json::from_value(pkg.unavailable_optional_json.clone())
                    .unwrap_or_default(),
            });
        }
        Ok(staged)
    }

    async fn stage_current_package(
        &self,
        pkg: &ClusterDesiredPackageRecord,
        rt: &super::ClusterPluginRuntime,
    ) -> Result<StagedDesiredPackage, String> {
        let VerifiedStaging {
            dir: staging_dir,
            cleanup: mut staging_guard,
            manifest,
            trust,
        } = self
            .verify_cluster_archive(
                &pkg.plugin_id,
                &pkg.current_version,
                &pkg.current_archive_sha256,
                &pkg.current_dir_sha256,
                None,
                rt,
            )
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
        let ledger_rec = current_version_record(pkg, trust);
        Ok(StagedDesiredPackage {
            state,
            ledger_rec,
            parallel_rel: None,
            pending_swap,
        })
    }

    /// Only a parallel release signed by the same trusted publisher may serve old
    /// clients. Verify its own bytes instead of copying trust from the current slot.
    async fn verified_previous_slot(
        &self,
        pkg: &ClusterDesiredPackageRecord,
        current: &InstalledVersionRecord,
        selected: &PluginManifestV2,
        rt: &super::ClusterPluginRuntime,
    ) -> Result<Option<InstalledVersionRecord>, String> {
        let (archive, digest, version) = match (
            pkg.previous_archive_sha256.as_deref(),
            pkg.previous_dir_sha256.as_deref(),
            pkg.previous_version.as_deref(),
        ) {
            (None, None, None) => return Ok(None),
            (Some(a), Some(d), Some(v)) => (a, d, v),
            _ => return Err(format!("incomplete previous slot for '{}'", pkg.plugin_id)),
        };
        let artifact = rt
            .backend
            .state
            .get_artifact(archive)
            .await?
            .ok_or_else(|| format!("missing previous artifact for '{}'", pkg.plugin_id))?;
        if artifact.gc_state != ClusterArtifactGcState::Active
            || artifact.plugin_id != pkg.plugin_id
            || artifact.archive_sha256 != archive
            || artifact.dir_sha256 != digest
            || artifact.version != version
        {
            return Err(format!(
                "invalid previous artifact metadata for '{}'",
                pkg.plugin_id
            ));
        }
        let signer = current
            .package_trust
            .as_ref()
            .and_then(|t| t.signer_key_id.as_deref());
        if !artifact.parallel || signer.is_none() || artifact.signer_key_id.as_deref() != signer {
            return Ok(None);
        }

        let dir = self.artifact_dir(digest)?;
        let (manifest, trust) = if dir.try_exists().map_err(|e| e.to_string())? {
            // A retained local directory is reusable only after fresh content and
            // publisher checks. Never fetch an archive solely to repopulate the ledger.
            agipkg::unchanged(&dir, digest)?;
            let (manifest, trust) = self.read_candidate(&dir)?;
            verify_package_entries(&dir, &manifest)?;
            (manifest, trust)
        } else {
            let staged = self
                .verify_cluster_archive(
                    &pkg.plugin_id,
                    version,
                    archive,
                    digest,
                    Some(artifact.storage_generation),
                    rt,
                )
                .await?;
            self.store_artifact(&staged.dir, digest)?;
            (staged.manifest, staged.trust)
        };
        if manifest.id != pkg.plugin_id
            || manifest.version != version
            || !manifest.runtime.parallel
            || !trust.portable
            || !trust.trusted
            || trust.signer_key_id.as_deref() != signer
        {
            return Err(format!(
                "previous plugin identity or trust mismatch for '{}'",
                pkg.plugin_id
            ));
        }
        // Older writers could publish a pair with differing dependencies.
        // Never serve the incompatible predecessor under the current contract.
        // Keep PG's immutable recovery archive, refuse to strand durable pins,
        // and do not waive any other contract, byte or publisher checks.
        if manifest.dependencies != selected.dependencies && self.uses_session_pair(selected)? {
            let mut same_dependencies = manifest.clone();
            same_dependencies
                .dependencies
                .clone_from(&selected.dependencies);
            self.pair_can_share_mount(&same_dependencies, selected)?;
            if self.cluster_artifact_in_use(&manifest, digest).await? {
                return Err("plugin_manager/parallel_slots_busy".into());
            }
            return Ok(None);
        }
        Ok(Some(InstalledVersionRecord {
            plugin_id: pkg.plugin_id.clone(),
            version: version.to_owned(),
            previous_version: None,
            source: pkg.source.clone(),
            installed_at_ms: artifact.created_at_ms,
            updated_at_ms: pkg.updated_at_ms,
            sha256: digest.to_owned(),
            package_trust: Some(trust),
            seed_installation: None,
        }))
    }

    async fn verify_cluster_archive(
        &self,
        plugin_id: &str,
        version: &str,
        archive_sha: &str,
        dir_sha: &str,
        known_generation: Option<i64>,
        rt: &super::ClusterPluginRuntime,
    ) -> Result<VerifiedStaging, String> {
        // Fetch raw archive bytes: check read-only --seed-plugins-dir by archive_sha256 first,
        // else fetch from S3 via PluginArtifactBlobStore::get_verified.
        let bytes =
            if let Some(seed_bytes) = self.try_read_seed_archive_by_sha256(archive_sha).await {
                seed_bytes
            } else if let Some(generation) = known_generation {
                rt.backend
                    .blobs
                    .get_verified(archive_sha, generation)
                    .await?
            } else {
                let artifact = rt
                    .backend
                    .state
                    .get_artifact(archive_sha)
                    .await?
                    .ok_or_else(|| {
                        format!(
                            "missing plugin artifact metadata '{}' for '{}'",
                            archive_sha, plugin_id
                        )
                    })?;
                if artifact.gc_state != ClusterArtifactGcState::Active {
                    return Err(format!(
                        "plugin artifact '{}' for '{}' is not active (state={:?})",
                        archive_sha, plugin_id, artifact.gc_state
                    ));
                }
                rt.backend
                    .blobs
                    .get_verified(archive_sha, artifact.storage_generation)
                    .await?
            };

        // Zero-trust local verification on every consuming replica (never trust S3 or PG blindly).
        if bytes.is_empty() || bytes.len() > MAX_CLUSTER_ARCHIVE_BYTES {
            return Err(format!(
                "invalid plugin archive size ({} bytes) for '{}'",
                bytes.len(),
                plugin_id
            ));
        }
        let actual_archive_sha = agipkg::sha256(&bytes);
        if actual_archive_sha != archive_sha {
            return Err(format!(
                "archive SHA-256 mismatch for '{}': expected {}, got {}",
                plugin_id, archive_sha, actual_archive_sha
            ));
        }

        let staging_dir = self
            .profile_dir
            .join("staging")
            .join(format!("cluster-sync-{}", uuid::Uuid::new_v4().simple()));
        let staging_guard = TempDirCleanup::new(staging_dir.clone());
        let expected_plugin_id = plugin_id.to_owned();
        let expected_version = version.to_owned();
        let expected_dir_sha = dir_sha.to_owned();
        let trusted_for_verify = self.profile_dir.join("trusted_publishers.json");
        let extract_dest = staging_dir.clone();

        let signer = tokio::task::spawn_blocking(move || -> Result<_, String> {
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
            Ok(verified.signer_key_id)
        })
        .await
        .map_err(|e| format!("cluster package verification task failed: {e}"))??;

        // Enforce host contract & runtime validation locally before moving out of staging.
        let (manifest, trust) = self.read_candidate(&staging_dir)?;
        if !trust.portable || !trust.trusted || trust.signer_key_id != signer {
            return Err(format!(
                "zero-trust policy rejected '{}' (Cloud requires trusted signed .agipkg)",
                plugin_id
            ));
        }
        self.validate_package_runtime(&staging_dir, &manifest)
            .await?;
        Ok(VerifiedStaging {
            dir: staging_dir,
            cleanup: staging_guard,
            manifest,
            trust,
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
    ) -> Option<(InstalledPackageState, InstalledVersionRecord)> {
        let mut existing_pkg = self.packages.read().ok()?.get(&pkg.plugin_id)?.clone();
        if self
            .ledger
            .read()
            .ok()?
            .packages
            .get(&pkg.plugin_id)?
            .sha256
            != pkg.current_dir_sha256
            || existing_pkg.manifest.version != pkg.current_version
        {
            return None;
        }
        // Re-check disk hash and current trusted_publishers.json!
        agipkg::unchanged(&existing_pkg.dir, &pkg.current_dir_sha256).ok()?;
        let (manifest, trust) = self.read_candidate(&existing_pkg.dir).ok()?;
        if manifest != existing_pkg.manifest
            || !trust.portable
            || !trust.trusted
            || trust.signer_key_id.is_none()
        {
            return None;
        }
        existing_pkg.source.clone_from(&pkg.source);
        Some((existing_pkg, current_version_record(pkg, trust)))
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

// The UI uses these timestamps for single-version pins. A replica reusing
// verified bytes must project the same installation as a cold replica.
fn current_version_record(
    pkg: &ClusterDesiredPackageRecord,
    trust: PackageTrust,
) -> InstalledVersionRecord {
    InstalledVersionRecord {
        plugin_id: pkg.plugin_id.clone(),
        version: pkg.current_version.clone(),
        previous_version: pkg.previous_version.clone(),
        source: pkg.source.clone(),
        installed_at_ms: pkg.updated_at_ms,
        updated_at_ms: pkg.updated_at_ms,
        sha256: pkg.current_dir_sha256.clone(),
        package_trust: Some(trust),
        seed_installation: None,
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
