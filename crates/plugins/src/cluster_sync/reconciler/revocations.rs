//! Revoke disabled and untrusted rows before attempting any replacement.
use super::*;

impl PluginManager {
    /// Prioritizes local deactivation, execution revocation, and UI lease revocation before any
    /// network or S3 download so publisher revocation, removed multi-instance rows, and disabled
    /// native/instance rows never stall on S3 outages.
    pub(super) async fn enforce_security_first_revocations(
        &self,
        snap: &ClusterDesiredSnapshot,
        next_patch: &ProfilePatchFile,
    ) -> Result<(), String> {
        let trusted_keys: BTreeSet<String> = snap
            .trusted_publishers
            .iter()
            .map(|p| p.key_id.clone())
            .collect();
        let desired_pkgs: BTreeSet<&str> =
            snap.packages.iter().map(|p| p.plugin_id.as_str()).collect();
        let desired_rows: BTreeMap<&str, &crate::cluster_backend::ClusterDesiredRowRecord> =
            snap.rows.iter().map(|r| (r.row_id.as_str(), r)).collect();
        let native_ids: BTreeSet<String> = self
            .native_factories
            .read()
            .ok()
            .map(|f| f.keys().cloned().collect())
            .unwrap_or_default();
        let external_disabled = self.external_plugins_disabled();

        let mounted_pkg_signers: BTreeMap<String, Option<String>> = {
            let ledger = self.ledger.read().ok();
            self.packages
                .read()
                .ok()
                .map(|pkgs| {
                    pkgs.keys()
                        .map(|pid| {
                            let signer = ledger
                                .as_ref()
                                .and_then(|l| l.packages.get(pid))
                                .and_then(|r| r.package_trust.as_ref())
                                .and_then(|t| t.signer_key_id.clone());
                            (pid.clone(), signer)
                        })
                        .collect()
                })
                .unwrap_or_default()
        };

        let mut revoked_any = false;
        let mut narrowed = Vec::new();
        let active_fibers: Vec<String> = self
            .kernel
            .context()
            .plugin_registry()
            .active_component_ids();

        for fid in active_fibers {
            let backing_pkg = self
                .instance_package(&fid)
                .or_else(|| desired_rows.get(fid.as_str()).map(|r| r.plugin_id.clone()))
                .unwrap_or_else(|| fid.clone());
            let is_native = native_ids.contains(&backing_pkg)
                && !mounted_pkg_signers.contains_key(&backing_pkg);
            let pkg_removed = !is_native && !desired_pkgs.contains(backing_pkg.as_str());
            let pkg_untrusted = !is_native
                && mounted_pkg_signers
                    .get(&backing_pkg)
                    .and_then(|s| s.as_deref())
                    .is_none_or(|kid| !trusted_keys.contains(kid));
            let pkg_safe_mode_blocked = !is_native && external_disabled;
            let row_entry = desired_rows.get(fid.as_str());
            let row_disabled = row_entry.is_some_and(|r| !r.enabled);
            let multi_instance_removed = fid != backing_pkg && row_entry.is_none();

            let revoked = pkg_removed
                || pkg_untrusted
                || pkg_safe_mode_blocked
                || row_disabled
                || multi_instance_removed;
            if revoked {
                self.revoke_cluster_row(fid).await;
                revoked_any = true;
            } else if self.cluster_grants_narrowed(next_patch, &fid) {
                let signer = mounted_pkg_signers.get(&fid).cloned().flatten();
                narrowed.push((fid, signer));
            }
        }

        for (pid, signer_opt) in mounted_pkg_signers {
            let removed = !desired_pkgs.contains(pid.as_str());
            let untrusted_signer = match signer_opt.as_deref() {
                Some(kid) => !trusted_keys.contains(kid),
                None => true,
            };
            if removed || untrusted_signer || external_disabled {
                if self.runtime().plugin_registry().is_active(&pid) {
                    let _ = self.kernel.unload_plugin(&pid, false).await;
                }
                self.kernel.events().revoke_executions(&pid);
                let _ = self.revoke_ui_leases(&pid);
                self.kernel.permissions().revoke_plugin_grants(&pid);
                if let Ok(mut pkgs) = self.packages.write() {
                    pkgs.remove(&pid);
                }
                self.artifact_cache.invalidate_plugin(&pid);
                revoked_any = true;
            }
        }
        // A missing artifact read cannot establish why a release dropped a grant.
        // Finish all independent revocations and retry the undecided replacement
        // without changing the live generation or publishing a partial snapshot.
        let mut result = Ok(());
        for (fid, signer) in narrowed {
            match self
                .pending_drained_replacement(snap, next_patch, &fid, signer.as_deref())
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    self.revoke_cluster_row(fid).await;
                    revoked_any = true;
                }
                Err(err) => result = Err(err),
            }
        }
        if revoked_any {
            self.kernel.notify_ui_changed().await;
        }
        result
    }

    async fn revoke_cluster_row(&self, fid: String) {
        let retired = self
            .kernel
            .unload_plugin(&fid, true)
            .await
            .unwrap_or_else(|_| vec![fid]);
        for id in retired {
            self.kernel.events().revoke_executions(&id);
            let _ = self.revoke_ui_leases(&id);
            self.kernel.permissions().revoke_plugin_grants(&id);
        }
    }
}
