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

    #[cfg(test)]
    pub(crate) fn enqueue_missing_with_notifications(
        self: &Arc<Self>,
        req: PluginInstallRequest,
        pinned_remote: Option<crate::ResolvedRemotePackage>,
        expected_sha256: Option<String>,
        allow_notifications: Option<bool>,
    ) -> Result<PluginTaskSnapshot, String> {
        self.tasks
            .enqueue_prepared(self.prepare_missing_with_notifications(
                req,
                pinned_remote,
                expected_sha256,
                allow_notifications,
                None,
            )?)
    }

    pub(crate) fn prepare_missing_with_notifications(
        self: &Arc<Self>,
        req: PluginInstallRequest,
        pinned_remote: Option<crate::ResolvedRemotePackage>,
        expected_sha256: Option<String>,
        allow_notifications: Option<bool>,
        expected_id: Option<String>,
    ) -> Result<crate::task_queue::PreparedTask, String> {
        self.prepare_install(
            req,
            expected_sha256,
            UpdateExecutionOptions {
                only_missing: true,
                expected_id,
                allow_notifications,
                pinned_remote,
                ..Default::default()
            },
        )
    }
}
