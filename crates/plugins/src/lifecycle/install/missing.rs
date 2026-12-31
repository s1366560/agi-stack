use super::*;

impl PluginManager {
    pub(crate) fn enqueue_missing_at_digest(
        self: &Arc<Self>,
        req: PluginInstallRequest,
        expected_sha256: Option<String>,
    ) -> Result<PluginTaskSnapshot, String> {
        self.enqueue_missing_with_notifications(req, None, expected_sha256, None)
    }

    pub(crate) fn enqueue_default_remote(
        self: &Arc<Self>,
        req: PluginInstallRequest,
        remote: crate::ResolvedRemotePackage,
        expected_sha256: Option<String>,
    ) -> Result<PluginTaskSnapshot, String> {
        self.enqueue_missing_with_notifications(req, Some(remote), expected_sha256, None)
    }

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
