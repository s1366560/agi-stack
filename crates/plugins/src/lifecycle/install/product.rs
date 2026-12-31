//! First installation of several features in one signed product. All sources
//! are pinned by the original inspection. Publish one lifecycle branch, one
//! profile revision and one ledger rename. Never roll back by uninstalling
//! a feature, which would purge the user's pre-existing data.
use super::*;
use crate::log_store::ParallelRelease;
use agistack_runtime::{permission_matches, plugin_owner};

pub(crate) struct Feature {
    pub spec: String,
    pub id: String,
    pub digest: String,
}

struct Prepared {
    package: InstalledPackageState,
    record: InstalledVersionRecord,
    grants: Vec<String>,
}

impl PluginManager {
    pub(crate) fn enqueue_product(
        self: &Arc<Self>,
        features: Vec<Feature>,
    ) -> Result<PluginTaskSnapshot, String> {
        self.ensure_writes_allowed()?;
        if self.external_plugins_disabled() {
            return Err("external plugins disabled".into());
        }
        let owner = plugin_owner(&features.first().ok_or("empty product")?.id).to_owned();
        if features
            .iter()
            .any(|feature| plugin_owner(&feature.id) != owner)
        {
            return Err("mixed product identities".into());
        }
        if owner == agipkg::automations::ID {
            return Err("use a single signed automation release".into());
        }
        let manager = Arc::clone(self);
        let members = features
            .iter()
            .map(|feature| (feature.id.clone(), format!("install:{owner}")))
            .collect();
        let task = crate::task_queue::PreparedTask::new_group(
            PluginTaskKind::Install,
            format!("product-{}", uuid::Uuid::new_v4()),
            members,
            move |ctx| async move { manager.install_product(&ctx, features).await },
        );
        self.tasks.enqueue_prepared(task)
    }

    async fn prepare_feature(
        &self,
        feature: &Feature,
        patch: &mut crate::config::patch::ProfilePatchFile,
        staged_files: &mut Vec<TempDirCleanup>,
    ) -> Result<Prepared, String> {
        let Feature { id, spec, digest } = feature;
        if self.external_plugins_disabled()
            || !patch.is_enabled(id, true)
            || self.manifest_for(id).is_some()
            || self.blocked_install(id)?.is_some()
            || self
                .ledger
                .read()
                .map_err(|_| "ledger unavailable")?
                .packages
                .contains_key(id)
        {
            return Err(format!("component selection changed or disabled: {id}"));
        }
        self.check_component_owner(id)?;
        self.ensure_not_retired(id)?;
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let data = read_local_archive_bounded(Path::new(spec))?;
        agipkg::extract(&data, dir.path(), true)?;
        let (manifest, trust) = self.authorize_install(dir.path(), None, false, false, None)?;
        if manifest.id != *id
            || manifest.runtime.kind != agistack_runtime::PluginRuntimeKind::WasmModule
            || !manifest.runtime.parallel
            || !trust.trusted
            || trust.risk_accepted
            || trust.signer_key_id.is_none()
            || trust.binding(dir.path())? != *digest
            || self.evaluate_manifest_compat(&manifest).state == CompatibilityState::Incompatible
        {
            return Err(format!(
                "component is not eligible for this installation: {id}"
            ));
        }
        verify_package_entries(dir.path(), &manifest)?;
        self.validate_package_runtime(dir.path(), &manifest).await?;
        self.prevent_downgrade(id, &trust)?;
        self.check_release_transition(&manifest, None)?;
        let approved = self.verify_migrations(
            &manifest,
            &trust,
            Some(digest),
            &UpdateExecutionOptions::default(),
        )?;
        let intent = self
            .install_intent(&manifest, patch, &approved, None, None)
            .await?;
        if !intent.enabled
            || manifest
                .permissions
                .required
                .iter()
                .any(|p| !intent.grants.iter().any(|g| permission_matches(g, p)))
        {
            return Err(format!("component requires additional permissions: {id}"));
        }
        let sha256 = compute_dir_sha256(dir.path())?;
        self.check_retained_owner(&manifest, &trust, &sha256)?;
        if let Some(created) = self.stage_artifact(dir.path(), &sha256)? {
            staged_files.push(created);
        }
        let now = Utc::now().timestamp_millis();
        let record = InstalledVersionRecord {
            plugin_id: id.clone(),
            version: manifest.version.clone(),
            previous_version: None,
            source: format!("local:{}", plugin_owner(id)),
            installed_at_ms: now,
            updated_at_ms: now,
            seed_installation: self.bootstrap_seed(true, id, &trust, &sha256)?,
            sha256,
            package_trust: Some(trust),
        };
        let package = self.open_artifact(id, &record)?;
        if package.manifest != manifest || package.package_binding.as_deref() != Some(digest) {
            return Err("component changed while preparing installation".into());
        }
        Ok(Prepared {
            package,
            record,
            grants: intent.grants,
        })
    }

    async fn install_product(
        &self,
        ctx: &TaskContext,
        features: Vec<Feature>,
    ) -> Result<TaskCompletion, String> {
        self.ensure_writes_allowed()?;
        let serial = self.lock_profile().await?;
        let mut tx = self.begin_patch(None)?;
        let mut next = self
            .ledger
            .read()
            .map_err(|_| "ledger unavailable")?
            .clone();
        let mut prepared = Vec::new();
        let mut staged_files = Vec::new();
        let mut publisher = None;
        for (index, feature) in features.iter().enumerate() {
            ctx.check_cancelled()?;
            ctx.report(5 + (50 * index / features.len()) as u8, "validating", None);
            let item = self
                .prepare_feature(feature, &mut tx.next, &mut staged_files)
                .await?;
            let signer = item
                .record
                .package_trust
                .as_ref()
                .and_then(|trust| trust.signer_key_id.clone());
            if publisher.is_some() && signer != publisher {
                return Err("component publishers do not match".into());
            }
            publisher = signer;
            prepared.push(item);
        }

        let change = self.stage_lifecycle(features.iter().map(|f| f.id.as_str()))?;
        let result: Result<(), String> = change
            .view()
            .run(async {
                for (index, item) in prepared.iter().enumerate() {
                    ctx.check_cancelled()?;
                    ctx.report(55 + (35 * index / prepared.len()) as u8, "mounting", None);
                    let m = &item.package.manifest;
                    let missing = self.validate_parallel_candidate(m)?;
                    self.validate_parallel_imports(m)?;
                    self.mount_installed_package(&item.package, Some(item.grants.clone()), false)
                        .await?;
                    self.revalidate_mount(&item.package)?;
                    next.parallel.insert(
                        m.id.clone(),
                        ParallelRelease {
                            installation: item
                                .record
                                .seed_installation
                                .as_ref()
                                .map(|s| s.id.clone())
                                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                            revision: tx.next.revision,
                            previous: None,
                            unavailable_optional: missing,
                        },
                    );
                    next.packages.insert(m.id.clone(), item.record.clone());
                }
                // Durable policy journals are scoped to their original owner. A
                // second journal cannot overwrite a pending marker and fails closed.
                for item in &prepared {
                    if !self
                        .prepare_policy_change(
                            &item.package.manifest,
                            &[],
                            Some(&item.record.sha256),
                            &tx,
                            &next,
                        )
                        .await?
                    {
                        return Err("component policy is busy".into());
                    }
                }
                ctx.check_cancelled()
            })
            .await;
        let mut staged = Some(change);
        let result = result.and_then(|()| {
            let mut publication = self.lock_install_publication()?;
            ctx.begin_publication()?;
            // After the first durable write, crash recovery may depend on
            // these files even if publication returns an I/O error.
            for created in staged_files.drain(..) {
                created.keep();
            }
            publication.publish(tx, next)?;
            for item in prepared {
                publication
                    .packages
                    .insert(item.record.plugin_id, item.package);
            }
            Ok(staged.take().expect("single product publication").commit())
        });
        if let Some(change) = staged {
            change.rollback().await;
        }
        drop(staged_files);
        let recovery = self.recover_policy_change().await;
        drop(serial);
        let notify = result?;
        notify.await;
        recovery?;
        Ok(TaskCompletion {
            needs_restart: false,
            needs_reload: false,
            summary_line: Some(format!("Installed {} components", features.len())),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declarative_only_rejects_product_before_enqueuing() {
        use crate::cluster_backend::{PluginManagementMode, ERR_DECLARATIVE_ONLY};
        let dir = tempfile::tempdir().unwrap();
        let manager = PluginManager::new(
            "cloud",
            dir.path(),
            agistack_runtime::HostKernel::new("cloud"),
            Arc::new(agistack_ptc_wasm::WasmtimePtcRuntime::new()),
        );
        manager.set_management_mode(PluginManagementMode::DeclarativeOnly);
        let features = ["agistack.plan-todo", "agistack.subagent-team"]
            .into_iter()
            .map(|id| Feature {
                id: id.to_owned(),
                spec: format!("{id}.agipkg"),
                digest: String::new(),
            })
            .collect();
        assert_eq!(
            manager.enqueue_product(features).unwrap_err(),
            ERR_DECLARATIVE_ONLY
        );
    }

    #[test]
    fn aborted_product_removes_only_newly_staged_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let manager = PluginManager::new(
            "desktop",
            dir.path(),
            agistack_runtime::HostKernel::new("desktop"),
            Arc::new(agistack_ptc_wasm::WasmtimePtcRuntime::new()),
        );
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("feature"), b"test").unwrap();
        let digest = compute_dir_sha256(source.path()).unwrap();
        let path = manager.artifact_dir(&digest).unwrap();
        let stage = || manager.stage_artifact(source.path(), &digest).unwrap();
        let created = stage().unwrap();
        assert!(path.exists());
        drop(created);
        assert!(!path.exists());
        stage().unwrap().keep();
        assert!(stage().is_none());
        assert!(path.exists());
    }
}
