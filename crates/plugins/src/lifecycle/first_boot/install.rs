use super::{find_seed_archive, Arc, Path, PluginManager};
use crate::{PluginInstallRequest, PluginTaskStatus};
impl PluginManager {
    pub(super) async fn install_default(
        self: &Arc<Self>,
        id: &str,
        seed: Option<&Path>,
        catalog: &mut Option<Result<Vec<crate::MarketPluginSummary>, String>>,
        state: &super::BootstrapState,
    ) -> Result<(), String> {
        if !agistack_runtime::is_valid_plugin_id(id) {
            return Err("invalid default plugin id".into());
        }
        if self.runtime().plugin_registry().is_active(id) {
            return Ok(());
        }
        self.recover_seed_before_provisioning().await?;
        if self.parallel_entry(id).is_some()
            || self
                .installed_dir
                .join(id)
                .try_exists()
                .map_err(|e| e.to_string())?
        {
            return Err(format!("{id} is disabled or requires explicit repair"));
        }
        let req = |spec| PluginInstallRequest {
            spec,
            accept_risk: false,
            allow_incompatible: false,
            risk_reason: None,
        };
        let task = if let Some(path) = self.select_seed(seed, id).await? {
            let spec = path
                .canonicalize()
                .map_err(|e| e.to_string())?
                .to_str()
                .ok_or("invalid seed path")?
                .to_owned();
            let preview = self.inspect_spec(&spec).await?;
            self.ensure_provisionable(id, &preview)?;
            if !preview.trusted
                || !preview.entries_valid
                || preview.compatibility.state == crate::CompatibilityState::Incompatible
            {
                return Err(preview
                    .entry_error
                    .unwrap_or_else(|| format!("untrusted or incompatible seed for {id}")));
            }
            let digest = preview.package_sha256.ok_or("missing seed digest")?;
            self.enqueue_bootstrap_package(req(spec), None, Some(digest))?
        } else if let Some(path) = seed.and_then(|dir| crate::agipkg::bundle::seed(dir, id)) {
            // Commit selected members together, while respecting explicit single
            // packages, prior user removals, disabled scopes and the profile.
            if state.failed_plugins.keys().any(|other| {
                agistack_runtime::plugin_owner(other) == agistack_runtime::plugin_owner(id)
                    && seed.and_then(|dir| find_seed_archive(dir, other)).is_none()
            }) {
                return Err(format!(
                    "product installation failed: {}",
                    agistack_runtime::plugin_owner(id)
                ));
            }
            let selected = state
                .requested_plugins
                .iter()
                .filter(|other| {
                    agistack_runtime::plugin_owner(other) == agistack_runtime::plugin_owner(id)
                        && !state.installed_plugins.contains(other)
                        && !state.failed_plugins.contains_key(*other)
                        && seed.and_then(|dir| find_seed_archive(dir, other)).is_none()
                        && !self.runtime().plugin_registry().is_active(other)
                })
                .cloned()
                .collect::<std::collections::BTreeSet<_>>();
            if selected.len() > 1 {
                self.provision_selected(&[path], Some(&selected)).await?;
                if selected
                    .iter()
                    .all(|item| self.runtime().plugin_registry().is_active(item))
                {
                    return Ok(());
                }
                return Err(format!("incomplete product activation for {id}"));
            }
            // Only the profile's requested member is eligible for first boot.
            // A bundled bridge is never implicitly enabled by a chat default.
            let profile = self.profile_dir.clone();
            let member = id.to_owned();
            let dir = tokio::task::spawn_blocking(move || {
                let bytes = crate::agipkg::bundle::read_member(&path, &profile, &member)?;
                let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
                crate::agipkg::write_atomic(&dir.path().join(format!("{member}.agipkg")), &bytes)?;
                Ok::<_, String>(dir)
            })
            .await
            .map_err(|_| "failed to inspect seed bundle")??;
            self.provision_missing(&[dir.path().join(format!("{id}.agipkg"))])
                .await?;
            return self
                .runtime()
                .plugin_registry()
                .is_active(id)
                .then_some(())
                .ok_or_else(|| format!("{id} did not activate"));
        } else {
            if catalog.is_none() {
                *catalog = Some(
                    self.market
                        .default_catalog(&self.host_capabilities_snapshot())
                        .await,
                );
            }
            let items = catalog
                .as_ref()
                .expect("catalog loaded")
                .as_ref()
                .map_err(Clone::clone)?;
            let item = items
                .iter()
                .find(|item| item.id == id)
                .ok_or_else(|| format!("{id} missing from official index"))?;
            let remote = crate::market_packs::official_remote(item)?;
            self.enqueue_bootstrap_package(req(id.to_owned()), Some(remote), None)?
        };
        let done = self
            .tasks
            .wait_for(&task.id, 120_000)
            .await
            .ok_or("bootstrap task missing")?;
        if done.status != PluginTaskStatus::Done {
            return Err(done.error.unwrap_or(done.stage));
        }
        if !self.runtime().plugin_registry().is_active(id) {
            return Err(format!("{id} did not activate"));
        }
        Ok(())
    }
}
