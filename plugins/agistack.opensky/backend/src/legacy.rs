//! The v2 compatibility factory uses the same package policy as the Wasm
//! guest. No modern activation can enter this path.
use crate::OpenskyImageStore;
use agistack_plugin_sdk::native::{PluginFactory, PluginManifestV2, ZeroPrivilegePlugin};
use agistack_plugin_sdk::native::{RuntimeResult, ScopedHostApi};
use async_trait::async_trait;
use std::sync::Arc;
/// Zero-privilege in-host continuation for `agistack.opensky`.
pub struct OpenskyPlugin {
    image_store: Option<OpenskyImageStore>,
}

impl Default for OpenskyPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl OpenskyPlugin {
    pub fn new() -> Self {
        Self { image_store: None }
    }

    #[must_use]
    pub fn with_image_store(mut self, store: Option<OpenskyImageStore>) -> Self {
        self.image_store = store;
        self
    }

    pub fn build_manifest() -> PluginManifestV2 {
        crate::legacy_manifest()
    }
}

#[async_trait]
impl ZeroPrivilegePlugin for OpenskyPlugin {
    fn manifest(&self) -> PluginManifestV2 {
        Self::build_manifest()
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        if host.runtime_profile() == "desktop" && host.manifest().delivery.is_none() {
            host.events_intercept(
                agistack_agent_runtime_contracts::TOPIC_TOOLS_CATALOG,
                27,
                Arc::new(move |mut env, next| {
                    Box::pin(async move {
                        env.payload = crate::policy::catalog(env.payload);
                        next(env).await
                    })
                }),
            )?;
        }
        agistack_desktop_assistant_resources::attach_legacy(
            host,
            self.image_store.clone(),
            crate::policy::dispatch,
        )
    }
}
/// Factory registered with `apps/guest-adapters` for signed `agistack.opensky` guests.
#[derive(Default)]
pub struct OpenskyFactory {
    image_store: Option<OpenskyImageStore>,
}

impl OpenskyFactory {
    /// A pre-contract guest cannot display sharing controls. Keep its
    /// original authorization surface for upgrades and rollback.
    pub fn service_contracts() -> Vec<agistack_runtime::ServiceContractSpec> {
        use agistack_runtime::ServiceContractSpec;
        let current = crate::legacy_manifest();
        let mut old = current.clone();
        old.version = "0.1.0".into();
        old.permissions.required.retain(|grant| {
            !matches!(
                grant.as_str(),
                "route:register:/sharing" | "event:handle:opensky.sharing.check"
            )
        });
        old.routes.retain(|route| route.path != "/sharing");
        old.events
            .handles
            .retain(|e| e.topic != "opensky.sharing.check");
        vec![
            ServiceContractSpec::from_manifest("opensky", "1.0.0", current),
            ServiceContractSpec::from_manifest("opensky", "0.1.0", old)
                .with_legacy_versions(["0.1.0"]),
        ]
    }

    pub fn new() -> Self {
        Self { image_store: None }
    }

    #[must_use]
    pub fn with_image_store(mut self, store: Option<OpenskyImageStore>) -> Self {
        self.image_store = store;
        self
    }
}

impl PluginFactory for OpenskyFactory {
    fn guest_contract(&self) -> PluginManifestV2 {
        crate::legacy_manifest()
    }

    fn manifest(&self) -> PluginManifestV2 {
        OpenskyPlugin::build_manifest()
    }

    fn build(&self) -> Arc<dyn ZeroPrivilegePlugin> {
        Arc::new(OpenskyPlugin::new().with_image_store(self.image_store.clone()))
    }
}
