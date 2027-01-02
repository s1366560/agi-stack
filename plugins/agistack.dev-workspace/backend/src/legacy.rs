use agistack_plugin_sdk::native::{
    route_handler, PluginFactory, PluginHttpResponse, PluginManifestV2, RuntimeResult,
    ScopedHostApi, ZeroPrivilegePlugin,
};
use agistack_workspace_mounts::{DesktopPort, Mounts};
use async_trait::async_trait;
use serde_json::json;
use std::{path::PathBuf, sync::Arc};
#[derive(Clone)]
pub struct DevWorkspacePlugin<P: DesktopPort>(Mounts<P>);
impl<P: DesktopPort> DevWorkspacePlugin<P> {
    pub fn new(root: PathBuf) -> Self {
        Self(Mounts::new(root))
    }
    pub fn build_manifest() -> PluginManifestV2 {
        let mut m = crate::build_manifest();
        m.runtime.parallel = false;
        m
    }
}
#[async_trait]
impl<P: DesktopPort> ZeroPrivilegePlugin for DevWorkspacePlugin<P> {
    fn manifest(&self) -> PluginManifestV2 {
        Self::build_manifest()
    }
    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        self.0.mount(host).await?;
        for r in self.manifest().routes {
            if r.method == "WS" {
                continue;
            }
            let api = host.clone();
            let mounts = self.0.clone();
            host.routes_register(
                &r.method,
                &r.path,
                route_handler(move |req| {
                    let api = api.clone();
                    let mounts = mounts.clone();
                    async move {
                        let orig = agistack_plugin_sdk::PluginHttpRequest::from(&req);
                        let policy = |op: &'static str, args| {
                            let host = api.clone();
                            let principal = req.principal.clone();
                            async move {
                                if host.has_stream_policy() {
                                    host.stream_policy(&principal, op, args).await.ok()
                                } else {
                                    crate::policy::dispatch(op, args)
                                }
                            }
                        };
                        match crate::plan::route(&orig, policy).await {
                            Ok(op) => mounts.execute(&api, req, op).await,
                            Err((status, e)) => PluginHttpResponse::error(status, e),
                        }
                    }
                }),
            )?;
        }
        for e in self.manifest().events.handles {
            let api = host.clone();
            let mounts = self.0.clone();
            host.events_handle(
                &e.topic,
                Arc::new(move |env| {
                    let api = api.clone();
                    let mounts = mounts.clone();
                    Box::pin(async move {
                        let op = crate::plan::event(&env.topic).expect("frozen event");
                        mounts.event(&api, env, op).await
                    })
                }),
            )?;
        }
        let api = host.clone();
        let mounts = self.0.clone();
        host.events_subscribe(
            "agent.session.deleted",
            "*",
            Arc::new(move |env| {
                let api = api.clone();
                let mounts = mounts.clone();
                Box::pin(async move {
                    let _ = mounts
                        .event(
                            &api,
                            env,
                            agistack_dev_workspace_contracts::mounts::Operation::CloseSession,
                        )
                        .await;
                })
            }),
        )?;
        Ok(())
    }
}
/// The factory owns desktop resources across generations. Each activation
/// installs its own scoped handlers and holds no independent writer.
pub struct DevWorkspaceFactory<P: DesktopPort>(DevWorkspacePlugin<P>);

impl<P: DesktopPort> DevWorkspaceFactory<P> {
    pub fn new(workspace_root: PathBuf) -> Self {
        Self(DevWorkspacePlugin::new(workspace_root))
    }
}

pub fn legacy_service_manifest(profile: &str, base_version: &str) -> Option<PluginManifestV2> {
    if profile != "desktop" || !matches!(base_version, "0.2.2" | "0.2.3") {
        return None;
    }
    // The removed workspace settings page declared an empty object and predated parallel mounts.
    let mut contract = crate::build_manifest();
    contract.version = base_version.into();
    contract.runtime.parallel = false;
    contract.settings.schema = Some(json!({"type": "object", "properties": {}}));
    Some(contract)
}

impl<P: DesktopPort> PluginFactory for DevWorkspaceFactory<P> {
    fn guest_contract(&self) -> PluginManifestV2 {
        crate::build_manifest()
    }
    fn manifest(&self) -> PluginManifestV2 {
        DevWorkspacePlugin::<P>::build_manifest()
    }
    fn legacy_guest_contract(&self, profile: &str, base_version: &str) -> Option<PluginManifestV2> {
        legacy_service_manifest(profile, base_version)
    }
    fn build(&self) -> Arc<dyn ZeroPrivilegePlugin> {
        Arc::new(self.0.clone())
    }
}
