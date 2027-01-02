//! Zero-privilege Host Kernel and `ZeroPrivilegePlugin` lifecycle (`wasm32-clean`).
//!
//! Every plugin in AGI Stack -- whether pre-installed `native_module` or external
//! `wasm_js` / `mcp` / `declarative` -- activates through [`ZeroPrivilegePlugin`]
//! and receives ONLY a [`ScopedHostApi`] handle bound to its own `plugin_id`,
//! `EffectStack`, and Fail-Closed [`PermissionGrantTable`] grants.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, RwLock};

mod adapter;
mod capabilities;
mod desktop;
mod lifecycle;
mod owners;
mod policy_runs;
pub(crate) mod resources;
use crate::registry::Registry;
use adapter::ZeroPrivilegeFiberAdapter;
pub(crate) use lifecycle::release_retired;
pub use lifecycle::{LifecycleBatch, LifecycleView};
pub use policy_runs::PolicyRunGuard;
pub use resources::ResourceHandler;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::context::{Context, Fiber, RuntimeError, RuntimeResult};
use crate::event_bus::{EventEnvelope, HostEventBus};
use crate::manifest::PluginManifestV2;
use crate::routes::HostRouteRegistry;
use crate::security::{PermissionGrantTable, PrincipalContext};
use crate::ws_routes::{HostWsRouteRegistry, ScopedWsPort};
use crate::{EffectStack, EffectState, ScopePath};

pub use crate::host_ports::{
    DesktopAudioFrame, DesktopAudioOpenRequest, DesktopAudioRequest, DesktopAudioResponse,
    DesktopAudioStream, DesktopBrowserRequest, DesktopBrowserResponse, DesktopConsentProposal,
    DesktopConsentVerdict, DesktopHotkeyBinding, DesktopInputRequest, DesktopInputResponse,
    DesktopInspectRequest, DesktopInspectResponse, DesktopLeaseScope, DesktopMouseButton,
    DesktopOverlayBadge, DesktopOverlayPrimitive, DesktopSurfaceRequest, DesktopSurfaceResponse,
    HostModelBinding, HostModelMetadata, HostRealtimeModelBinding, HostRealtimeModelMetadata,
    HostSandboxProviderBinding, HostSandboxProviderMetadata, InMemoryScopedStorage,
    SandboxAvailability, SandboxExecRequest, SandboxExecResult, SandboxFsEntry, SandboxFsOp,
    SandboxFsRequest, SandboxFsResult, ScopedDesktopPort, ScopedSandboxPort, ScopedSecretPort,
    ScopedStoragePort, MAX_DESKTOP_HUD_TRANSCRIPT_CHARS, MAX_DESKTOP_OVERLAY_BADGES,
    MAX_DESKTOP_OVERLAY_PRIMITIVES,
};
pub use crate::scoped_api::ScopedHostApi;

#[derive(Clone)]
pub(super) struct ActiveManifestEntry {
    pub(super) registration_id: u64,
    pub(super) manifest: PluginManifestV2,
}

/// Unified Host Microkernel owning strictly the 5 Host responsibilities:
/// 1. Plugin lifecycle (`Context` fibers + `EffectStack` + active manifests)
/// 2. Event-driven IPC & event management (`HostEventBus`)
/// 3. Dynamic route & WebSocket registration (`HostRouteRegistry` + `HostWsRouteRegistry`)
/// 4. Security, permissions, scoped secrets & sandbox primitives (`PermissionGrantTable`)
/// 5. UI & settings assembly metadata (`active_manifests` + `SettingsRegistry`)
#[derive(Clone)]
pub struct HostKernel {
    pub(crate) services: crate::scoped_api::service::Services,
    resource_ports: resources::Ports,
    scope: ScopePath,
    lifecycle: Arc<Mutex<Option<lifecycle::Pending>>>,
    policy_runs: policy_runs::Admissions,
    context: Context,
    events: HostEventBus,
    routes: HostRouteRegistry,
    ws_routes: HostWsRouteRegistry,
    permissions: PermissionGrantTable,
    active_manifests: Arc<Registry<crate::families::OwnerTable<ActiveManifestEntry>>>,
    next_manifest_id: Arc<AtomicU64>,
    next_generation: Arc<AtomicU64>,
    secrets: Arc<RwLock<Option<Arc<dyn ScopedSecretPort>>>>,
    storage: Arc<RwLock<Arc<dyn ScopedStoragePort>>>,
    pub(crate) session_artifacts: Arc<std::sync::OnceLock<Arc<dyn crate::SessionArtifactPort>>>,
    pub(crate) journal: crate::journal::JournalPorts,
    pub(crate) timer: Arc<RwLock<Option<Arc<dyn crate::ScopedTimerPort>>>>,
    pub(crate) plugin_assets: Arc<RwLock<Option<Arc<dyn crate::PluginAssetMountPort>>>>,
    sandbox: Arc<RwLock<Option<Arc<dyn ScopedSandboxPort>>>>,
    desktop: Arc<RwLock<Option<Arc<dyn ScopedDesktopPort>>>>,
    active_model: Arc<Registry<Option<HostModelBinding>>>,
    active_realtime_model: Arc<Registry<Option<HostRealtimeModelBinding>>>,
    active_sandbox_provider: Arc<Registry<Option<HostSandboxProviderBinding>>>,
    pub(crate) settings_default_overlays: Arc<RwLock<BTreeMap<String, Value>>>,
    pub(crate) host_capabilities: Arc<RwLock<BTreeSet<String>>>,
    pub(crate) verified_package_contracts: VerifiedContractsMap,
    boot_id: Arc<RwLock<String>>,
}

static NEXT_KERNEL_BOOT_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) type VerifiedContractsMap =
    Arc<RwLock<BTreeMap<(String, String, String), crate::CompatibilityContracts>>>;

impl std::fmt::Debug for HostKernel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostKernel")
            .field("label", &self.context.label())
            .field("events", &self.events)
            .field("routes", &self.routes)
            .field("ws_routes", &self.ws_routes)
            .field("permissions", &self.permissions)
            .finish()
    }
}

impl HostKernel {
    pub fn new(label: impl Into<String>) -> Self {
        Self::from_context(Context::root(label))
    }

    pub fn from_context(context: Context) -> Self {
        let active_model = Arc::new(Registry::default());
        let mut events = HostEventBus::new();
        events.model_source = Arc::downgrade(&active_model);
        let permissions = PermissionGrantTable::new();
        let _ = events.execution_grants.set(permissions.clone());
        Self {
            services: Default::default(),
            resource_ports: Default::default(),
            scope: ScopePath::Global,
            lifecycle: Default::default(),
            policy_runs: Default::default(),
            context,
            events,
            routes: HostRouteRegistry::new(),
            ws_routes: HostWsRouteRegistry::new(),
            permissions,
            active_manifests: Default::default(),
            next_manifest_id: Default::default(),
            next_generation: Default::default(),
            secrets: Arc::new(RwLock::new(None)),
            storage: Arc::new(RwLock::new(Arc::new(InMemoryScopedStorage::new()))),
            session_artifacts: Default::default(),
            journal: Default::default(),
            timer: Arc::new(RwLock::new(None)),
            plugin_assets: Arc::new(RwLock::new(None)),
            sandbox: Arc::new(RwLock::new(None)),
            desktop: Arc::new(RwLock::new(None)),
            active_model,
            active_realtime_model: Default::default(),
            active_sandbox_provider: Default::default(),
            settings_default_overlays: Arc::new(RwLock::new(BTreeMap::new())),
            host_capabilities: Arc::new(RwLock::new(BTreeSet::from([
                "activation:on_tool".to_owned(),
                // Signed sandbox UI bindings. Packages that no longer expose
                // their legacy entry must require this host capability.
                "ui:binding:v1".to_owned(),
                "package:automations-v1".to_owned(),
                "execution:process".to_owned(),
                "execution:process:v2".to_owned(),
                "wasm_abi:journal:v1".to_owned(),
                crate::CAP_WASM_ABI_INTERVAL_V1.to_owned(),
                crate::CAP_WASM_ABI_SHARED_CATALOG_V1.to_owned(),
                crate::CAP_WASM_ABI_POLICY_RETENTION_V1.to_owned(),
            ]))),
            verified_package_contracts: Arc::new(RwLock::new(BTreeMap::new())),
            boot_id: Arc::new(RwLock::new(format!(
                "kernel-{}",
                NEXT_KERNEL_BOOT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ))),
        }
    }

    pub fn boot_id(&self) -> String {
        self.boot_id.read().map(|g| g.clone()).unwrap_or_default()
    }
    pub fn set_boot_id(&self, id: impl Into<String>) {
        if let Ok(mut g) = self.boot_id.write() {
            *g = id.into();
        }
    }

    /// Return the active execution activation identifier for `plugin_id` in the
    /// current execution binding (if mounted).
    pub fn execution_activation(&self, plugin_id: &str) -> Option<u64> {
        self.events.activation(self, plugin_id).map(|(id, _)| id)
    }

    /// Register a synchronous disposal callback bound to `plugin_id`'s exact
    /// activation `EffectStack`.
    pub fn on_activation_dispose(
        &self,
        plugin_id: &str,
        activation: u64,
        callback: impl FnOnce() + Send + 'static,
    ) -> RuntimeResult<()> {
        self.events
            .activation(self, plugin_id)
            .filter(|(id, _)| *id == activation)
            .and_then(|(_, effects)| effects.try_push_sync(callback))
            .map(|_| ())
            .ok_or_else(|| RuntimeError::Other("activation no longer available".into()))
    }

    /// Overlay non-secret default settings for `plugin_id` (used for host env seeding
    /// before plugin installation/activation without modifying plugin manifests).
    pub fn set_plugin_default_settings_overlay(
        &self,
        plugin_id: impl Into<String>,
        overlay: Value,
    ) {
        if !overlay.is_object() {
            return;
        }
        if let Ok(mut guard) = self.settings_default_overlays.write() {
            let entry = guard
                .entry(plugin_id.into())
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
            crate::merge_json_overlay(entry, &overlay);
        }
    }

    pub fn scope(&self) -> &ScopePath {
        &self.scope
    }

    /// Create one authenticated child layer. Share the event bus, but never
    /// inherit grants, credentials, model handles, storage or public routes.
    /// The host may explicitly attach ports appropriate to the child.
    pub async fn open_scope(&self, scope: ScopePath) -> RuntimeResult<Self> {
        scope.validate().map_err(RuntimeError::Other)?;
        if scope.ancestors().get(1) != Some(&self.scope) {
            return Err(RuntimeError::Other("scope is not a direct child".into()));
        }
        let effects = EffectStack::new();
        let settings = self.context.settings().fork(scope.clone(), &effects)?;
        let context = Context::with_settings(self.context.label(), settings, effects.clone());
        let cleanup = effects.clone();
        let Some(handle) = self.context.effects().try_push_async(move || async move {
            cleanup.dispose().await;
        }) else {
            effects.dispose().await;
            return Err(RuntimeError::Other("parent scope has been disposed".into()));
        };
        effects.push_sync(move || {
            handle.unlink();
        });
        let mut child = Self::from_context(context);
        child.scope = scope;
        child.events = self.events.clone();
        Ok(child)
    }

    pub fn context(&self) -> &Context {
        &self.context
    }

    pub fn events(&self) -> &HostEventBus {
        &self.events
    }

    pub fn routes(&self) -> &HostRouteRegistry {
        &self.routes
    }

    pub fn ws_routes(&self) -> &HostWsRouteRegistry {
        &self.ws_routes
    }

    pub fn ws_port(&self) -> &dyn ScopedWsPort {
        &self.ws_routes
    }

    pub fn permissions(&self) -> &PermissionGrantTable {
        &self.permissions
    }

    pub fn attach_secret_port(&self, port: Arc<dyn ScopedSecretPort>) {
        if let Ok(mut guard) = self.secrets.write() {
            *guard = Some(port);
        }
    }

    pub fn secret_port(&self) -> Option<Arc<dyn ScopedSecretPort>> {
        self.secrets.read().ok().and_then(|g| g.clone())
    }

    pub async fn get_plugin_secret(
        &self,
        tenant_id: &str,
        plugin_id: &str,
        key: &str,
    ) -> RuntimeResult<Option<String>> {
        let port = self
            .secret_port()
            .ok_or_else(|| RuntimeError::Other("host secret vault is not attached".into()))?;
        port.get_secret(tenant_id, plugin_id, key).await
    }

    pub async fn set_plugin_secret(
        &self,
        tenant_id: &str,
        plugin_id: &str,
        key: &str,
        value: &str,
    ) -> RuntimeResult<()> {
        let port = self
            .secret_port()
            .ok_or_else(|| RuntimeError::Other("host secret vault is not attached".into()))?;
        port.set_secret(tenant_id, plugin_id, key, value).await
    }

    pub async fn delete_plugin_secret(
        &self,
        tenant_id: &str,
        plugin_id: &str,
        key: &str,
    ) -> RuntimeResult<bool> {
        let port = self
            .secret_port()
            .ok_or_else(|| RuntimeError::Other("host secret vault is not attached".into()))?;
        port.delete_secret(tenant_id, plugin_id, key).await
    }

    pub fn attach_storage_port(&self, port: Arc<dyn ScopedStoragePort>) {
        if let Ok(mut guard) = self.storage.write() {
            *guard = port;
        }
    }

    pub fn storage_port(&self) -> RuntimeResult<Arc<dyn ScopedStoragePort>> {
        self.storage
            .read()
            .map(|g| Arc::clone(&g))
            .map_err(|_| RuntimeError::Other("storage lock poisoned".into()))
    }

    pub fn attach_sandbox_port(&self, port: Arc<dyn ScopedSandboxPort>) {
        if let Ok(mut guard) = self.sandbox.write() {
            *guard = Some(port);
        }
    }

    pub(crate) fn sandbox_port(&self) -> Option<Arc<dyn ScopedSandboxPort>> {
        self.sandbox.read().ok().and_then(|g| g.clone())
    }

    pub(crate) fn set_active_model(
        &self,
        effects: &crate::effect::EffectStack,
        mut binding: HostModelBinding,
    ) -> RuntimeResult<()> {
        let mut guard = self
            .active_model
            .write()
            .map_err(|_| RuntimeError::Other("active model lock poisoned".into()))?;
        if effects.state() != crate::effect::EffectState::Active {
            return Err(RuntimeError::Other(format!(
                "plugin '{}' is disposing or disposed; cannot bind active model",
                binding.metadata.owner_plugin
            )));
        }
        binding.admissions = effects.admissions.clone();
        *guard = Some(binding);
        Ok(())
    }

    pub(crate) fn active_model_binding(&self) -> Option<HostModelBinding> {
        self.active_model.read().ok().and_then(|g| g.clone())
    }

    /// Return metadata for the currently bound active model (without exposing handle internals).
    pub fn active_model_metadata(&self) -> Option<HostModelMetadata> {
        self.active_model
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(|b| b.metadata.clone()))
    }

    /// Return both metadata and downcast handle for the currently bound active model.
    pub fn active_model_handle<T: Send + Sync + 'static>(
        &self,
    ) -> Option<(HostModelMetadata, Arc<T>)> {
        let binding = self.active_model_binding()?;
        let typed = binding.downcast::<T>()?;
        Some((binding.metadata, typed))
    }

    /// Resolves the binding admitted with this turn. Revocations always
    /// consult live authority, even while an older stream is draining.
    pub fn execution_model_handle<T: Send + Sync + 'static>(
        &self,
    ) -> Option<(HostModelMetadata, crate::host_ports::AdmittedModel<T>)> {
        if self.scope != ScopePath::Global {
            return None;
        }
        let binding = self
            .events
            .execution_model()
            .unwrap_or_else(|| self.active_model_binding())?;
        let tenant = self.events.execution_tenant().unwrap_or_else(|| "*".into());
        self.permissions
            .check_plugin_capability(&binding.metadata.owner_plugin, &tenant, "llm:bind")
            .ok()?;
        let model =
            crate::host_ports::AdmittedModel::new(binding.downcast::<T>()?, &binding.admissions)
                .ok()?;
        Some((binding.metadata, model))
    }

    /// Clear the active model binding if it is owned by `plugin_id`.
    pub fn clear_active_model_if_owner(&self, plugin_id: &str) {
        if let Ok(mut guard) = self.active_model.write() {
            if guard
                .as_ref()
                .is_some_and(|binding| binding.metadata.owner_plugin == plugin_id)
            {
                *guard = None;
            }
        }
    }

    pub(crate) fn set_active_sandbox_provider(
        &self,
        effects: &crate::effect::EffectStack,
        mut binding: HostSandboxProviderBinding,
    ) -> RuntimeResult<()> {
        let mut guard = self
            .active_sandbox_provider
            .write()
            .map_err(|_| RuntimeError::Other("active sandbox provider lock poisoned".into()))?;
        if effects.state() != crate::effect::EffectState::Active {
            return Err(RuntimeError::Other(format!(
                "plugin '{}' is disposing or disposed; cannot bind active sandbox provider",
                binding.metadata.owner_plugin
            )));
        }
        binding.admissions = effects.admissions.clone();
        *guard = Some(binding);
        Ok(())
    }

    /// Return metadata for the currently bound active cloud sandbox provider.
    pub fn active_sandbox_provider_metadata(&self) -> Option<HostSandboxProviderMetadata> {
        self.active_sandbox_provider
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(|b| b.metadata.clone()))
    }

    /// Background maintenance can skip a pass if the provider is draining.
    pub fn active_sandbox_provider_handle<T: Send + Sync + 'static>(
        &self,
    ) -> Option<crate::host_ports::AdmittedSandbox<T>> {
        self.try_active_sandbox_provider_handle().ok().flatten()
    }

    /// Only an absent provider permits fallback. A draining provider rejects work.
    pub fn try_active_sandbox_provider_handle<T: Send + Sync + 'static>(
        &self,
    ) -> RuntimeResult<Option<crate::host_ports::AdmittedSandbox<T>>> {
        let selected = self
            .active_sandbox_provider
            .read()
            .map_err(|_| RuntimeError::Other("active sandbox provider lock poisoned".into()))?
            .as_ref()
            .map(HostSandboxProviderBinding::admit::<T>)
            .transpose()?;
        if let Some((meta, _)) = &selected {
            let tenant = self.events.execution_tenant().unwrap_or_else(|| "*".into());
            self.permissions
                .check_plugin_capability(&meta.owner_plugin, &tenant, "sandbox:provider:bind")
                .map_err(RuntimeError::Other)?;
        }
        Ok(selected)
    }

    /// Clear the active cloud sandbox provider binding if it is owned by `plugin_id`.
    pub fn clear_active_sandbox_provider_if_owner(&self, plugin_id: &str) {
        if let Ok(mut guard) = self.active_sandbox_provider.write() {
            if guard
                .as_ref()
                .is_some_and(|binding| binding.metadata.owner_plugin == plugin_id)
            {
                *guard = None;
            }
        }
    }

    /// Return the capability-based plugin provider resolution registry.
    pub fn capabilities(&self) -> crate::CapabilityRegistry {
        self.context.plugin_registry().capability_registry()
    }

    /// Return all active plugin IDs providing `capability`, ordered by mount sequence.
    pub fn providers_for_capability(&self, capability: &str) -> Vec<String> {
        self.context
            .plugin_registry()
            .providers_for_capability(capability)
    }

    /// Return the primary active plugin ID providing `capability`.
    pub fn primary_provider_for(&self, capability: &str) -> Option<String> {
        self.context
            .plugin_registry()
            .primary_provider_for(capability)
    }

    /// Return `true` when `plugin_id` is an active provider of `capability`.
    pub fn is_capability_provider(&self, plugin_id: &str, capability: &str) -> bool {
        self.context
            .plugin_registry()
            .is_capability_provider(plugin_id, capability)
    }

    /// Check whether a logical capability, event topic, or plugin ID is currently satisfied.
    pub fn is_dependency_satisfied(&self, target: &str) -> bool {
        if self.context.plugin_registry().has_capability(target) {
            return true;
        }
        if let Some(topic) = target.strip_prefix("event:") {
            if self.events.has_handler_in(&self.scope, topic) {
                return true;
            }
        }
        self.active_manifests
            .read()
            .map(|g| {
                g.values()
                    .any(|e| e.manifest.provides.iter().any(|p| p == target))
            })
            .unwrap_or(false)
    }

    /// Check whether a dependency target and optional SemVer `version_range` are satisfied.
    pub fn is_dependency_spec_satisfied(&self, target: &str, version_range: Option<&str>) -> bool {
        if !self.is_dependency_satisfied(target) {
            return false;
        }
        let Some(range) = version_range.map(str::trim).filter(|s| !s.is_empty()) else {
            return true;
        };
        let versions = self.context.plugin_registry().provider_versions(target);
        if versions.is_empty() {
            // Event-topic or manifest-only targets without a fiber version fall back to active manifests.
            return self
                .active_manifests
                .read()
                .map(|g| {
                    g.values().any(|e| {
                        (e.manifest.id == target || e.manifest.provides.iter().any(|p| p == target))
                            && crate::dependency_version_satisfies(&e.manifest.version, range)
                    })
                })
                .unwrap_or(false);
        }
        versions
            .iter()
            .any(|(_, ver)| crate::dependency_version_satisfies(ver, range))
    }

    /// Activate any [`ZeroPrivilegePlugin`] using the exact same lifecycle, schema
    /// validation, dependency check, Fail-Closed permission grant table, and
    /// reversible [`crate::EffectStack`] teardown.
    pub async fn mount_plugin(
        &self,
        plugin: Arc<dyn ZeroPrivilegePlugin>,
        initial_config: Option<Value>,
        granted_capabilities: Option<Vec<String>>,
    ) -> RuntimeResult<Fiber> {
        self.mount_plugin_at_row(plugin, initial_config, granted_capabilities, None)
            .await
    }

    /// A profile may bind a factory to an additional row. Only the trusted
    /// manager selects its row ID and private resource namespace.
    pub async fn mount_plugin_at_row(
        &self,
        plugin: Arc<dyn ZeroPrivilegePlugin>,
        initial_config: Option<Value>,
        granted_capabilities: Option<Vec<String>>,
        instance: Option<(&str, &str)>,
    ) -> RuntimeResult<Fiber> {
        if self.context.effects().state() != EffectState::Active {
            return Err(RuntimeError::Other(
                "cannot mount into a closed scope".into(),
            ));
        }
        let mut manifest = plugin.manifest();
        manifest
            .validate()
            .map_err(|reason| RuntimeError::PluginMountFailed {
                plugin: manifest.id.clone(),
                reason,
            })?;

        let package_id = manifest.id.clone();
        let resource_id = if let Some((row_id, namespace)) = instance {
            if !manifest.multi_instance
                || !crate::is_valid_plugin_id(row_id)
                || row_id == package_id
                || !namespace.starts_with("_row_")
                || !namespace
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                return Err(RuntimeError::Other(
                    "invalid plugin instance binding".into(),
                ));
            }
            manifest.id = row_id.into();
            namespace.to_owned()
        } else {
            package_id.clone()
        };

        for dep in &manifest.dependencies {
            if dep.optional {
                continue;
            }
            let protocol_matches = if manifest
                .delivery
                .as_ref()
                .is_some_and(|spec| spec.requires.contains_key(&dep.target))
            {
                let providers = self.providers_for_capability(&dep.target);
                matches!(providers.as_slice(), [id] if self.active_manifest(id).is_some_and(|p| {
                    manifest.accepts_protocol(&dep.target,&p) && dep.version_range.as_deref()
                        .is_none_or(|range| crate::dependency_version_satisfies(&p.version,range))
                }))
            } else {
                true
            };
            if !protocol_matches
                || !self.is_dependency_spec_satisfied(&dep.target, dep.version_range.as_deref())
            {
                let dependency = match dep
                    .version_range
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                {
                    Some(range) => format!("{} ({range})", dep.target),
                    None => dep.target.clone(),
                };
                return Err(RuntimeError::MissingDependency {
                    plugin: manifest.id.clone(),
                    dependency,
                });
            }
        }

        let grants = granted_capabilities.unwrap_or_else(|| manifest.permissions.required.clone());
        let adapter = ZeroPrivilegeFiberAdapter {
            package_id,
            resource_id,
            grants,
            plugin,
            manifest: manifest.clone(),
            initial_config,
            kernel: self.clone(),
        };
        let fiber = self.transition(self.context.mount(adapter)).await?;

        let activated_env = EventEnvelope::new(
            "host.plugin.activated",
            "host",
            &self.lifecycle_principal(),
            json!({
                "plugin_id": manifest.id,
                "version": manifest.version,
                "runtime_kind": manifest.runtime.kind.as_str(),
            }),
        );
        self.announce(&manifest.id, activated_env).await;

        Ok(fiber)
    }

    // The desktop authority is local to the system tenant. Its subscribers
    // must be able to request a fresh snapshot within the same execution.
    fn lifecycle_principal(&self) -> PrincipalContext {
        let mut principal = PrincipalContext::system();
        if let Some(tenant) = self.scope.tenant_id() {
            principal.tenant_id = tenant.to_owned();
        } else if self.context.label() != "desktop" {
            principal.tenant_id = "*".into();
        }
        principal
    }

    /// Signal a projection-only change without announcing a fictitious remount.
    /// Lifecycle delivery preserves the host scope even inside a management turn.
    pub async fn notify_ui_changed(&self) {
        let event = EventEnvelope::new(
            "host.ui.changed",
            "host",
            &self.lifecycle_principal(),
            json!({}),
        );
        self.events.publish_lifecycle(&self.scope, event).await;
    }

    /// Broadcast a plugin task queue state transition over the Host lifecycle bus.
    /// Gated on SSE by `is_superadmin && HOST_PERM_PLUGINS_INSPECT` and excluded
    /// from `/api/v1/ui/stream`.
    pub async fn notify_plugin_task(&self, payload: Value) {
        let event = EventEnvelope::new(
            "host.plugin.task",
            "host",
            &self.lifecycle_principal(),
            payload,
        );
        self.events.publish_lifecycle(&self.scope, event).await;
    }

    /// Unload a plugin honoring pure dependency-graph integrity (zero privileged plugins).
    pub async fn unload_plugin(
        &self,
        plugin_id: &str,
        cascade: bool,
    ) -> RuntimeResult<Vec<String>> {
        let unloaded = self
            .transition(self.context.unload_plugin_checked(plugin_id, cascade))
            .await?;
        let principal = self.lifecycle_principal();
        for id in &unloaded {
            let deactivated_env = EventEnvelope::new(
                "host.plugin.deactivated",
                "host",
                &principal,
                json!({ "plugin_id": id }),
            );
            self.announce(id, deactivated_env).await;
        }
        Ok(unloaded)
    }

    pub async fn dispose(&self) {
        self.context.dispose().await;
    }
}

/// Uniform factory implemented by any statically-packaged `native_module` plugin.
///
/// Packaging a plugin in the single Rust binary grants ZERO extra privileges:
/// it still declares a complete [`PluginManifestV2`] and runs strictly through
/// [`ScopedHostApi`].
pub trait PluginFactory: Send + Sync {
    fn manifest(&self) -> PluginManifestV2;
    fn build(&self) -> Arc<dyn ZeroPrivilegePlugin>;
    /// A durable run may resume a pure policy from the other signed slot.
    fn retains_policy(&self) -> bool {
        false
    }
    /// Native service contract only. The guest cannot select a journal namespace
    /// or inspect another owner's checkpoint through lifecycle checks.
    fn journal_retention(&self) -> Option<crate::journal::JournalRetention> {
        None
    }
    fn policy_in_use(&self, _artifact: &str) -> RuntimeResult<bool> {
        Err(RuntimeError::Other(
            "durable policy registry unavailable".into(),
        ))
    }
    /// The portable contract before applying platform-specific restrictions.
    fn guest_contract(&self) -> PluginManifestV2 {
        self.manifest()
    }
    /// An earlier contract the service still implements with the guest's original grants.
    /// The kernel compares the complete authorization surface before accepting it.
    fn legacy_guest_contract(
        &self,
        _profile: &str,
        _base_version: &str,
    ) -> Option<PluginManifestV2> {
        None
    }
    fn readme_markdown(&self) -> Option<String> {
        None
    }
}

/// The single uniform trait implemented by every plugin in AGI Stack (zero privilege).
#[async_trait]
pub trait ZeroPrivilegePlugin: Send + Sync {
    /// Trusted digest from the signed loader, never a self-asserted manifest version.
    fn package_artifact(&self) -> Option<&str> {
        None
    }

    fn manifest(&self) -> PluginManifestV2;
    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()>;
}

pub use crate::routes::route_handler;

#[cfg(test)]
#[path = "host_api_tests.rs"]
mod tests;

#[cfg(test)]
mod tx_tests;
