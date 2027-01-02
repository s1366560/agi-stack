//! Release retirement runs after publication. The persisted generation fences
//! retries, including a delayed confirmation for an earlier installation.

use std::fs;

use crate::{
    agipkg::{self, PackageTrust},
    diagnostics::compute_dir_sha256,
    fiber_bridge::InstalledPackageState,
    log_store::{RetiredInstallation, RetirementPhase},
    InstalledVersionsLedger, PluginManager,
};

const PENDING: &str = "plugin_manager/cleanup_pending";
const STALE: &str = "plugin_manager/retirement_conflict";
const SHARED: &str = "plugin_manager/shared_storage_retirement_requires_coordination";

pub struct PluginRetirementView {
    pub plugin_id: String,
    pub version: String,
    pub generation: Option<String>,
    pub state: &'static str,
    pub counts: Option<(u64, u64)>,
}

mod files;

impl PluginManager {
    // Local hosts hold an exclusive data-directory lock across profiles.
    // Their vault and KV namespaces are keyed by tenant and plugin, not profile.
    fn check_siblings(&self, id: &str, deleting: bool) -> Result<(), String> {
        let profiles = self.profile_dir.parent().ok_or(SHARED)?;
        for entry in fs::read_dir(profiles).map_err(|_| SHARED)? {
            let entry = entry.map_err(|_| SHARED)?;
            let dir = entry.path();
            if dir == self.profile_dir {
                continue;
            }
            let kind = entry.file_type().map_err(|_| SHARED)?;
            if kind.is_symlink() {
                return Err(SHARED.into());
            }
            if !kind.is_dir() {
                continue;
            }
            let ledger = InstalledVersionsLedger::try_load(&dir.join("installed-versions.json"))
                .map_err(|_| SHARED)?;
            if ledger.retired.contains_key(id)
                || (deleting
                    && (ledger.packages.contains_key(id)
                        || dir
                            .join("installed")
                            .join(id)
                            .try_exists()
                            .map_err(|_| SHARED)?))
            {
                return Err(SHARED.into());
            }
        }
        Ok(())
    }

    pub(super) fn check_local_retirement(&self, id: &str) -> Result<(), String> {
        if !agistack_runtime::is_valid_plugin_id(id) {
            return Err(STALE.into());
        }
        if self
            .kernel
            .storage_port()
            .map_err(|_| SHARED)?
            .requires_cluster_retirement()
            || self
                .kernel
                .secret_port()
                .is_some_and(|s| s.requires_cluster_retirement())
        {
            return Err(SHARED.into());
        }
        self.check_siblings(id, true)
    }

    pub(crate) fn check_retained_owner(
        &self,
        manifest: &agistack_runtime::PluginManifestV2,
        trust: &PackageTrust,
        digest: &str,
    ) -> Result<(), String> {
        let id = &manifest.id;
        self.check_siblings(id, false)?;
        let ledger = self.ledger.read().map_err(|_| STALE)?;
        let Some(row) = ledger.retired.get(id) else {
            return Ok(());
        };
        if row.phase != RetirementPhase::Retained {
            return Err(PENDING.into());
        }
        // Unsigned local packages have no publisher proof. Only identical
        // bytes may reclaim their data until an administrator deletes it.
        let owns_data = match &row.signer_key_id {
            Some(key) => trust.trusted && trust.signer_key_id.as_ref() == Some(key),
            None => digest == row.dir_sha256,
        };
        if !owns_data {
            return Err("plugin_manager/retained_data_owner_mismatch".into());
        }
        let readable = manifest
            .delivery
            .as_ref()
            .map_or(row.data_write == 1, |spec| spec.reads(row.data_write));
        if !readable {
            return Err("plugin_manager/retained_data_incompatible".into());
        }
        Ok(())
    }

    pub(crate) fn check_unclaimed_namespace(&self, id: &str) -> Result<(), String> {
        if self
            .ledger
            .read()
            .map_err(|_| STALE)?
            .retired
            .contains_key(id)
        {
            return Err("plugin_manager/retained_data_owner_mismatch".into());
        }
        self.check_siblings(id, false)
    }

    pub(super) fn stage_retirement(
        &self,
        next: &mut InstalledVersionsLedger,
        package: &InstalledPackageState,
    ) -> Result<String, String> {
        let id = &package.manifest.id;
        let installed = next.packages.remove(id);
        let digest = match &installed {
            Some(record) => record.sha256.clone(),
            None => compute_dir_sha256(&package.dir)?,
        };
        let signer_key_id = installed
            .and_then(|r| r.package_trust)
            .and_then(|t| t.signer_key_id);
        let mut artifacts = Vec::new();
        let path = self.installed_dir.join(id);
        let installed_dir_digest = if let Some(release) = next.parallel.remove(id) {
            artifacts.push(digest.clone());
            if let Some(previous) = release.previous {
                artifacts.push(previous.sha256);
            }
            // Legacy migration can leave an old serial copy behind.
            if path.try_exists().map_err(|_| STALE)? {
                if crate::load_package_manifest(&path)?.id != *id {
                    return Err(STALE.into());
                }
                Some(compute_dir_sha256(&path)?)
            } else {
                None
            }
        } else {
            if package.dir != path {
                return Err(STALE.into());
            }
            Some(digest.clone())
        };
        let generation = uuid::Uuid::new_v4().to_string();
        next.retired.insert(
            id.clone(),
            RetiredInstallation {
                generation: generation.clone(),
                version: package.manifest.version.clone(),
                signer_key_id,
                dir_sha256: digest,
                data_write: package
                    .manifest
                    .delivery
                    .as_ref()
                    .map_or(1, |spec| spec.data_write),
                requires_vault: self.kernel.secret_port().is_some()
                    || self
                        .kernel
                        .storage_port()
                        .map_err(|_| STALE)?
                        .requires_persistent_vault(),
                phase: RetirementPhase::CleanupPending,
                installed_dir_digest,
                artifacts,
            },
        );
        Ok(generation)
    }

    pub async fn plugin_retirements(&self) -> Result<Vec<PluginRetirementView>, String> {
        if let Some(backend) = self.cluster_backend() {
            return backend.state.list_retired_data().await;
        }
        let _serial = self.lock_release_read().await?;
        let ledger = self.ledger.read().map_err(|_| STALE)?.clone();
        let mut rows = Vec::new();
        for (id, retired) in ledger.retired {
            let counts =
                if retired.phase == RetirementPhase::Retained && self.ensure_retired(&id).is_ok() {
                    self.kernel
                        .storage_port()
                        .map_err(|_| STALE)?
                        .plugin_data_counts(&id)
                        .await
                        .ok()
                } else {
                    None
                };
            rows.push(PluginRetirementView {
                plugin_id: id,
                version: retired.version,
                generation: Some(retired.generation),
                counts,
                state: match retired.phase {
                    RetirementPhase::CleanupPending => "cleanup_pending",
                    RetirementPhase::Retained => "retained",
                    RetirementPhase::DeletionPending => "deletion_pending",
                },
            });
        }
        // Never execute a missing, revoked or invalid guest to inspect it.
        let installed = self.packages.read().map_err(|_| STALE)?;
        for (id, record) in ledger.packages {
            if !installed.contains_key(&id) {
                rows.push(PluginRetirementView {
                    plugin_id: id,
                    version: record.version,
                    generation: None,
                    state: "quarantined",
                    counts: None,
                });
            }
        }
        Ok(rows)
    }

    fn ensure_retired(&self, id: &str) -> Result<(), String> {
        self.check_local_retirement(id)?;
        if self
            .ledger
            .read()
            .map_err(|_| STALE)?
            .packages
            .contains_key(id)
            || self.packages.read().map_err(|_| STALE)?.contains_key(id)
            || self.has_instances(id)
            || self.runtime().plugin_registry().is_active(id)
            || self.kernel.has_retired_executions(id)
        {
            return Err(PENDING.into());
        }
        Ok(())
    }

    fn retirement(&self, id: &str, generation: &str) -> Result<RetiredInstallation, String> {
        self.ledger
            .read()
            .map_err(|_| STALE)?
            .retired
            .get(id)
            .filter(|row| row.generation == generation)
            .cloned()
            .ok_or_else(|| STALE.into())
    }

    fn set_phase(&self, id: &str, phase: Option<RetirementPhase>) -> Result<(), String> {
        let tx = self.begin_patch(None)?;
        let mut publication = self.lock_install_publication()?;
        let mut next = publication.ledger.clone();
        if let Some(phase) = phase {
            next.retired.get_mut(id).ok_or(STALE)?.phase = phase;
        } else {
            next.retired.remove(id);
        }
        publication.publish(tx, next)
    }

    pub async fn delete_retained_data(
        &self,
        id: &str,
        generation: &str,
        tenants: u64,
        keys: u64,
    ) -> Result<(), String> {
        self.ensure_writes_allowed()?;
        if let Some(backend) = self.cluster_backend() {
            return backend
                .state
                .delete_retired_data(id, generation, tenants, keys)
                .await?
                .then_some(())
                .ok_or_else(|| STALE.into());
        }
        let _serial = self.lock_profile().await?;
        let row = self.retirement(id, generation)?;
        self.ensure_retired(id)?;
        if row.phase != RetirementPhase::Retained
            || self
                .kernel
                .storage_port()
                .map_err(|_| STALE)?
                .plugin_data_counts(id)
                .await
                .map_err(|_| STALE)?
                != (tenants, keys)
        {
            return Err(STALE.into());
        }
        // Persist the explicit decision before the first irreversible KV write.
        self.set_phase(id, Some(RetirementPhase::DeletionPending))?;
        self.cleanup_locked(id, generation).await
    }

    pub async fn retry_retirement(&self, id: &str, generation: &str) -> Result<(), String> {
        self.ensure_writes_allowed()?;
        if self.is_cluster_mode() {
            // Shared retirement has no non-transactional cleanup phase.
            return Err(STALE.into());
        }
        let _serial = self.lock_profile().await?;
        self.cleanup_locked(id, generation).await
    }

    pub(crate) async fn resume_retirements_locked(&self) {
        let pending: Vec<_> = match self.ledger.read() {
            Ok(ledger) => ledger
                .retired
                .iter()
                .filter(|(_, row)| row.phase != RetirementPhase::Retained)
                .map(|(id, row)| (id.clone(), row.generation.clone()))
                .collect(),
            Err(_) => return,
        };
        for (id, generation) in pending {
            if self.cleanup_locked(&id, &generation).await.is_err() {
                self.logs.record(
                    "warn",
                    "uninstall",
                    Some(&id),
                    None,
                    PENDING,
                    serde_json::json!({}),
                );
            }
        }
    }

    async fn cleanup_locked(&self, id: &str, generation: &str) -> Result<(), String> {
        let row = self.retirement(id, generation)?;
        self.ensure_retired(id)?;
        match row.phase {
            RetirementPhase::Retained => Ok(()),
            RetirementPhase::DeletionPending => {
                let storage = self.kernel.storage_port().map_err(|_| PENDING)?;
                storage.purge_plugin(id).await.map_err(|_| PENDING)?;
                if storage.plugin_data_counts(id).await.map_err(|_| PENDING)? != (0, 0) {
                    return Err(PENDING.into());
                }
                self.set_phase(id, None).map_err(|_| PENDING.to_string())?;
                self.logs.record(
                    "info",
                    "uninstall",
                    Some(id),
                    None,
                    "Deleted retained plugin KV data",
                    serde_json::json!({}),
                );
                Ok(())
            }
            RetirementPhase::CleanupPending => {
                self.kernel.permissions().revoke_plugin_grants(id);
                if row.requires_vault {
                    self.kernel
                        .secret_port()
                        .ok_or(PENDING)?
                        .purge_plugin(id)
                        .await
                        .map_err(|_| PENDING)?;
                }
                if let Some(desktop) = self.kernel.desktop_port() {
                    desktop.revoke_plugin(id).await.map_err(|_| PENDING)?;
                }
                self.revoke_exemption(id).map_err(|_| PENDING)?;
                self.cleanup_files(id, &row, false).map_err(|_| PENDING)?;
                self.set_phase(id, Some(RetirementPhase::Retained))
                    .map_err(|_| PENDING.into())
            }
        }
    }
}
