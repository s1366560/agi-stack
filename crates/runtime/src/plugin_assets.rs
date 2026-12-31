//! Host-owned mount registry port for plugin declarative `[assets]` directories (`wasm32-clean`).
use std::sync::Arc;

use crate::{HostKernel, RuntimeError, RuntimeResult, ScopedHostApi};

pub const HOST_WORKSPACE_FS: &str = "host.workspace_fs";
pub const CAP_HOST_PORT_WORKSPACE_FS: &str = "host_port:workspace_fs";
pub const HOST_PLUGIN_ASSETS: &str = "host.plugin_assets";
pub const CAP_HOST_PORT_PLUGIN_ASSETS: &str = "host_port:plugin_assets";

/// Asset directory kind declared under `[assets]` in `agistack-plugin.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PluginAssetKind {
    Skills,
    Rules,
    Workflows,
}

impl PluginAssetKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skills => "skills",
            Self::Rules => "rules",
            Self::Workflows => "workflows",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "skills" => Some(Self::Skills),
            "rules" => Some(Self::Rules),
            "workflows" => Some(Self::Workflows),
            _ => None,
        }
    }
}

/// Host port invoked by `PackageZeroPrivilegePlugin::activate` to bind a plugin's
/// verified `[assets]` directories directly to its activation `EffectStack`.
pub trait PluginAssetMountPort: Send + Sync {
    fn mount_dir(
        &self,
        owner_plugin: &str,
        activation_id: u64,
        kind: PluginAssetKind,
        dir_path: String,
    ) -> RuntimeResult<String>;

    fn unmount_dir(&self, mount_id: &str);
}

impl HostKernel {
    pub fn attach_plugin_assets_port(&self, port: Arc<dyn PluginAssetMountPort>) {
        if let Ok(mut guard) = self.plugin_assets.write() {
            *guard = Some(port);
        }
    }

    pub fn plugin_assets_port(&self) -> Option<Arc<dyn PluginAssetMountPort>> {
        self.plugin_assets.read().ok().and_then(|g| g.clone())
    }
}

impl ScopedHostApi {
    /// Register a verified package `[assets]` directory on this activation's
    /// `EffectStack`. Automatically unmounts when the activation disposes.
    pub fn register_plugin_asset_mount(
        &self,
        kind: PluginAssetKind,
        dir_path: String,
    ) -> RuntimeResult<()> {
        let Some(port) = self.kernel.plugin_assets_port() else {
            return Ok(());
        };
        let activation_id = self
            .execution_activation(&self.plugin_id)
            .filter(|&id| id != 0)
            .ok_or_else(|| {
                RuntimeError::Other("plugin activation unavailable for asset mount".into())
            })?;
        let mount_id = port.mount_dir(&self.plugin_id, activation_id, kind, dir_path)?;
        let cleanup_port = Arc::clone(&port);
        let cleanup_mount_id = mount_id.clone();
        if self
            .effects
            .try_push_sync(move || {
                cleanup_port.unmount_dir(&cleanup_mount_id);
            })
            .is_none()
        {
            port.unmount_dir(&mount_id);
            return Err(RuntimeError::Other(
                "plugin activation disposed before asset mount registered".into(),
            ));
        }
        Ok(())
    }
}
