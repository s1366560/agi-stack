//! `agistack-plugins`: Zero-Privilege Host Plugin Lifecycle, Schema v2, Market Hub,
//! QuickJS-NG WASM runtime, UI assembly metadata, FIFO TaskQueue, and Diagnostics.

pub mod agipkg;
pub mod archive;
pub mod builtin_catalog;
pub mod client_slots;
pub mod cluster_backend;
pub mod cluster_sync;
pub mod compat;
pub mod compat_resolver;
#[cfg(test)]
mod compat_resolver_tests;
mod config;
pub mod diagnostics;
pub mod dsh_preview;
mod execution;
pub mod fiber_bridge;
pub mod host_plugin_events;
mod lifecycle;
pub mod log_redact;
pub mod log_store;
pub mod manager;
mod manager_ops;
pub mod manifest;
pub mod market;
pub mod market_download;
mod market_index;
pub mod program;
pub use agipkg::{TrustedPublisherEntry, TrustedPublisherStore};
pub use cluster_backend::{
    ClusterArtifactGcState, ClusterArtifactRecord, ClusterBootstrapStatus, ClusterCommitOutcome,
    ClusterCompatExemptionRecord, ClusterDesiredMutation, ClusterDesiredPackageRecord,
    ClusterDesiredRowRecord, ClusterDesiredSnapshot, ClusterEnqueueTaskInput,
    ClusterEnqueueTaskOutcome, ClusterFinishTaskInput, ClusterHeadRecord, ClusterHubLogRecord,
    ClusterMarketIndexRecord, ClusterNewHubLog, ClusterPluginBackend, ClusterReplicaReadiness,
    ClusterReplicaStateRecord, ClusterReserveArtifactInput, ClusterReserveArtifactOutcome,
    ClusterRowSource, ClusterS3GcQueueEntry, ClusterStageGcOptions, ClusterSyncConfig,
    ClusterSyncHintEnvelope, ClusterSyncHintKind, ClusterSyncPhase, ClusterSyncStatus,
    ClusterSyncSummary, ClusterTaskOperation, ClusterTaskRecord, ClusterTaskStatus,
    ClusterTrustedPublisherRecord, ClusterUpsertReplicaStateInput, NetworkPolicyHintCallback,
    PluginArtifactBlobStore, PluginClusterStateStore, PluginManagementMode, PluginSyncHintBroker,
    SyncBrokerEvent, SyncHintStream, ERR_ACTIVE_TASK_CONFLICT, ERR_DECLARATIVE_ONLY,
    ERR_PLUGIN_SYNCING, ERR_REVISION_CONFLICT,
};
pub use cluster_sync::{
    CatchUpOutcome, ClusterInstallOptions, ClusterPluginRuntime, ClusterUpdateOptions,
    ClusterWorkerHandles,
};
pub use market_index::{
    generate_market_catalogs, generate_market_index, generate_market_index_with_options,
    push_oci_package, validate_market_base_url, validate_oci_publish_target, verify_market_index,
    IndexGenOptions, VerifiedMarketIndex,
};
pub mod market_packs;
pub mod market_parsers;
mod process_diagnostics;
pub mod session_plugins;
pub mod task_queue;
pub mod ui;
pub use execution::process::{plugin_host_executable, validate_process_module};
pub use execution::wasm_host;

pub use archive::extract_archive_safe;
pub use builtin_catalog::{find_curated_plugin, official_curated_plugins, CuratedPluginEntry};
pub use compat_resolver::{
    current_host_os_arch, extract_version_contracts_from_manifest, resolve_market_item,
    HostReleaseBaseline, MarketPluginResolution, MarketResolutionStatus, MarketVersionContracts,
    ResolvedVersionCompatibility, VersionVisibilityState,
};
pub use config::patch::{BundleSelection, BundleToggle};
pub use diagnostics::{compute_dir_sha256, IndexHealthCheck, PluginDiagnosticsReport};
pub use fiber_bridge::{
    InstalledPluginView, PluginConfigUpdateResult, PluginExecutionView, PluginInspectResult,
    PluginInstallRequest, PluginPermissionsUpdateResult, PluginToggleResult, PluginUpdateCandidate,
    PluginUpdatePreviewBatch, PluginUpdatePreviewError, PluginUpdateRequest, PluginUpdateReviewDto,
    UiAssemblyCommand, UiAssemblySettingsSection, UiAssemblySlot, UiAssemblySnapshot,
    UiAssemblyView,
};
pub use host_plugin_events::{
    TOPIC_HOST_PLUGINS_MANAGE, TOPIC_HOST_PLUGINS_MARKET, TOPIC_HOST_PLUGINS_RUNTIME_INSPECT,
};
pub use lifecycle::bootstrap::PluginBootstrapOptions;
pub use lifecycle::companion::{NativeCompanionActivation, NativeCompanionHostHook};
pub use lifecycle::first_boot::{BootstrapState, BootstrapStatus, TOPIC_HOST_BOOTSTRAP_PROGRESS};
pub use lifecycle::uninstall::PluginRetirementView;
pub use log_store::{
    InstalledVersionRecord, InstalledVersionsLedger, PendingRestartItem, PluginLogEntry,
    PluginLogQuery, PluginLogStore,
};
pub use manager::PluginManager;
pub use manifest::{
    current_host_platform, load_package_manifest, parse_manifest_value, read_package_asset,
    semver_matches_range, verify_package_entries, CompatibilityExemption, CompatibilityReport,
    CompatibilityState, CompatibilityStore, ProfilePatchFile, SemVer, AGISTACK_PLUGIN_API_VERSION,
};
pub use market::{
    parse_dsh_hub_catalog, parse_dsh_v1_index, read_package_readme, MarketIndexConfig,
    MarketIndexKind, MarketIndexRefreshResult, MarketPluginSummary, MarketSearchQuery,
    MarketSearchResponse, MarketVersionEntry, PluginMarketService,
};
pub use market_download::{download_remote_archive, ResolvedRemotePackage};
pub use market_packs::{BatchInstallResult, InstallPlan, InstallPlanStep, MarketPackSummary};
pub use task_queue::{
    PluginTaskKind, PluginTaskQueue, PluginTaskSnapshot, PluginTaskStatus, TaskCompletion,
    TaskContext,
};
pub use ui::{PluginAssetResponse, UiLeaseBackend, UiLeaseTxnFn, PERM_UI_CLIENT_MODULE};
pub use wasm_host::WasmPluginToolHost;
