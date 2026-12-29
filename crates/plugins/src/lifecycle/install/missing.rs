use super::*;

impl PluginManager {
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
                ..Default::default()
            },
        )
    }
}
