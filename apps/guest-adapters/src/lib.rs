//! Distribution-specific, opt-in ports. Nothing here publishes a plugin,
//! runs a scheduler or grants an installed package access to a service.
use std::path::PathBuf;
use std::sync::Arc;

use agistack_core::ports::{EmbeddingPort, GraphStore, MemoryRepository, VectorIndexPort};
use agistack_core::SandboxMode;
use agistack_desktop_control::DesktopHardwareArbiter;
use agistack_harness::{HarnessRuntime, StatePersistencePort};
use agistack_llm::{ImageBlobResolver, ModelsDevRegistry};
use agistack_orchestration_contracts::SchedulePersistencePort;
use agistack_ptc_wasm::WasmtimePtcRuntime;
use agistack_runtime::{HostKernel, RuntimeResult};
use agistack_sandbox_docker::DockerHardeningPolicy;

pub use agistack_cloud_edge_contracts::{
    DeviceTunnelFrame, DeviceTunnelRelayPort, RelayedTunnelFrame,
};
use agistack_core::ports::session_document::SessionDocumentPort;
use agistack_memory_graph_contracts::storage::{TenantGraphResolver, TenantMemoryResolver};

#[cfg(feature = "dev-workspace")]
mod dev_workspace;
#[cfg(feature = "mcp")]
mod mcp_kv;
#[cfg(feature = "mcp")]
use mcp_kv::ScopedStorageMcpConfigStore;
#[cfg(any(
    feature = "dev-workspace",
    feature = "agent-runtime",
    feature = "tools-workspace",
    feature = "skills-rules",
    feature = "workflows"
))]
pub mod dev_workspace_registry;
#[cfg(any(
    feature = "dev-workspace",
    feature = "agent-runtime",
    feature = "tools-workspace",
    feature = "skills-rules",
    feature = "workflows"
))]
pub mod workspace_sync;

#[cfg(feature = "memory-graph")]
pub mod memory_graph {
    pub use agistack_memory_graph_plugin::{MemoryGraphFactory, MEMORY_PLUGIN_ID};
}

#[cfg(feature = "cloud-sandbox")]
pub mod cloud_sandbox {
    pub use agistack_cloud_sandbox::{CloudSandboxFactory, CLOUD_SANDBOX_PLUGIN_ID};
}

pub const DUPLEX_ENDPOINT_SOURCES: &[(&str, &str)] = &[
    #[cfg(feature = "bot-acp")]
    (agistack_bot_acp::PLUGIN_ID, "AGISTACK_BOT_ACP_ENDPOINTS"),
];

/// Project-bound ports. Only the corresponding service can access each purpose.
#[derive(Clone)]
pub struct SessionDocuments {
    pub project: String,
    pub workflows: Arc<dyn SessionDocumentPort>,
    pub goals: Arc<dyn SessionDocumentPort>,
}

pub struct Resources {
    pub runtime_profile: String,
    pub workspace_root: PathBuf,
    pub data_dir: PathBuf,
    pub desktop_arbiter: Option<Arc<DesktopHardwareArbiter>>,
    pub harness: Arc<HarnessRuntime>,
    pub models_registry: Arc<ModelsDevRegistry>,
    pub ptc_runtime: Arc<WasmtimePtcRuntime>,
    pub memories: Arc<dyn MemoryRepository>,
    pub memory_resolver: Option<Arc<dyn TenantMemoryResolver>>,
    pub graph: Arc<dyn GraphStore>,
    pub graph_resolver: Option<Arc<dyn TenantGraphResolver>>,
    pub vectors: Option<Arc<dyn VectorIndexPort>>,
    pub embedder: Option<Arc<dyn EmbeddingPort>>,
    pub image_resolver: Option<Arc<dyn ImageBlobResolver>>,
    pub legacy_plans: Arc<dyn SessionDocumentPort>,
    pub legacy_todos: Arc<dyn SessionDocumentPort>,
    pub session_documents: Option<SessionDocuments>,
    pub state_persistence: Arc<dyn StatePersistencePort>,
    pub schedule_ledger: Arc<dyn agistack_runtime::journal::AggregateLedger>,
    pub schedule_persistence: Arc<dyn SchedulePersistencePort>,
    pub tunnel_relay: Option<Arc<dyn DeviceTunnelRelayPort>>,
    pub sandbox_quota: Option<Arc<dyn agistack_sandbox_provider::SandboxQuotaPort>>,
    pub workspace_coordinator:
        Option<Arc<dyn agistack_sandbox_provider::WorkspaceCoordinationPort>>,
    pub mcp_kv_storage: Option<Arc<dyn agistack_runtime::ScopedStoragePort>>,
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
        // A distribution with no native continuations supports standalone guests.
        let _ = kernel;
        // Contract discovery must never open a device or inspect its latches.
        // The first loaded adapter restores them before either can send input.
        #[cfg(any(feature = "cua", feature = "mcp"))]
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
        #[cfg(feature = "cloud-edge")]
        {
            let profile = self.runtime_profile.clone();
            let tunnel_relay = self.tunnel_relay;
            kernel.register_guest_adapter(agistack_cloud_edge::manifest(), move || {
                let factory = agistack_cloud_edge::CloudEdgeFactory::new(profile);
                Arc::new(match tunnel_relay {
                    Some(relay) => factory.with_tunnel_relay(relay),
                    None => factory,
                })
            })?;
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
                agistack_cua_plugin::manifest(),
                service_versions(
                    "cua",
                    agistack_cua_plugin::manifest(),
                    &self.runtime_profile,
                    &["0.3.2", "0.3.3", "0.3.4", "0.3.9"],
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
            kernel.register_guest_adapter(agistack_opensky_plugin::manifest(), move || {
                let mut opensky = OpenskyFactory::new();
                if let Some(attachments) = attachments {
                    let save: OpenskyImageStore = Arc::new(move |session, mime, bytes| {
                        let filename = match mime {
                            "image/jpeg" => "opensky-screenshot.jpg",
                            _ => "opensky-screenshot.png",
                        };
                        attachments
                            .save_bytes(session, filename, mime, bytes)
                            .map(|meta| meta.id)
                    });
                    opensky = opensky.with_image_store(Some(save));
                }
                Arc::new(opensky)
            })?;
        }
        #[cfg(feature = "bot")]
        kernel.register_guest_adapter_with_contracts(
            agistack_bot::manifest(),
            bot_service_contracts(&self.runtime_profile),
            || Arc::new(agistack_bot::BotFactory::default()),
        )?;
        #[cfg(feature = "bot-acp")]
        kernel.register_guest_adapter(agistack_bot_acp::manifest(), || {
            Arc::new(agistack_bot_acp::shared_factory())
        })?;
        #[cfg(feature = "bot-agent-bridge")]
        kernel.register_guest_adapter(agistack_bot_agent_bridge::manifest(), || {
            Arc::new(agistack_bot_agent_bridge::shared_factory())
        })?;
        #[cfg(feature = "legacy-plans")]
        kernel.register_guest_adapter(
            agistack_plan_todo::PlanTodoPlugin::build_manifest(),
            move || {
                Arc::new(agistack_plan_todo::PlanTodoFactory::with_documents(
                    self.legacy_plans,
                    self.legacy_todos,
                ))
            },
        )?;
        #[cfg(feature = "orchestration")]
        {
            let goals = self
                .session_documents
                .as_ref()
                .map(|docs| docs.goals.clone());
            let storage = self.state_persistence.clone();
            kernel.register_guest_adapter_with_contracts(
                agistack_orchestration_plugin::manifest(),
                service_versions(
                    "orchestration",
                    agistack_orchestration_plugin::manifest(),
                    &self.runtime_profile,
                    &[
                        "0.2.1", "0.2.2", "0.3.0", "0.3.1", "0.3.2", "0.3.3", "0.3.4", "0.3.5",
                        "0.3.6", "0.3.7", "0.3.8",
                    ],
                    agistack_orchestration_plugin::legacy_service_manifest,
                ),
                move || {
                    use agistack_orchestration_plugin::OrchestrationFactory;
                    let scheduler = Some(self.schedule_persistence);
                    let factory = match goals {
                        Some(port) => OrchestrationFactory::with_documents(port, scheduler),
                        None => OrchestrationFactory::new(
                            Some(agistack_harness::state_ports::goal_storage(storage)),
                            scheduler,
                        ),
                    };
                    Arc::new(factory.with_ledger(self.schedule_ledger))
                },
            )?;
        }
        #[cfg(feature = "workflows")]
        {
            let root = self.workspace_root.clone();
            let documents = self.session_documents.map(|d| (d.project, d.workflows));
            kernel.register_guest_adapter(agistack_workflows_plugin::manifest(), move || {
                let factory = agistack_workflows_plugin::WorkflowsFactory::new(
                    dev_workspace_registry::canonicalize_or_keep(&root),
                    Arc::new(workspace_sync::WorkspaceAdapter),
                    Some(agistack_harness::state_ports::workflow_storage(
                        self.state_persistence,
                    )),
                );
                Arc::new(match documents {
                    Some((project, port)) => factory.with_session_documents(project, port),
                    None => factory,
                })
            })?;
        }
        #[cfg(feature = "memory-graph")]
        kernel.register_guest_adapter(agistack_memory_graph_plugin::manifest(), move || {
            let mut factory = agistack_memory_graph_plugin::MemoryGraphFactory::new(
                self.memories,
                self.graph,
                self.vectors,
                self.embedder,
            );
            if let Some(resolver) = self.memory_resolver {
                factory = factory.with_memory_resolver(resolver);
            }
            if let Some(graph_resolver) = self.graph_resolver {
                factory = factory.with_graph_resolver(graph_resolver);
            }
            Arc::new(factory)
        })?;
        #[cfg(feature = "ptc-wasm")]
        kernel.register_guest_adapter(agistack_ptc_wasm_plugin::manifest(), move || {
            Arc::new(agistack_ptc_wasm_plugin::PtcWasmFactory::new(
                self.ptc_runtime,
            ))
        })?;
        #[cfg(feature = "mcp")]
        {
            let mcp_kv_storage = self.mcp_kv_storage;
            kernel.register_guest_adapter_with_contracts(
                agistack_mcp_plugin::manifest(),
                service_versions(
                    "mcp",
                    agistack_mcp_plugin::manifest(),
                    &self.runtime_profile,
                    &["0.3.5"],
                    agistack_mcp_plugin::legacy_service_manifest,
                ),
                move || {
                    let mut factory = agistack_mcp_plugin::McpClientFactory::new(
                        self.data_dir.join("mcp_servers.json"),
                    )
                    .with_device(load_device());
                    if let Some(storage) = mcp_kv_storage {
                        factory = factory
                            .with_config_store(Arc::new(ScopedStorageMcpConfigStore { storage }));
                    }
                    Arc::new(factory)
                },
            )?;
        }
        #[cfg(feature = "skills-rules")]
        {
            let root = self.workspace_root.clone();
            kernel.register_guest_adapter(agistack_skills_rules_plugin::manifest(), move || {
                Arc::new(agistack_skills_rules_plugin::SkillsRulesFactory::new(
                    dev_workspace_registry::canonicalize_or_keep(&root),
                    Arc::new(workspace_sync::WorkspaceAdapter),
                ))
            })?;
        }
        #[cfg(feature = "tools-workspace")]
        {
            let root = self.workspace_root.clone();
            kernel.register_guest_adapter(agistack_tools_workspace::manifest(), move || {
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
            })?;
        }
        #[cfg(feature = "agent-runtime")]
        kernel.register_guest_adapter_with_contracts(
            agistack_agent_runtime::manifest(),
            service_versions(
                "agent-runtime",
                agistack_agent_runtime::manifest(),
                &self.runtime_profile,
                &[
                    "0.2.1", "0.2.2", "0.2.3", "0.2.4", "0.2.5", "0.2.6", "0.2.7", "0.3.0",
                    "0.3.1", "0.3.2", "0.3.3", "0.3.4", "0.3.5", "0.3.6", "0.3.7", "0.3.8",
                    "0.3.9", "0.3.10", "0.3.11", "0.3.12", "0.3.13", "0.3.14",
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
            kernel.register_guest_adapter(agistack_dev_workspace::build_manifest(), move || {
                Arc::new(agistack_dev_workspace::DevWorkspaceFactory::<
                    dev_workspace_registry::DesktopFolders,
                >::new(self.workspace_root))
            })?;
        }
        Ok(())
    }
}

/// Build the independent Bot service contract revisions supported by this Host
/// binary from declaration metadata alone (without touching the Bot `.wasm`
/// guest or forcing the lazy runtime adapter loader).
// Bind protocol revisions independently of the plugin package version. Older
// guests are accepted only with their original grants and exact legacy version.
#[cfg(any(
    feature = "agent-runtime",
    feature = "mcp",
    feature = "cua",
    feature = "orchestration"
))]
fn service_versions(
    service: &str,
    current: agistack_runtime::PluginManifestV2,
    profile: &str,
    versions: &[&str],
    legacy: fn(&str, &str) -> Option<agistack_runtime::PluginManifestV2>,
) -> Vec<agistack_runtime::ServiceContractSpec> {
    use agistack_runtime::ServiceContractSpec;
    let mut result = vec![ServiceContractSpec::from_manifest(
        service, "1.0.0", current,
    )];
    for version in versions {
        if let Some(previous) = legacy(profile, version) {
            result.push(
                ServiceContractSpec::from_manifest(service, *version, previous)
                    .with_legacy_versions([*version]),
            );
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
        agistack_bot::manifest(),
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

#[cfg(all(test, feature = "bot"))]
mod bot_contract_tests {
    use super::*;
    use agistack_runtime::PluginFactory;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn host_kernel_advertises_all_bot_contract_revisions_lazily() {
        let kernel = HostKernel::new("desktop");
        let loads = Arc::new(AtomicUsize::new(0));
        let loads_cb = loads.clone();
        kernel
            .register_guest_adapter_with_contracts(
                agistack_bot::manifest(),
                bot_service_contracts("desktop"),
                move || {
                    loads_cb.fetch_add(1, Ordering::SeqCst);
                    Arc::new(agistack_bot::BotFactory::default())
                },
            )
            .unwrap();
        let summaries = kernel.service_contract_summaries();
        let versions: Vec<&str> = summaries["bot"]
            .iter()
            .map(|s| s.contract_version.as_str())
            .collect();
        assert_eq!(versions, vec!["2.1.0", "2.0.0", "1.1.0", "1.0.0"]);

        // Undeclared pre-contract 0.3.7 passes, undeclared unknown 0.3.8 fails,
        // and explicit service_contracts.bot = "^2.0.0" on 0.3.8 passes — all lazily.
        let v037 = agistack_bot::BotFactory::default()
            .legacy_guest_contract("desktop", "0.3.7")
            .unwrap();
        kernel.preflight_guest_service(&v037).unwrap();
        let mut v038 = v037.clone();
        v038.version = "0.3.8".into();
        assert!(kernel.preflight_guest_service(&v038).is_err());
        let mut explicit_20 = agistack_runtime::CompatibilityContracts::default();
        explicit_20
            .service_contracts
            .insert("bot".into(), "^2.0.0".into());
        kernel
            .preflight_guest_service_with_contracts(&v038, &explicit_20)
            .unwrap();
        assert_eq!(loads.load(Ordering::SeqCst), 0);

        // Recording verified explicit contracts preserves runtime service lookups
        // (`retains_policy`, `policy_journal`) for 0.3.8 without weakening
        // undeclared `preflight_guest_service(&v038)` or allowing tampering.
        kernel
            .record_verified_package_contracts(&v038, &explicit_20)
            .unwrap();
        assert_eq!(loads.load(Ordering::SeqCst), 0);
        assert!(kernel.preflight_guest_service(&v038).is_err());
        assert!(kernel.retains_policy(&v038).is_ok());
        assert!(kernel.policy_journal(&v038).is_ok());
        assert_eq!(loads.load(Ordering::SeqCst), 1);

        let mut tampered_038 = v038.clone();
        tampered_038
            .permissions
            .required
            .push("sandbox:exec".into());
        assert!(kernel.retains_policy(&tampered_038).is_err());
    }
}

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
    let current = agistack_cloud_sandbox::manifest();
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
        agistack_cloud_sandbox::manifest(),
        cloud_sandbox_service_contracts(),
        load,
    )
}

#[cfg(all(test, feature = "cloud-sandbox"))]
mod cloud_sandbox_contract_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn req_contract(range: &str) -> agistack_runtime::CompatibilityContracts {
        let mut c = agistack_runtime::CompatibilityContracts::default();
        c.service_contracts
            .insert("cloud-sandbox".into(), range.into());
        c
    }

    #[test]
    fn host_kernel_advertises_cloud_sandbox_027_026_and_legacy_025_lazily() {
        let kernel = HostKernel::new("desktop");
        let loads = Arc::new(AtomicUsize::new(0));
        let loads_cb = loads.clone();
        register_cloud_sandbox_adapter(&kernel, move || {
            loads_cb.fetch_add(1, Ordering::SeqCst);
            Arc::new(agistack_cloud_sandbox::CloudSandboxFactory::new(
                "agistack/execd:latest",
                DockerHardeningPolicy::default(),
            ))
        })
        .unwrap();

        let summaries = kernel.service_contract_summaries();
        let versions: Vec<&str> = summaries["cloud-sandbox"]
            .iter()
            .map(|s| s.contract_version.as_str())
            .collect();
        assert_eq!(versions, vec!["0.2.7", "0.2.6", "0.2.5"]);
        assert_eq!(summaries["cloud-sandbox"][2].legacy_versions, vec!["0.2.5"]);

        let current = agistack_cloud_sandbox::manifest();
        let mut compat_026 = current.clone();
        strip_post_026_cloud_sandbox_surface(&mut compat_026);
        let mut legacy_025 = current.clone();
        strip_post_025_cloud_sandbox_surface(&mut legacy_025);

        // New Host lazily accepts 0.2.7, immutable 0.2.6, and published legacy 0.2.5.
        kernel
            .preflight_guest_service_with_contracts(&current, &req_contract("^0.2.7"))
            .unwrap();
        kernel
            .preflight_guest_service_with_contracts(&compat_026, &req_contract("^0.2.6"))
            .unwrap();
        kernel.preflight_guest_service(&legacy_025).unwrap();

        // Higher contract requirement and tampered permissions fail closed.
        assert!(kernel
            .preflight_guest_service_with_contracts(&current, &req_contract("^0.2.8"))
            .is_err());
        let mut tampered = current.clone();
        tampered.permissions.required.push("sandbox:exec".into());
        assert!(kernel
            .preflight_guest_service_with_contracts(&tampered, &req_contract("^0.2.7"))
            .is_err());
        assert_eq!(loads.load(Ordering::SeqCst), 0);

        // Shipped desktop-0.4.0 Host advertising only ["0.2.6", "0.2.5"] rejects ^0.2.7 fail-closed.
        let host_026 = HostKernel::new("desktop");
        host_026
            .register_guest_adapter_with_contracts(
                compat_026.clone(),
                vec![
                    agistack_runtime::ServiceContractSpec::from_manifest(
                        "cloud-sandbox",
                        "0.2.6",
                        compat_026.clone(),
                    ),
                    agistack_runtime::ServiceContractSpec::from_manifest(
                        "cloud-sandbox",
                        "0.2.5",
                        legacy_025.clone(),
                    )
                    .with_legacy_versions(["0.2.5"]),
                ],
                || {
                    Arc::new(agistack_cloud_sandbox::CloudSandboxFactory::new(
                        "agistack/execd:latest",
                        DockerHardeningPolicy::default(),
                    ))
                },
            )
            .unwrap();
        assert!(host_026
            .preflight_guest_service_with_contracts(&current, &req_contract("^0.2.7"))
            .is_err());
        host_026
            .preflight_guest_service_with_contracts(&compat_026, &req_contract("^0.2.6"))
            .unwrap();
    }
}

/// Build the independent `llm-router` service contract revisions supported by
/// this Host binary from declaration metadata alone:
/// - `0.3.8`: Optional Realtime multimodal model slot routes (`GET`/`POST /realtime`)
///   and `llm.realtime.rebound` event publication.
/// - `0.3.7`: Legacy pre-realtime compatibility revision so already-published
///   `agistack.llm-router@0.3.7` packages remain loadable for rollback continuity.
#[cfg(feature = "llm-router")]
fn llm_router_service_contracts() -> Vec<agistack_runtime::ServiceContractSpec> {
    let current = agistack_llm_router::manifest();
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
        agistack_llm_router::manifest(),
        llm_router_service_contracts(),
        load,
    )
}

#[cfg(all(test, feature = "llm-router"))]
mod llm_router_contract_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn host_kernel_advertises_llm_router_038_and_legacy_037_lazily() {
        let kernel = HostKernel::new("desktop");
        let loads = Arc::new(AtomicUsize::new(0));
        let loads_cb = loads.clone();
        register_llm_router_adapter(&kernel, move || {
            loads_cb.fetch_add(1, Ordering::SeqCst);
            Arc::new(agistack_llm_router::LlmRouterFactory::new(
                Arc::new(ModelsDevRegistry::new(None, None)),
                None,
                "local".into(),
                "echo".into(),
                String::new(),
            ))
        })
        .unwrap();

        let summaries = kernel.service_contract_summaries();
        let versions: Vec<&str> = summaries["llm-router"]
            .iter()
            .map(|s| s.contract_version.as_str())
            .collect();
        assert_eq!(versions, vec!["0.3.8", "0.3.7"]);
        assert_eq!(summaries["llm-router"][1].legacy_versions, vec!["0.3.7"]);

        let current = agistack_llm_router::manifest();
        let mut req_038 = agistack_runtime::CompatibilityContracts::default();
        req_038
            .service_contracts
            .insert("llm-router".into(), "^0.3.8".into());
        kernel
            .preflight_guest_service_with_contracts(&current, &req_038)
            .unwrap();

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
        kernel.preflight_guest_service(&legacy_037).unwrap();

        let mut req_039 = agistack_runtime::CompatibilityContracts::default();
        req_039
            .service_contracts
            .insert("llm-router".into(), "^0.3.9".into());
        assert!(kernel
            .preflight_guest_service_with_contracts(&current, &req_039)
            .is_err());
        assert_eq!(loads.load(Ordering::SeqCst), 0);
    }
}
