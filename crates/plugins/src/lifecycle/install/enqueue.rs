use super::*;

impl PluginManager {
    pub fn enqueue_install(
        self: &Arc<Self>,
        req: PluginInstallRequest,
    ) -> Result<PluginTaskSnapshot, String> {
        self.enqueue_install_at_digest(req, None)
    }

    pub fn enqueue_install_at_digest(
        self: &Arc<Self>,
        req: PluginInstallRequest,
        expected_sha256: Option<String>,
    ) -> Result<PluginTaskSnapshot, String> {
        self.enqueue_install_with_options(req, expected_sha256, UpdateExecutionOptions::default())
    }

    pub(super) fn enqueue_install_with_options(
        self: &Arc<Self>,
        req: PluginInstallRequest,
        expected_sha256: Option<String>,
        options: UpdateExecutionOptions,
    ) -> Result<PluginTaskSnapshot, String> {
        self.tasks
            .enqueue_prepared(self.prepare_install(req, expected_sha256, options)?)
    }

    pub(super) fn prepare_install(
        self: &Arc<Self>,
        req: PluginInstallRequest,
        expected_sha256: Option<String>,
        options: UpdateExecutionOptions,
    ) -> Result<crate::task_queue::PreparedTask, String> {
        self.ensure_writes_allowed()?;
        if self.external_plugins_disabled() {
            return Err("external plugins disabled".into());
        }
        let spec = req.spec.trim().to_string();
        if spec.is_empty() {
            return Err("install spec must not be empty".into());
        }
        let local_id = if spec.starts_with(LOCAL_SPEC_PREFIX) {
            let (id, _) = self
                .market()
                .local_selection(&spec, expected_sha256.as_deref())?;
            Some(id.to_owned())
        } else {
            None
        };
        if local_id.is_some() && options.expected_id.is_some() && local_id != options.expected_id {
            return Err("install plan identity changed".into());
        }
        let local_id = local_id
            .or_else(|| options.expected_id.clone())
            .or_else(|| options.bundle_member.clone());
        let target_label = local_id
            .clone()
            .unwrap_or_else(|| guess_plugin_id_from_spec(&spec));
        let mgr = Arc::clone(self);
        let spec_for_task = spec.clone();

        Ok(crate::task_queue::PreparedTask::new(
            PluginTaskKind::Install,
            target_label,
            spec,
            move |ctx| async move {
                mgr.execute_install_task(
                    ctx,
                    req,
                    &spec_for_task,
                    agipkg::InstallBinding {
                        expected_sha256: expected_sha256.as_deref(),
                        // Enforce identity and downgrade checks even if a local
                        // install races another task for the same plugin.
                        update_id: local_id.as_deref(),
                    },
                    options,
                )
                .await
            },
        ))
    }

    pub fn enqueue_uninstall(
        self: &Arc<Self>,
        plugin_id: &str,
    ) -> Result<PluginTaskSnapshot, String> {
        self.ensure_writes_allowed()?;
        let pid = plugin_id.trim().to_string();
        self.check_component_owner(&pid)?;
        if self.has_instances(&pid) {
            return Err("plugin_manager/row_conflict".into());
        }
        let is_installed = self
            .packages
            .read()
            .ok()
            .is_some_and(|g| g.contains_key(&pid));
        if !is_installed {
            if self
                .native_factories
                .read()
                .ok()
                .is_some_and(|g| g.contains_key(&pid))
            {
                return Err(format!(
                    "plugin '{pid}' is statically packaged in the binary; disable it via toggle instead of deleting disk files"
                ));
            }
            return Err(format!("plugin '{pid}' is not installed"));
        }
        let mgr = Arc::clone(self);
        let pid_clone = pid.clone();
        self.tasks.enqueue(
            PluginTaskKind::Uninstall,
            pid.clone(),
            pid,
            move |ctx| async move { mgr.execute_uninstall_task(ctx, &pid_clone).await },
        )
    }
}
