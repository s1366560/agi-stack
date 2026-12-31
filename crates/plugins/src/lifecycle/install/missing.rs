use super::*;

impl PluginManager {
    pub(super) fn bootstrap_seed(
        &self,
        bootstrap: bool,
        plugin_id: &str,
        trust: &agipkg::PackageTrust,
        sha256: &str,
    ) -> Result<Option<crate::log_store::SeedInstallation>, String> {
        if !bootstrap || self.profile_name != "cloud" {
            return Ok(None);
        }
        let Some(backend) = self.ui_leases.backend()? else {
            return Ok(None);
        };
        if !trust.portable || !trust.trusted || trust.signer_key_id.is_none() {
            return Err("shared bootstrap requires a trusted signed package".into());
        }
        let id = backend.claim_seed_installation(plugin_id, sha256)?;
        Ok(Some(crate::log_store::SeedInstallation { id, revision: 0 }))
    }

    /// Explicit startup archives and default packages are Cloud bootstrap
    /// inputs. Runtime market-pack installs are also install-only but must not
    /// inherit the bootstrap installation's lease authority.
    pub(crate) fn enqueue_bootstrap_package(
        self: &Arc<Self>,
        req: PluginInstallRequest,
        pinned_remote: Option<crate::ResolvedRemotePackage>,
        expected_sha256: Option<String>,
    ) -> Result<PluginTaskSnapshot, String> {
        self.enqueue_install_with_options(
            req,
            expected_sha256,
            UpdateExecutionOptions {
                only_missing: true,
                bootstrap: true,
                pinned_remote,
                ..Default::default()
            },
        )
    }

    pub(crate) fn enqueue_missing_with_notifications(
        self: &Arc<Self>,
        req: PluginInstallRequest,
        pinned_remote: Option<crate::ResolvedRemotePackage>,
        bundle_member: Option<String>,
        expected_sha256: Option<String>,
        allow_notifications: Option<bool>,
    ) -> Result<PluginTaskSnapshot, String> {
        self.enqueue_install_with_options(
            req,
            expected_sha256,
            UpdateExecutionOptions {
                only_missing: true,
                allow_notifications,
                pinned_remote,
                bundle_member,
                ..Default::default()
            },
        )
    }
}
