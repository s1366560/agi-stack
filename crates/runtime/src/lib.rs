//! `agistack-runtime`: wasm32-clean event-driven zero-privilege microkernel for AGI Stack.
//!
//! Owns strictly the Host microkernel primitives (zero business logic, zero privileged plugins):
//! - [`Context`], [`Fiber`], [`Plugin`], [`PluginMetadata`], [`PluginRegistry`]
//! - [`PluginManifestV2`], [`PluginRuntimeKind`] (complete self-describing Schema v2)
//! - [`HostEventBus`], [`EventEnvelope`] (tenant-isolated Pub/Sub, Request/Reply, Waterfall intercept)
//! - [`HostRouteRegistry`], [`HostWsRouteRegistry`], [`PluginHttpRequest`], [`PluginHttpResponse`] (`/api/v1/p/{plugin_id}/*`)
//! - [`PermissionGrantTable`], [`PrincipalContext`] (Fail-Closed capability & open RBAC enforcement)
//! - [`HostKernel`], [`ScopedHostApi`], [`ZeroPrivilegePlugin`]
//! - [`EffectStack`], [`Waterfall`], [`Volatile`], [`SettingsRegistry`]

pub mod context;
pub mod effect;
pub mod event_bus;
pub mod host_api;
pub mod host_capabilities;
#[cfg(test)]
mod host_capabilities_tests;
pub mod host_ports;
pub mod journal;
pub use agistack_plugin_abi::management;
mod registry;
pub use agistack_plugin_abi::{manifest, DispatchMode};
pub mod scope;
pub use scope::{ScopePath, ScopedLayers};
pub mod plugin;
pub mod plugin_assets;
pub mod routes;
pub mod sandbox_duplex;
pub mod scoped_api;
pub mod security;
mod session_artifact;
pub mod timer;
pub mod upgrade;
pub use plugin_assets::{
    PluginAssetKind, PluginAssetMountPort, CAP_HOST_PORT_PLUGIN_ASSETS, CAP_HOST_PORT_WORKSPACE_FS,
    HOST_PLUGIN_ASSETS, HOST_WORKSPACE_FS,
};
pub use session_artifact::{
    current_session_artifact, current_session_invocation, resume_operation_id, session_module,
    SessionArtifactPort, SessionInvocation, SessionModule, SessionSender,
    CAP_HOST_PORT_MEMORY_GRAPH, CAP_HOST_PORT_PTC_EVAL, HOST_GRAPH, HOST_MEMORY, HOST_PTC_EVAL,
    SESSION_DOCUMENT,
};
pub use timer::{
    ScopedTimerPort, CAP_HOST_PORT_TASK, CAP_WASM_ABI_INTERVAL_V1, CAP_WASM_ABI_TIMER_V1, HOST_TASK,
};
pub mod volatile;
pub mod waterfall;
pub mod ws_routes;

pub use context::{Context, Fiber, Plugin, RuntimeError, RuntimeResult};
pub use effect::{EffectHandle, EffectStack, EffectState};
pub use event_bus::{
    redact_event_payload, topic_matches, EventAuditEntry, EventEnvelope, EventInterceptor,
    EventRequestHandler, EventSubscriber, ExecutionBinding, HostEventBus, RegisteredProjection,
    TopicCatalogEntry, TopicKind,
};
pub use host_api::{route_handler, HostKernel, PluginFactory, ZeroPrivilegePlugin};

/// Authenticated input captured at the dispatch boundary. Never decoded from
/// guest-provided JSON. Protected effects can require the exact original input.
#[derive(Default, Clone)]
pub enum ResourceOrigin {
    #[default]
    None,
    Event(std::sync::Arc<EventEnvelope>),
    Route(std::sync::Arc<PluginHttpRequest>),
}
pub use host_capabilities::{
    authorization_contract_fingerprint, contract_version_satisfies, CompatibilityContracts,
    HostCapabilitiesSnapshot, ServiceContractSpec, ServiceContractSummary,
};
pub use host_ports::{
    DesktopAudioFrame, DesktopAudioOpenRequest, DesktopAudioRequest, DesktopAudioResponse,
    DesktopAudioStream, DesktopBrowserRequest, DesktopBrowserResponse, DesktopConsentProposal,
    DesktopConsentVerdict, DesktopHotkeyBinding, DesktopInputRequest, DesktopInputResponse,
    DesktopInspectRequest, DesktopInspectResponse, DesktopLeaseScope, DesktopMouseButton,
    DesktopOverlayBadge, DesktopOverlayPrimitive, DesktopSurfaceRequest, DesktopSurfaceResponse,
    HostModelBinding, HostModelMetadata, HostRealtimeModelBinding, HostRealtimeModelMetadata,
    HostSandboxProviderBinding, HostSandboxProviderMetadata, InMemoryScopedStorage, JsExecOutcome,
    JsExecQuota, JsExecRequest, JsToolCallOutcome, JsToolInvoker, SandboxAvailability,
    SandboxExecRequest, SandboxExecResult, SandboxFsEntry, SandboxFsOp, SandboxFsRequest,
    SandboxFsResult, ScopedDesktopPort, ScopedSandboxPort, ScopedSecretPort, ScopedStoragePort,
    WasmJsExecutorPort, MAX_DESKTOP_HUD_TRANSCRIPT_CHARS, MAX_DESKTOP_OVERLAY_BADGES,
    MAX_DESKTOP_OVERLAY_PRIMITIVES,
};
pub use journal::{ScopedIdentityPort, ScopedJournalPort};
pub use manifest::{
    collect_secret_field_names, is_valid_companion_program_name, is_valid_plugin_id,
    is_valid_program_target, DeclaredPermission, EventHandleSpec, EventInterceptSpec,
    EventPublishSpec, EventSubscribeSpec, InterceptPhase, PluginActivation, PluginAssetsSpec,
    PluginCompatibilitySpec, PluginDeliverySpec, PluginDependencySpec, PluginEventsSpec,
    PluginExecution, PluginIntervalSpec, PluginManifestV2, PluginNativeCompanionSpec,
    PluginPermissionsSpec, PluginProjectionSpec, PluginRouteSpec, PluginRuntimeKind,
    PluginRuntimeLimits, PluginRuntimeSpec, PluginSettingsSpec, PluginToolSpec,
    PluginUiCommandSpec, PluginUiRenderer, PluginUiSlotSpec, PluginUiSpec, PluginUiViewChrome,
    PluginUiViewSpec, PolicyRetentionSpec, ProgramVariantSpec, RouteAuthMode, RouteResponseMode,
    SettingsScope, NATIVE_COMPANION_CHUNK_BYTES, NATIVE_COMPANION_MAX_BYTES,
    PLUGIN_SCHEMA_VERSION_V2, PLUGIN_SCHEMA_VERSION_V2_1, PLUGIN_SCHEMA_VERSION_V2_2,
    PLUGIN_SCHEMA_VERSION_V3, SHARED_CATALOG_CAPABILITY,
};
mod families;
pub use families::{plugin_owner, OwnerTable, PLUGIN_FAMILIES};
pub use plugin::{
    dependency_version_matches, dependency_version_satisfies, CapabilityRegistry, FiberInfo,
    FiberState, PluginMetadata, PluginRegistry,
};
pub use routes::{
    format_sse_frame, HostRouteRegistry, MatchedRoute, PluginBodyStream, PluginHttpBody,
    PluginHttpRequest, PluginHttpResponse, PluginRouteHandler, RegisteredRouteInfo,
};
pub use scoped_api::{
    sanitize_confined_workspace_path, DesktopHelper, ScopedHostApi,
    CAP_WASM_ABI_POLICY_RETENTION_V1, CAP_WASM_ABI_SHARED_CATALOG_V1,
    MAX_CONFINED_WORKSPACE_PATH_LEN,
};
pub use security::{
    permission_matches, CatalogPermissionEntry, PermissionGrantTable, PrincipalContext,
    SecurityAuditRecord, HOST_PERM_EVENTS_INSPECT, HOST_PERM_EVENTS_PUBLISH,
    HOST_PERM_PERMISSIONS_MANAGE, HOST_PERM_PLUGINS_INSPECT, HOST_PERM_PLUGINS_MANAGE,
    HOST_PERM_ROUTES_INSPECT, HOST_PERM_TENANTS_ADMIN, HOST_PERM_USERS_MANAGE,
};
pub use volatile::{
    merge_json_overlay, redact_value, validate_json_schema, SettingsLookupContext,
    SettingsNamespaceSpec, SettingsRegistry, SettingsScopeKey, Volatile,
};
pub use waterfall::{Next, Waterfall, WaterfallMiddleware, WaterfallTerminal};
pub use ws_routes::{
    ws_channel_pair, ChannelWsSink, ChannelWsStream, HostWsRouteRegistry, MatchedWsRoute,
    PluginWsSession, ScopedWsHandler, ScopedWsPort, WsFrame, WsSink, WsStream,
    DEFAULT_WS_CHANNEL_CAPACITY,
};
