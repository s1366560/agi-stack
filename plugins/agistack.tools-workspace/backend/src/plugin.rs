//! Optional schema 2.1 adapter. V3 installs do not build or invoke this factory.
use std::path::PathBuf;
use std::sync::Arc;

use agistack_core::SandboxMode;
use agistack_plugin_sdk::native::PluginFactory;
use agistack_plugin_sdk::native::{
    route_handler, PluginHttpResponse, PluginManifestV2, PrincipalContext, RuntimeError,
    RuntimeResult, ScopedHostApi, ZeroPrivilegePlugin,
};
use agistack_sandbox_docker::DockerHardeningPolicy;
use agistack_tools_builtin::{SandboxBackendMode, DEFAULT_DOCKER_SANDBOX_IMAGE};
use async_trait::async_trait;
use serde_json::{json, Value};

use agistack_dev_workspace_contracts::WorkspaceAccess;
pub const TOOLS_PLUGIN_ID: &str = "agistack.tools-workspace";

use agistack_tool_resources::ToolResources;
const TOPIC_TOOLS_CATALOG: &str = "tools.catalog";

pub struct WorkspaceToolsPlugin {
    driver: ToolResources,
    manifest: PluginManifestV2,
}

impl std::ops::Deref for WorkspaceToolsPlugin {
    type Target = ToolResources;
    fn deref(&self) -> &Self::Target {
        &self.driver
    }
}

impl WorkspaceToolsPlugin {
    pub fn from_config(
        access: Arc<dyn WorkspaceAccess>,
        workspace_root: PathBuf,
        initial_backend: String,
        initial_sandbox_mode: SandboxMode,
        initial_allow_network: bool,
        initial_timeout_ms: u64,
        initial_docker_image: String,
    ) -> Self {
        let manifest = Self::build_manifest_with_policy(
            &initial_backend,
            initial_sandbox_mode,
            initial_allow_network,
            initial_timeout_ms,
            &initial_docker_image,
            false,
        );
        let driver = ToolResources::from_config(
            access,
            workspace_root,
            initial_backend,
            initial_sandbox_mode,
            initial_allow_network,
            initial_timeout_ms,
            initial_docker_image,
        );
        Self { driver, manifest }
    }

    pub fn with_enforce_docker(mut self, enforce: bool) -> Self {
        let defaults = &self.manifest.settings.defaults;
        self.manifest = Self::build_manifest_with_policy(
            defaults["backend"].as_str().unwrap(),
            self.driver.sandbox_settings().1,
            defaults["allow_network"].as_bool().unwrap(),
            defaults["timeout_ms"].as_u64().unwrap(),
            defaults["docker_image"].as_str().unwrap(),
            enforce,
        );
        self.driver = self.driver.with_enforce_docker(enforce);
        self
    }

    pub fn with_docker_hardening(mut self, hardening: DockerHardeningPolicy) -> Self {
        self.driver = self.driver.with_docker_hardening(hardening);
        self
    }
    pub fn build_manifest_with_policy(
        backend: &str,
        sandbox_mode: SandboxMode,
        allow_network: bool,
        timeout_ms: u64,
        docker_image: &str,
        enforce_docker: bool,
    ) -> PluginManifestV2 {
        let mut m = crate::legacy_tools_manifest();
        m.runtime.parallel = false;
        let default_backend = if enforce_docker {
            match SandboxBackendMode::parse(backend) {
                Some(SandboxBackendMode::CubeSandbox) => "cubesandbox",
                _ => "docker",
            }
        } else {
            backend
        };
        if enforce_docker {
            if let Some(schema) = m.settings.schema.as_mut() {
                schema["properties"]["backend"]["enum"] = json!(["cubesandbox", "docker"]);
            }
        }
        m.settings.defaults = json!({
            "backend": default_backend,
            "sandbox_mode": sandbox_mode.as_str(),
            "allow_network": allow_network,
            "timeout_ms": timeout_ms,
            "docker_image": docker_image,
        });
        m
    }
}

async fn policy(
    host: &ScopedHostApi,
    caller: &PrincipalContext,
    op: &str,
    input: Value,
) -> RuntimeResult<Value> {
    if host.has_stream_policy() {
        host.stream_policy(caller, op, input).await
    } else {
        crate::policy::dispatch(op, input)
            .ok_or_else(|| RuntimeError::Other("invalid legacy workspace policy".into()))
    }
}

#[async_trait]
impl ZeroPrivilegePlugin for WorkspaceToolsPlugin {
    fn manifest(&self) -> PluginManifestV2 {
        self.manifest.clone()
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        let session = Arc::new(self.driver.mount(host).await?);
        let names = session.names();
        let catalog = policy(
            host,
            &PrincipalContext::system(),
            TOPIC_TOOLS_CATALOG,
            json!(names),
        )
        .await?;
        let catalog_items = session
            .catalog(catalog.clone())?
            .as_array()
            .unwrap()
            .to_vec();

        host.events_intercept(
            TOPIC_TOOLS_CATALOG,
            20,
            Arc::new(move |mut env, next| {
                let extra = catalog_items.clone();
                Box::pin(async move {
                    let mut tools = env
                        .payload
                        .get("tools")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    tools.extend(extra);
                    env.payload["tools"] = Value::Array(tools);
                    next(env).await
                })
            }),
        )?;

        let mut topics: Vec<_> = names
            .iter()
            .map(|name| format!("tools.invoke.{name}"))
            .collect();
        // Old grants may predate Bot support. Never grant a handler implicitly.
        for group in [
            &["tools.bot.root", "tools.invoke.bot_workspace"][..],
            &["tools.invoke.bot_reference"][..],
        ] {
            if group.iter().all(|topic| {
                host.require_capability("default", &format!("event:handle:{topic}"))
                    .is_ok()
            }) {
                topics.extend(group.iter().map(|s| s.to_string()));
            }
        }
        for topic in topics {
            let session = session.clone();
            let host_c = host.clone();
            let catalog = catalog.clone();
            host.events_handle(
                topic,
                Arc::new(move |env| {
                    let session = session.clone();
                    let host = host_c.clone();
                    let catalog = catalog.clone();
                    Box::pin(async move {
                        let mut request = json!({});
                        if matches!(
                            env.topic.as_str(),
                            "tools.bot.root" | "tools.invoke.bot_workspace"
                        ) {
                            request["catalog"] = catalog;
                        }
                        if let Some(input) = crate::policy::plan_input(&env.topic, &env.payload) {
                            request["plan"] =
                                policy(&host, &env.to_principal(), "tools.plan", input).await?;
                        }
                        session.event(env, request).await
                    })
                }),
            )?;
        }

        host.routes_register(
            "GET",
            "/status",
            route_handler(move |req| {
                let session = session.clone();
                async move { PluginHttpResponse::ok_json(&session.status(&req.principal).await) }
            }),
        )?;
        Ok(())
    }
}

pub struct WorkspaceToolsFactory {
    locks: agistack_tools_builtin::FsLockStripes,
    access: Arc<dyn WorkspaceAccess>,
    startup_root: PathBuf,
    initial_backend: String,
    initial_sandbox_mode: SandboxMode,
    initial_allow_network: bool,
    initial_timeout_ms: u64,
    initial_docker_image: String,
    enforce_docker: bool,
    docker_hardening: DockerHardeningPolicy,
}

impl WorkspaceToolsFactory {
    pub fn new(
        access: Arc<dyn WorkspaceAccess>,
        workspace_root: PathBuf,
        initial_backend: String,
        initial_sandbox_mode: SandboxMode,
        initial_allow_network: bool,
        initial_timeout_ms: u64,
        initial_docker_image: String,
    ) -> Self {
        let workspace_root = workspace_root.canonicalize().unwrap_or(workspace_root);
        let docker_image = if initial_docker_image.trim().is_empty() {
            DEFAULT_DOCKER_SANDBOX_IMAGE.to_string()
        } else {
            initial_docker_image
        };
        Self {
            locks: Default::default(),
            access,
            startup_root: workspace_root,
            initial_backend,
            initial_sandbox_mode,
            initial_allow_network,
            initial_timeout_ms,
            initial_docker_image: docker_image,
            enforce_docker: false,
            docker_hardening: DockerHardeningPolicy::default(),
        }
    }

    pub fn with_enforce_docker(mut self, enforce_docker: bool) -> Self {
        self.enforce_docker = enforce_docker;
        if enforce_docker {
            self.initial_backend = "docker".to_string();
        }
        self
    }

    pub fn with_docker_hardening(mut self, docker_hardening: DockerHardeningPolicy) -> Self {
        self.docker_hardening = docker_hardening;
        self
    }
}

impl PluginFactory for WorkspaceToolsFactory {
    fn guest_contract(&self) -> PluginManifestV2 {
        crate::legacy_tools_manifest()
    }

    fn manifest(&self) -> PluginManifestV2 {
        WorkspaceToolsPlugin::build_manifest_with_policy(
            &self.initial_backend,
            self.initial_sandbox_mode,
            self.initial_allow_network,
            self.initial_timeout_ms,
            &self.initial_docker_image,
            self.enforce_docker,
        )
    }

    fn build(&self) -> Arc<dyn ZeroPrivilegePlugin> {
        let mut plugin = WorkspaceToolsPlugin::from_config(
            self.access.clone(),
            self.startup_root.clone(),
            self.initial_backend.clone(),
            self.initial_sandbox_mode,
            self.initial_allow_network,
            self.initial_timeout_ms,
            self.initial_docker_image.clone(),
        )
        .with_enforce_docker(self.enforce_docker)
        .with_docker_hardening(self.docker_hardening.clone());
        plugin.driver = plugin.driver.with_file_locks(self.locks.clone());
        Arc::new(plugin)
    }
}
