//! The optional migration distribution accepts the original signed 0.1
//! continuation. Both protocols use the same fixed transport and vault.
use super::Transport;
use agistack_runtime::{
    PluginFactory, PluginManifestV2, RuntimeResult, ScopedHostApi, ZeroPrivilegePlugin,
};
use std::sync::Arc;

pub(super) fn manifest() -> PluginManifestV2 {
    serde_json::from_str(include_str!("legacy.json")).expect("fixed Evals v2 contract")
}

#[derive(Clone)]
pub(super) struct Adapter(pub(super) Transport);

impl PluginFactory for Adapter {
    fn manifest(&self) -> PluginManifestV2 {
        manifest()
    }

    fn build(&self) -> Arc<dyn ZeroPrivilegePlugin> {
        Arc::new(self.clone())
    }
}

#[async_trait::async_trait]
impl ZeroPrivilegePlugin for Adapter {
    fn manifest(&self) -> PluginManifestV2 {
        manifest()
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        self.0.bind(host)
    }
}
