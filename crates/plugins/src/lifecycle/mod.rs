//! Plugin activation, grants and cascade transactions.

use std::sync::Arc;
use std::time::Duration;

use agistack_runtime::{
    PluginManifestV2, RuntimeError, RuntimeResult, ScopedHostApi, ZeroPrivilegePlugin,
};
use async_trait::async_trait;

mod adapter_usage;
pub(crate) mod artifacts;
mod batch;
pub(crate) mod bootstrap;
pub(crate) mod companion;
mod disk_rows;
pub(crate) mod first_boot;
pub(crate) mod install;
mod instances;
mod market_revocation;
pub(crate) mod migration;
pub(crate) mod permissions;
mod provision;
mod replacement;
mod restart;
mod session_modules;
pub(crate) mod staged;
mod toggle;
mod ui_contract;
pub(crate) mod uninstall;

/// Time out the activation callback *inside* the runtime's mount boundary.
/// Cancelling the entire mount would skip the Fiber's effect-stack cleanup.
pub(crate) struct TimedActivation {
    pub(crate) plugin: Arc<dyn ZeroPrivilegePlugin>,
    pub(crate) timeout: Duration,
}

#[async_trait]
impl ZeroPrivilegePlugin for TimedActivation {
    fn package_artifact(&self) -> Option<&str> {
        self.plugin.package_artifact()
    }

    fn manifest(&self) -> PluginManifestV2 {
        self.plugin.manifest()
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        tokio::time::timeout(self.timeout, self.plugin.activate(host))
            .await
            .map_err(|_| RuntimeError::Other("plugin activation timed out".into()))?
    }
}

pub(super) fn is_desktop_capability(cap: &str) -> bool {
    cap == "*" || cap.starts_with("desktop:")
}

pub(super) fn is_revoking_grants(prev_grants: &[String], next_grants: &[String]) -> bool {
    prev_grants.iter().any(|cap| {
        !next_grants
            .iter()
            .any(|grant| agistack_runtime::permission_matches(grant, cap))
    })
}

pub(super) fn manifest_declares_desktop_capabilities(manifest: &PluginManifestV2) -> bool {
    manifest
        .permissions
        .required
        .iter()
        .chain(manifest.permissions.optional.iter())
        .any(|cap| is_desktop_capability(cap))
}

impl crate::manager::PluginManager {
    pub(super) fn has_desktop_capabilities(
        &self,
        plugin_id: &str,
        extra_grants: &[String],
    ) -> bool {
        extra_grants.iter().any(|cap| is_desktop_capability(cap))
            || self
                .kernel
                .permissions()
                .plugin_grants(plugin_id)
                .iter()
                .any(|cap| is_desktop_capability(cap))
            || self
                .manifest_for(plugin_id)
                .is_some_and(|m| manifest_declares_desktop_capabilities(&m))
    }

    pub(super) async fn revoke_desktop_leases_if_applicable(&self, plugin_ids: &[String]) {
        let Some(port) = self.kernel.desktop_port() else {
            return;
        };
        for id in plugin_ids {
            let _ = port.revoke_plugin(id).await;
        }
    }

    /// Component data and switches remain independent. Distribution changes
    /// must pass through the parent archive once a profile has adopted it.
    pub(crate) fn check_component_owner(&self, id: &str) -> Result<(), String> {
        use crate::agipkg::automations::{COMPONENTS, ID, SOURCE};
        if !COMPONENTS.contains(&id) {
            return Ok(());
        }
        let ledger = self
            .ledger
            .read()
            .map_err(|_| "package ledger unavailable")?;
        if ledger.packages.contains_key(ID)
            || ledger.parallel.contains_key(ID)
            || COMPONENTS.iter().any(|child| {
                ledger
                    .packages
                    .get(*child)
                    .is_some_and(|row| row.source == SOURCE)
            })
        {
            return Err(format!(
                "{id} is managed by {ID}; update or roll back the automation release"
            ));
        }
        Ok(())
    }
}

#[test]
fn timed_activation_preserves_the_verified_package_artifact() {
    struct Package(Option<&'static str>);

    #[async_trait]
    impl ZeroPrivilegePlugin for Package {
        fn package_artifact(&self) -> Option<&str> {
            self.0
        }

        fn manifest(&self) -> PluginManifestV2 {
            unreachable!("artifact identity must not be derived from manifest metadata")
        }

        async fn activate(&self, _: &ScopedHostApi) -> RuntimeResult<()> {
            Ok(())
        }
    }

    for artifact in [None, Some("verified-package-digest")] {
        let activation = TimedActivation {
            plugin: Arc::new(Package(artifact)),
            timeout: Duration::from_secs(1),
        };
        assert_eq!(activation.package_artifact(), artifact);
    }
}

#[cfg(test)]
mod desktop_revocation_tests {
    use super::{is_desktop_capability, is_revoking_grants};

    #[test]
    fn desktop_capability_matches_desktop_prefix_and_global_wildcard() {
        assert!(is_desktop_capability("*"));
        assert!(is_desktop_capability("desktop:*"));
        assert!(is_desktop_capability("desktop:surface"));
        assert!(!is_desktop_capability("storage:read"));
        assert!(!is_desktop_capability("events:*"));
    }

    #[test]
    fn wildcard_widening_is_not_treated_as_grant_revocation() {
        let prev = vec!["desktop:surface".to_string(), "desktop:input".to_string()];
        assert!(!is_revoking_grants(&prev, &["desktop:*".to_string()]));
        assert!(!is_revoking_grants(&prev, &["*".to_string()]));
        assert!(is_revoking_grants(&prev, &["desktop:surface".to_string()]));
        assert!(is_revoking_grants(
            &["desktop:*".to_string()],
            &["desktop:surface".to_string()]
        ));
    }
}
