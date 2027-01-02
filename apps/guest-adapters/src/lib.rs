//! Distribution-specific, opt-in ports. Nothing here publishes a plugin,
//! runs a scheduler or grants an installed package access to a service.
use std::path::PathBuf;
use std::sync::Arc;

use agistack_core::SandboxMode;
use agistack_desktop_control::DesktopHardwareArbiter;
use agistack_harness::HarnessRuntime;
use agistack_llm::{ImageBlobResolver, ModelsDevRegistry};
use agistack_ptc_wasm::WasmtimePtcRuntime;
use agistack_runtime::{HostKernel, RuntimeResult};
use agistack_sandbox_docker::DockerHardeningPolicy;

pub use agistack_cloud_edge_contracts::{
    DeviceTunnelFrame, DeviceTunnelRelayPort, RelayedTunnelFrame,
};

mod desktop_resources;
mod dev_workspace;
pub mod dev_workspace_registry;
mod evals;
mod harness_port;
mod mounts;
mod sandbox_port;
mod tools_port;
pub mod workspace_sync;

#[cfg(feature = "cloud-sandbox")]
pub mod cloud_sandbox {
    pub use agistack_cloud_sandbox::{CloudSandboxFactory, CLOUD_SANDBOX_PLUGIN_ID};
}

pub const DUPLEX_ENDPOINT_SOURCES: &[(&str, &str)] =
    &[("agistack.bot-acp", "AGISTACK_BOT_ACP_ENDPOINTS")];

pub struct Resources {
    pub runtime_profile: String,
    pub workspace_root: PathBuf,
    pub data_dir: PathBuf,
    pub desktop_arbiter: Option<Arc<DesktopHardwareArbiter>>,
    pub harness: Arc<HarnessRuntime>,
    pub models_registry: Arc<ModelsDevRegistry>,
    pub ptc_runtime: Arc<WasmtimePtcRuntime>,
    pub image_resolver: Option<Arc<dyn ImageBlobResolver>>,
    pub tunnel_relay: Option<Arc<dyn DeviceTunnelRelayPort>>,
    pub sandbox_quota: Option<Arc<dyn agistack_sandbox_provider::SandboxQuotaPort>>,
    pub workspace_coordinator:
        Option<Arc<dyn agistack_sandbox_provider::WorkspaceCoordinationPort>>,
    pub mcp_config_store: Option<Arc<dyn agistack_mcp::McpConfigStore>>,
    pub default_provider: String,
    pub default_model: String,
    pub default_base_url: String,
    pub default_permission_preset: String,
    pub default_sandbox_backend: String,
    pub default_sandbox_mode: SandboxMode,
    pub default_allow_network: bool,
    pub default_timeout_ms: u64,
    pub default_docker_image: String,
    pub enforce_docker_sandbox: bool,
    pub docker_hardening: DockerHardeningPolicy,
}

impl Resources {
    /// Bind declarations only. Each loader captures just the ports it needs.
    pub fn bind(self, kernel: &HostKernel) -> RuntimeResult<()> {
        kernel.set_plugin_default_settings_overlay("agistack.llm-router",serde_json::json!({
            "provider":self.default_provider,"model":self.default_model,"base_url":self.default_base_url
        }));
        kernel.register_host_capability(
            agistack_runtime::manifest::resource_ports::CAP_SANDBOX_DUPLEX,
        );
        if self.runtime_profile == "desktop" {
            mounts::register(kernel, self.workspace_root.clone())?;
        }
        agistack_device_transport::register(
            kernel,
            self.runtime_profile.clone(),
            self.tunnel_relay.clone(),
        )?;
        tools_port::register(kernel, &self)?;
        agistack_work_ports::register(kernel)?;
        agistack_model_provider::Provider::new(
            self.models_registry.clone(),
            self.image_resolver.clone(),
            self.default_provider.clone(),
            self.default_model.clone(),
            self.default_base_url.clone(),
        )
        .register(kernel)?;
        harness_port::register(kernel, &self)?;
        desktop_resources::assistant(kernel, &self)?;
        sandbox_port::register(
            kernel,
            self.default_docker_image.clone(),
            self.docker_hardening.clone(),
            self.sandbox_quota.clone(),
            self.workspace_coordinator.clone(),
        )?;

        if self.runtime_profile == "desktop"
            && cfg!(any(
                target_os = "linux",
                target_os = "macos",
                target_os = "windows"
            ))
        {
            kernel.register_host_capability(agistack_runtime::manifest::CAP_DESKTOP_STDIO);
        }
        #[cfg(target_os = "linux")]
        if self.runtime_profile == "desktop" && std::path::Path::new("/usr/bin/bwrap").is_file() {
            kernel.register_host_capability(agistack_runtime::manifest::CAP_RESTRICTED_STDIO);
        }
        // Contract discovery must never open a device or inspect its latches.
        // The first loaded adapter restores them before either can send input.
        let load_device = {
            let directory = (self.runtime_profile == "desktop").then(|| self.data_dir.clone());
            let shared = Arc::new(std::sync::OnceLock::new());
            move || {
                Arc::clone(shared.get_or_init(|| {
                    Arc::new(
                        directory
                            .as_deref()
                            .map(agistack_automation_control::Device::persistent)
                            .unwrap_or_default(),
                    )
                }))
            }
        };
        evals::register(
            kernel,
            &self.runtime_profile,
            self.harness.session_project_id().to_owned(),
        )?;
        desktop_resources::input(kernel, &self, load_device.clone())?;
        agistack_mcp_connections::register(
            kernel,
            self.data_dir.join("mcp_servers.json"),
            self.mcp_config_store.clone(),
            load_device.clone(),
        )?;
        #[cfg(feature = "cloud-edge")]
        {
            let profile = self.runtime_profile.clone();
            let tunnel_relay = self.tunnel_relay;
            kernel.register_guest_adapter_with_contracts(
                agistack_cloud_edge::legacy_manifest(),
                service_versions(
                    "cloud-edge",
                    agistack_cloud_edge::legacy_manifest(),
                    &self.runtime_profile,
                    &["0.2.0", "0.2.1"],
                    agistack_cloud_edge::legacy_service_manifest,
                ),
                move || {
                    let factory = agistack_cloud_edge::CloudEdgeFactory::new(profile);
                    Arc::new(match tunnel_relay {
                        Some(relay) => factory.with_tunnel_relay(relay),
                        None => factory,
                    })
                },
            )?;
        }
        #[cfg(feature = "cloud-sandbox")]
        {
            let image = self.default_docker_image.clone();
            let policy = self.docker_hardening.clone();
            let sandbox_quota = self.sandbox_quota;
            let workspace_coordinator = self.workspace_coordinator;
            register_cloud_sandbox_adapter(kernel, move || {
                let mut factory = agistack_cloud_sandbox::CloudSandboxFactory::new(image, policy);
                if let Some(quota) = sandbox_quota {
                    factory = factory.with_quota_port(quota);
                }
                if let Some(coord) = workspace_coordinator {
                    factory = factory.with_workspace_coordinator(coord);
                }
                Arc::new(factory)
            })?;
        }
        #[cfg(feature = "cua")]
        {
            use agistack_cua_plugin::{CuaFactory, CuaImageStore};
            let path = self.data_dir.join("cua_permissions.json");
            let ptc = self.ptc_runtime.clone();
            let arbiter = self.desktop_arbiter.clone();
            let attachments = (self.runtime_profile == "desktop")
                .then(|| self.harness.attachments().cloned())
                .flatten();
            let load_device = load_device.clone();
            kernel.register_guest_adapter_with_contracts(
                agistack_cua_plugin::legacy_manifest(),
                service_versions(
                    "cua",
                    agistack_cua_plugin::legacy_manifest(),
                    &self.runtime_profile,
                    &["0.3.2", "0.3.3", "0.3.4", "0.3.9", "0.4.0"],
                    agistack_cua_plugin::legacy_service_manifest,
                ),
                move || {
                    let mut cua = CuaFactory::new(path, ptc)
                        .with_device(load_device())
                        .with_hardware_arbiter(arbiter);
                    if let Some(attachments) = attachments {
                        // Only expose the write operation. The host assigns the attachment ID.
                        let save: CuaImageStore = Arc::new(move |session, mime, bytes| {
                            let filename = match mime {
                                "image/jpeg" => "screenshot.jpg",
                                _ => "screenshot.png",
                            };
                            attachments
                                .save_bytes(session, filename, mime, bytes)
                                .map(|meta| meta.id)
                        });
                        cua = cua.with_image_store(Some(save));
                    }

                    Arc::new(cua)
                },
            )?;
        }
        #[cfg(feature = "opensky")]
        {
            use agistack_opensky_plugin::{OpenskyFactory, OpenskyImageStore};
            let attachments = (self.runtime_profile == "desktop")
                .then(|| self.harness.attachments().cloned())
                .flatten();
            kernel.register_guest_adapter_with_contracts(
                agistack_opensky_plugin::legacy_manifest(),
                OpenskyFactory::service_contracts(),
                move || {
                    let mut opensky = OpenskyFactory::new();
                    if let Some(attachments) = attachments {
                        let save: OpenskyImageStore =
                            Arc::new(move |session, mime, bytes, epoch| {
                                let filename =
                                    agistack_harness::runtime::capture_filename(epoch, mime);
                                attachments
                                    .save_bytes(session, &filename, mime, bytes)
                                    .map(|meta| meta.id)
                            });
                        opensky = opensky.with_image_store(Some(save));
                    }
                    Arc::new(opensky)
                },
            )?;
        }
        #[cfg(feature = "bot")]
        kernel.register_guest_adapter_with_contracts(
            agistack_bot::legacy_manifest(),
            bot_service_contracts(&self.runtime_profile),
            || Arc::new(agistack_bot::BotFactory::default()),
        )?;
        #[cfg(feature = "bot-acp")]
        kernel.register_guest_adapter_with_contracts(
            agistack_bot_acp::legacy_bridge_manifest(),
            service_versions(
                "bot-acp",
                agistack_bot_acp::legacy_bridge_manifest(),
                &self.runtime_profile,
                &["0.2.1", "0.2.2"],
                agistack_bot_acp::legacy_service_manifest,
            ),
            || Arc::new(agistack_bot_acp::shared_factory()),
        )?;
        #[cfg(feature = "bot-agent-bridge")]
        kernel.register_guest_adapter_with_contracts(
            agistack_bot_agent_bridge::legacy_bridge_manifest(),
            service_versions(
                "bot-agent-bridge",
                agistack_bot_agent_bridge::legacy_bridge_manifest(),
                &self.runtime_profile,
                &["0.2.1", "0.2.2"],
                agistack_bot_agent_bridge::legacy_service_manifest,
            ),
            || Arc::new(agistack_bot_agent_bridge::shared_factory()),
        )?;
        #[cfg(feature = "mcp")]
        {
            let mcp_config_store = self.mcp_config_store;
            kernel.register_guest_adapter_with_contracts(
                agistack_mcp_plugin::legacy_manifest(),
                service_versions(
                    "mcp",
                    agistack_mcp_plugin::legacy_manifest(),
                    &self.runtime_profile,
                    &["0.3.5"],
                    agistack_mcp_plugin::legacy_service_manifest,
                ),
                move || {
                    let mut factory = agistack_mcp_plugin::McpClientFactory::new(
                        self.data_dir.join("mcp_servers.json"),
                    )
                    .with_device(load_device());
                    if let Some(store) = mcp_config_store {
                        factory = factory.with_config_store(store);
                    }
                    Arc::new(factory)
                },
            )?;
        }
        #[cfg(feature = "tools-workspace")]
        {
            let root = self.workspace_root.clone();
            kernel.register_guest_adapter_with_contracts(
                agistack_tools_workspace::legacy_tools_manifest(),
                vec![agistack_runtime::ServiceContractSpec::from_manifest(
                    "tools-workspace",
                    "1.0.0",
                    agistack_tools_workspace::legacy_tools_manifest(),
                )],
                move || {
                    Arc::new(
                        agistack_tools_workspace::WorkspaceToolsFactory::new(
                            Arc::new(workspace_sync::WorkspaceAdapter),
                            dev_workspace_registry::canonicalize_or_keep(&root),
                            self.default_sandbox_backend,
                            self.default_sandbox_mode,
                            self.default_allow_network,
                            self.default_timeout_ms,
                            self.default_docker_image,
                        )
                        .with_enforce_docker(self.enforce_docker_sandbox)
                        .with_docker_hardening(self.docker_hardening),
                    )
                },
            )?;
        }
        #[cfg(feature = "agent-runtime")]
        kernel.register_guest_adapter_with_contracts(
            agistack_agent_runtime::legacy_agent_manifest(),
            service_versions(
                "agent-runtime",
                agistack_agent_runtime::legacy_agent_manifest(),
                &self.runtime_profile,
                &[
                    "0.2.1", "0.2.2", "0.2.3", "0.2.4", "0.2.5", "0.2.6", "0.2.7", "0.3.0",
                    "0.3.1", "0.3.2", "0.3.3", "0.3.4", "0.3.5", "0.3.6", "0.3.7", "0.3.8",
                    "0.3.9", "0.3.10", "0.3.11", "0.3.12", "0.3.13", "0.3.14", "0.4.0",
                ],
                agistack_agent_runtime::legacy_service_manifest,
            ),
            move || {
                Arc::new(agistack_agent_runtime::AgentRuntimeFactory::new(
                    self.harness,
                    self.default_permission_preset,
                    Arc::new(workspace_sync::WorkspaceAdapter),
                ))
            },
        )?;
        #[cfg(feature = "llm-router")]
        register_llm_router_adapter(kernel, move || {
            Arc::new(agistack_llm_router::LlmRouterFactory::new(
                self.models_registry,
                self.image_resolver,
                self.default_provider,
                self.default_model,
                self.default_base_url,
            ))
        })?;
        #[cfg(feature = "dev-workspace")]
        if self.runtime_profile == "desktop" {
            kernel.register_guest_adapter_with_contracts(
                agistack_dev_workspace::build_manifest(),
                service_versions(
                    "dev-workspace",
                    agistack_dev_workspace::build_manifest(),
                    &self.runtime_profile,
                    &["0.2.2", "0.2.3"],
                    agistack_dev_workspace::legacy_service_manifest,
                ),
                move || {
                    Arc::new(agistack_dev_workspace::DevWorkspaceFactory::<
                        dev_workspace_registry::DesktopFolders,
                    >::new(self.workspace_root))
                },
            )?;
        }
        Ok(())
    }
}

/// Build the independent service contract revisions supported by this Host
/// binary from declaration metadata alone (without touching the `.wasm`
/// guest or forcing the lazy runtime adapter loader).
// Bind protocol revisions independently of the plugin package version. Older
// guests are accepted only with their original grants and exact legacy version.
#[cfg(any(
    feature = "agent-runtime",
    feature = "bot-acp",
    feature = "bot-agent-bridge",
    feature = "cloud-edge",
    feature = "cua",
    feature = "dev-workspace",
    feature = "mcp"
))]
fn service_versions(
    service: &str,
    current: agistack_runtime::PluginManifestV2,
    profile: &str,
    versions: &[&str],
    legacy: fn(&str, &str) -> Option<agistack_runtime::PluginManifestV2>,
) -> Vec<agistack_runtime::ServiceContractSpec> {
    use agistack_runtime::ServiceContractSpec;
    let current_version = match service {
        "cua" | "agent-runtime" => "1.2.0",
        _ => "1.0.0",
    };
    let mut result = vec![ServiceContractSpec::from_manifest(
        service,
        current_version,
        current.clone(),
    )];
    // Previous signed packages could only inspect a recorded permission.
    // Preserve their exact surface, never add a decision grant on upgrade.
    if matches!(service, "cua" | "agent-runtime") {
        let mut previous = current;
        previous
            .events
            .handles
            .retain(|e| e.topic != "cua.permission.review");
        previous
            .permissions
            .required
            .retain(|grant| !grant.ends_with(":cua.permission.review"));
        result.push(ServiceContractSpec::from_manifest(
            service, "1.1.0", previous,
        ));
    }
    for version in versions {
        if let Some(previous) = legacy(profile, version) {
            // 0.4.0 and 0.4.1 have the same original desktop authorization surface.
            result.push(match (service, *version) {
                ("cua" | "agent-runtime", "0.4.0") => {
                    ServiceContractSpec::from_manifest(service, "1.0.0", previous)
                        .with_legacy_versions(["0.4.0", "0.4.1"])
                }
                _ => ServiceContractSpec::from_manifest(service, *version, previous)
                    .with_legacy_versions([*version]),
            });
        }
    }
    result
}

#[cfg(feature = "bot")]
fn bot_service_contracts(profile: &str) -> Vec<agistack_runtime::ServiceContractSpec> {
    use agistack_runtime::PluginFactory;
    let factory = agistack_bot::BotFactory::default();
    let mut specs = vec![agistack_runtime::ServiceContractSpec::from_manifest(
        "bot",
        "2.1.0",
        agistack_bot::legacy_manifest(),
    )];
    for (contract_ver, sample_ver, legacy_vers) in [
        (
            "2.0.0",
            "0.3.7",
            &[
                "0.3.0", "0.3.1", "0.3.2", "0.3.3", "0.3.4", "0.3.5", "0.3.6", "0.3.7",
            ][..],
        ),
        ("1.1.0", "0.2.4", &["0.2.4"][..]),
        ("1.0.0", "0.2.3", &["0.2.1", "0.2.2", "0.2.3"][..]),
    ] {
        if let Some(legacy) = factory.legacy_guest_contract(profile, sample_ver) {
            specs.push(
                agistack_runtime::ServiceContractSpec::from_manifest("bot", contract_ver, legacy)
                    .with_legacy_versions(legacy_vers.iter().copied()),
            );
        }
    }
    specs
}

#[cfg(test)]
mod contract_tests;

/// Build the independent `cloud-sandbox` service contract revisions supported by
/// this Host binary from declaration metadata alone (without forcing the lazy
/// runtime adapter loader):
/// - `0.2.7`: Stage 5 scoped `/workspaces*` lifecycle, separated VM snapshots vs
///   external volume versions, audited superadmin recovery, and 3-phase safe delete.
/// - `0.2.6`: Shipped `desktop-0.4.0` Stage 2B CubeSandbox `durable_volume`
///   persistence mode without `/workspaces*` routes or permissions.
/// - `0.2.5`: Legacy pre-contract compatibility revision so already-published
///   `agistack.cloud-sandbox@0.2.5` packages remain loadable for rollback continuity.
#[cfg(feature = "cloud-sandbox")]
fn strip_post_026_cloud_sandbox_surface(manifest: &mut agistack_runtime::PluginManifestV2) {
    manifest.version = "0.2.6".into();
    manifest
        .permissions
        .required
        .retain(|cap| !cap.starts_with("route:register:/workspaces"));
    manifest
        .routes
        .retain(|route| !route.path.starts_with("/workspaces"));
}

#[cfg(feature = "cloud-sandbox")]
fn strip_post_025_cloud_sandbox_surface(manifest: &mut agistack_runtime::PluginManifestV2) {
    strip_post_026_cloud_sandbox_surface(manifest);
    manifest.version = "0.2.5".into();
    if let Some(defaults) = manifest.settings.defaults.as_object_mut() {
        defaults.remove("persistence_mode");
    }
}

#[cfg(feature = "cloud-sandbox")]
fn cloud_sandbox_service_contracts() -> Vec<agistack_runtime::ServiceContractSpec> {
    let current = agistack_cloud_sandbox::legacy_service_manifest();
    let mut compat_026 = current.clone();
    strip_post_026_cloud_sandbox_surface(&mut compat_026);
    let mut legacy_025 = current.clone();
    strip_post_025_cloud_sandbox_surface(&mut legacy_025);
    vec![
        agistack_runtime::ServiceContractSpec::from_manifest("cloud-sandbox", "0.2.7", current),
        agistack_runtime::ServiceContractSpec::from_manifest("cloud-sandbox", "0.2.6", compat_026),
        agistack_runtime::ServiceContractSpec::from_manifest("cloud-sandbox", "0.2.5", legacy_025)
            .with_legacy_versions(["0.2.5"]),
    ]
}

#[cfg(feature = "cloud-sandbox")]
fn register_cloud_sandbox_adapter(
    kernel: &HostKernel,
    load: impl FnOnce() -> Arc<dyn agistack_runtime::PluginFactory> + Send + Sync + 'static,
) -> RuntimeResult<()> {
    kernel.register_guest_adapter_with_contracts(
        agistack_cloud_sandbox::legacy_service_manifest(),
        cloud_sandbox_service_contracts(),
        load,
    )
}

/// Build the independent `llm-router` service contract revisions supported by
/// this Host binary from declaration metadata alone:
/// - `0.3.8`: Optional Realtime multimodal model slot routes (`GET`/`POST /realtime`)
///   and `llm.realtime.rebound` event publication.
/// - `0.3.7`: Legacy pre-realtime compatibility revision so already-published
///   `agistack.llm-router@0.3.7` packages remain loadable for rollback continuity.
#[cfg(feature = "llm-router")]
fn llm_router_service_contracts() -> Vec<agistack_runtime::ServiceContractSpec> {
    let current = agistack_llm_router::legacy_manifest();
    let mut legacy_037 = current.clone();
    legacy_037.version = "0.3.7".into();
    legacy_037.permissions.required.retain(|cap| {
        cap != "event:publish:llm.realtime.rebound" && cap != "route:register:/realtime"
    });
    legacy_037
        .events
        .publishes
        .retain(|ev| ev.topic != "llm.realtime.rebound");
    legacy_037.routes.retain(|r| r.path != "/realtime");
    vec![
        agistack_runtime::ServiceContractSpec::from_manifest("llm-router", "0.3.8", current),
        agistack_runtime::ServiceContractSpec::from_manifest("llm-router", "0.3.7", legacy_037)
            .with_legacy_versions(["0.3.7"]),
    ]
}

#[cfg(feature = "llm-router")]
fn register_llm_router_adapter(
    kernel: &HostKernel,
    load: impl FnOnce() -> Arc<dyn agistack_runtime::PluginFactory> + Send + Sync + 'static,
) -> RuntimeResult<()> {
    kernel.register_guest_adapter_with_contracts(
        agistack_llm_router::legacy_manifest(),
        llm_router_service_contracts(),
        load,
    )
}
