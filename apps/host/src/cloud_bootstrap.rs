//! Cloud multi-replica bootstrap helpers: `agistack-host migrate`, PostgreSQL
//! readiness/asset-ticket/UI-lease/tunnel-relay adapters, CubeSandbox env seeding,
//! decoupled SIGTERM pre-drain (Decision 2A), and isolated `--metrics-bind` server.

mod adapters;
mod mcp_config_store;
mod network_policy_sync;
mod plugin_cluster;
mod readiness;

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agistack_api::metrics::build_metrics_router;
use agistack_api::state::{ApiState, ShutdownSignal};
use agistack_harness::HarnessRuntime;
use agistack_runtime::HostKernel;
use agistack_storage_pg::{PgPoolConfig, PgStore};
use serde_json::{json, Map, Value};

use crate::cli::HostProfile;
use crate::desktop_watchdog::{self, ParentDeathWatchdog};

pub use adapters::{PgAssetTicketAdapter, PgDeviceTunnelRelayAdapter, PgUiLeaseAdapter};
pub use mcp_config_store::PgMcpConfigStore;
pub use network_policy_sync::{
    init_cloud_network_policy, pg_listen_reconnect_backoff, spawn_network_policy_refresh_worker,
};
pub use plugin_cluster::{
    attach_cloud_plugin_cluster, start_plugins_for_profile, CloudPluginClusterAttach,
};
pub use readiness::{resolve_s3_readiness_ttl, CachedS3ReadinessProbe, CloudReadinessCheck};

pub const CLOUD_SANDBOX_PLUGIN_ID: &str = "agistack.cloud-sandbox";
const CLOUD_SANDBOX_SECRET_TENANT: &str = "default";
const SECRET_CUBESANDBOX_API_KEY: &str = "cubesandbox_api_key";

pub fn parse_bool_flag(raw: Option<&str>) -> Option<bool> {
    raw.map(str::trim).filter(|s| !s.is_empty()).and_then(|v| {
        match v.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            _ => None,
        }
    })
}

pub fn should_skip_auto_migrate(raw: Option<&str>) -> bool {
    parse_bool_flag(raw).unwrap_or(false)
}

pub fn resolve_replica_id() -> String {
    std::env::var("POD_NAME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("replica-{}", uuid::Uuid::new_v4()))
}

const MIGRATE_HELP: &str = "\
Usage: agistack-host migrate [OPTIONS]

Run Cloud PostgreSQL schema migrations for pre-rollout Jobs.

Environment:
  DATABASE_URL                  Required PostgreSQL connection string
  AGISTACK_MIGRATE_TIMEOUT_SECS Migration timeout in seconds (10-1800, default: 120)

Options:
  -h, --help                    Print help information and exit";

/// Standalone `agistack-host migrate` CLI entrypoint for pre-rollout migration Jobs.
pub async fn run_migrate_cli(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    if args.iter().any(|a| matches!(a.as_str(), "-h" | "--help")) {
        println!("{MIGRATE_HELP}");
        return Ok(());
    }
    let database_url = std::env::var("DATABASE_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or("agistack-host migrate requires DATABASE_URL to be set")?;

    let timeout_secs = std::env::var("AGISTACK_MIGRATE_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(120)
        .clamp(10, 1800);
    let timeout = Duration::from_secs(timeout_secs);
    let started = Instant::now();

    let pool_cfg = PgPoolConfig {
        max_connections: 4,
        lease_max_connections: 2,
        acquire_timeout: Duration::from_secs(15),
        statement_timeout_ms: None,
        ..PgPoolConfig::default()
    };
    let pg = tokio::time::timeout(
        timeout,
        PgStore::connect_with_pool_config(&database_url, &pool_cfg),
    )
    .await
    .map_err(|_| format!("database connection timed out after {timeout_secs}s"))?
    .map_err(|err| format!("database connection failed: {err}"))?;

    tokio::time::timeout(timeout, pg.migrate())
        .await
        .map_err(|_| format!("database migration timed out after {timeout_secs}s"))?
        .map_err(|err| format!("database migration failed: {err}"))?;

    let elapsed_ms = started.elapsed().as_millis() as u64;
    println!(
        "{}",
        json!({
            "migrated": true,
            "elapsed_ms": elapsed_ms,
        })
    );
    Ok(())
}

/// Captured CubeSandbox environment overrides for `agistack.cloud-sandbox`.
#[derive(Clone, Default)]
pub struct CubeSandboxEnvConfig {
    pub active_provider: Option<String>,
    pub persistence_mode: Option<String>,
    pub fallback_enabled: Option<bool>,
    pub cubesandbox_api_url: Option<String>,
    pub cubesandbox_domain: Option<String>,
    pub cubesandbox_template_id: Option<String>,
    pub cubesandbox_proxy_node_ip: Option<String>,
    pub cubesandbox_proxy_port: Option<u16>,
    pub cubesandbox_api_key: Option<String>,
    pub cubesandbox_volume_driver: Option<String>,
    pub require_durable_workspace: bool,
    pub sync_secrets: bool,
}

impl std::fmt::Debug for CubeSandboxEnvConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CubeSandboxEnvConfig")
            .field("active_provider", &self.active_provider)
            .field("persistence_mode", &self.persistence_mode)
            .field("fallback_enabled", &self.fallback_enabled)
            .field("cubesandbox_api_url", &self.cubesandbox_api_url)
            .field("cubesandbox_domain", &self.cubesandbox_domain)
            .field("cubesandbox_template_id", &self.cubesandbox_template_id)
            .field("cubesandbox_proxy_node_ip", &self.cubesandbox_proxy_node_ip)
            .field("cubesandbox_proxy_port", &self.cubesandbox_proxy_port)
            .field(
                "cubesandbox_api_key",
                &self.cubesandbox_api_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field("cubesandbox_volume_driver", &self.cubesandbox_volume_driver)
            .field("require_durable_workspace", &self.require_durable_workspace)
            .field("sync_secrets", &self.sync_secrets)
            .finish()
    }
}

/// Canonicalize operator `AGISTACK_SANDBOX_ACTIVE_PROVIDER` aliases so `sandbox_wiring.rs`
/// and `agistack.cloud-sandbox` plugin settings overlays always agree (I6).
pub fn canonicalize_active_sandbox_provider(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "dind" | "container" | "docker" => "docker".to_string(),
        "cube" | "cube_sandbox" | "cubesandbox" => "cubesandbox".to_string(),
        other => other.to_string(),
    }
}

impl CubeSandboxEnvConfig {
    pub fn from_process_env() -> Self {
        let non_empty = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        Self {
            active_provider: non_empty("AGISTACK_SANDBOX_ACTIVE_PROVIDER")
                .map(|raw| canonicalize_active_sandbox_provider(&raw)),
            persistence_mode: non_empty("AGISTACK_SANDBOX_PERSISTENCE_MODE"),
            fallback_enabled: parse_bool_flag(
                std::env::var("AGISTACK_SANDBOX_FALLBACK_ENABLED")
                    .ok()
                    .as_deref(),
            ),
            cubesandbox_api_url: non_empty("AGISTACK_CUBESANDBOX_API_URL"),
            cubesandbox_domain: non_empty("AGISTACK_CUBESANDBOX_DOMAIN"),
            cubesandbox_template_id: non_empty("AGISTACK_CUBESANDBOX_TEMPLATE_ID"),
            cubesandbox_proxy_node_ip: non_empty("AGISTACK_CUBESANDBOX_PROXY_NODE_IP"),
            cubesandbox_proxy_port: non_empty("AGISTACK_CUBESANDBOX_PROXY_PORT")
                .and_then(|raw| raw.parse::<u16>().ok())
                .filter(|&port| port >= 1),
            cubesandbox_api_key: non_empty("AGISTACK_CUBESANDBOX_API_KEY"),
            cubesandbox_volume_driver: non_empty("AGISTACK_CUBESANDBOX_VOLUME_DRIVER"),
            require_durable_workspace: parse_bool_flag(
                std::env::var("AGISTACK_REQUIRE_DURABLE_WORKSPACE")
                    .ok()
                    .as_deref(),
            )
            .unwrap_or(false),
            sync_secrets: parse_bool_flag(
                std::env::var("AGISTACK_SANDBOX_SYNC_SECRETS")
                    .ok()
                    .as_deref(),
            )
            .unwrap_or(false),
        }
    }

    /// Fail-closed validation for declarative volume driver and `require_durable_workspace` invariants.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(ref driver) = self.cubesandbox_volume_driver {
            crate::workspace_coordinator::validate_cubesandbox_volume_driver(driver)?;
        }
        if self.require_durable_workspace {
            if let Some(ref mode) = self.persistence_mode {
                let parsed = agistack_sandbox_provider::WorkspacePersistenceMode::parse(mode);
                if parsed
                    != Some(agistack_sandbox_provider::WorkspacePersistenceMode::DurableVolume)
                {
                    return Err(format!(
                        "AGISTACK_REQUIRE_DURABLE_WORKSPACE=1 forbids AGISTACK_SANDBOX_PERSISTENCE_MODE='{mode}' (must be 'durable_volume')"
                    ));
                }
            }
            if let Some(ref provider) = self.active_provider {
                if canonicalize_active_sandbox_provider(provider) != "cubesandbox" {
                    return Err(format!(
                        "AGISTACK_REQUIRE_DURABLE_WORKSPACE=1 forbids non-durable provider '{provider}' (must be 'cubesandbox')"
                    ));
                }
            }
            if self.fallback_enabled == Some(true) {
                return Err(
                    "AGISTACK_REQUIRE_DURABLE_WORKSPACE=1 forbids AGISTACK_SANDBOX_FALLBACK_ENABLED=true"
                        .into(),
                );
            }
        }
        Ok(())
    }

    /// Apply Decision D-5 Cloud defaults without overriding explicit operator environment settings:
    /// - Cloud PG+S3 (`durable_cubesandbox == true`): defaults to `active_provider = "cubesandbox"`,
    ///   `persistence_mode = "durable_volume"`, and `fallback_enabled = false` (fail-closed).
    /// - Cloud loopback SQLite / explicit Docker (`durable_cubesandbox == false`): defaults to
    ///   `active_provider = "docker"` and `persistence_mode = "ephemeral_local_dev"`.
    pub fn with_d5_cloud_defaults(
        mut self,
        is_cloud_profile: bool,
        durable_cubesandbox: bool,
    ) -> Self {
        if !is_cloud_profile {
            return self;
        }
        if durable_cubesandbox || self.require_durable_workspace {
            if self.active_provider.is_none() {
                self.active_provider = Some("cubesandbox".into());
            }
            if self.persistence_mode.is_none() {
                self.persistence_mode = Some("durable_volume".into());
            }
            if self.fallback_enabled.is_none() {
                self.fallback_enabled = Some(false);
            }
        } else {
            if self.active_provider.is_none() {
                self.active_provider = Some("docker".into());
            }
            if self.persistence_mode.is_none() {
                self.persistence_mode = Some("ephemeral_local_dev".into());
            }
        }
        self
    }
}

/// Build the non-secret default settings overlay for `agistack.cloud-sandbox`.
/// Never includes `cubesandbox_api_key` (which belongs exclusively in the encrypted vault).
pub fn build_cubesandbox_settings_overlay(env: &CubeSandboxEnvConfig) -> Option<Value> {
    let mut map = Map::new();
    if let Some(provider) = env
        .active_provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        map.insert(
            "active_provider".into(),
            Value::String(canonicalize_active_sandbox_provider(provider)),
        );
    }
    if let Some(mode) = env
        .persistence_mode
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        map.insert(
            "persistence_mode".into(),
            Value::String(mode.to_ascii_lowercase()),
        );
    }
    if let Some(enabled) = env.fallback_enabled {
        map.insert("fallback_enabled".into(), Value::Bool(enabled));
    }
    if let Some(api_url) = env
        .cubesandbox_api_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        map.insert("cubesandbox_api_url".into(), Value::String(api_url.into()));
    }
    if let Some(domain) = env
        .cubesandbox_domain
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        map.insert("cubesandbox_domain".into(), Value::String(domain.into()));
    }
    if let Some(template_id) = env
        .cubesandbox_template_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        map.insert(
            "cubesandbox_template_id".into(),
            Value::String(template_id.into()),
        );
    }
    if let Some(proxy_ip) = env
        .cubesandbox_proxy_node_ip
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        map.insert(
            "cubesandbox_proxy_node_ip".into(),
            Value::String(proxy_ip.into()),
        );
    }
    if let Some(proxy_port) = env.cubesandbox_proxy_port.filter(|&p| p >= 1) {
        map.insert(
            "cubesandbox_proxy_port".into(),
            Value::Number(proxy_port.into()),
        );
    }
    (!map.is_empty()).then_some(Value::Object(map))
}

/// Seed `agistack.cloud-sandbox` default settings overlay and optional vault API key
/// (`seed-if-absent` unless `AGISTACK_SANDBOX_SYNC_SECRETS=1`) before plugin activation.
pub async fn apply_cubesandbox_env_seeding(kernel: &HostKernel, env: &CubeSandboxEnvConfig) {
    if let Some(overlay) = build_cubesandbox_settings_overlay(env) {
        kernel.set_plugin_default_settings_overlay(CLOUD_SANDBOX_PLUGIN_ID, overlay);
    }
    let Some(api_key) = env
        .cubesandbox_api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    if kernel.secret_port().is_none() {
        tracing::warn!(
            "AGISTACK_CUBESANDBOX_API_KEY is set, but no Host secret vault is attached; skipping secret seed"
        );
        return;
    }
    let should_write = if env.sync_secrets {
        true
    } else {
        match kernel
            .get_plugin_secret(
                CLOUD_SANDBOX_SECRET_TENANT,
                CLOUD_SANDBOX_PLUGIN_ID,
                SECRET_CUBESANDBOX_API_KEY,
            )
            .await
        {
            Ok(Some(existing)) if !existing.trim().is_empty() => false,
            Ok(_) => true,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "failed to inspect existing cubesandbox_api_key before seeding"
                );
                false
            }
        }
    };
    if should_write {
        if let Err(err) = kernel
            .set_plugin_secret(
                CLOUD_SANDBOX_SECRET_TENANT,
                CLOUD_SANDBOX_PLUGIN_ID,
                SECRET_CUBESANDBOX_API_KEY,
                api_key,
            )
            .await
        {
            tracing::warn!(
                error = %err,
                "failed to seed cubesandbox_api_key into Host secret vault"
            );
        }
    }
}

/// Read, validate, and apply CubeSandbox environment overrides, failing closed whenever
/// `AGISTACK_REQUIRE_DURABLE_WORKSPACE=1` conflicts with the resolved sandbox topology.
pub async fn seed_validated_cubesandbox_env(
    kernel: &HostKernel,
    is_cloud_profile: bool,
    durable_cubesandbox: bool,
) -> Result<(), String> {
    let env = CubeSandboxEnvConfig::from_process_env()
        .with_d5_cloud_defaults(is_cloud_profile, durable_cubesandbox);
    env.validate()?;
    if env.require_durable_workspace && !durable_cubesandbox {
        return Err(
            "AGISTACK_REQUIRE_DURABLE_WORKSPACE=1 requires Cloud PostgreSQL+S3 mode with CubeSandbox durable_volume active (refusing ephemeral or DinD startup)".into(),
        );
    }
    apply_cubesandbox_env_seeding(kernel, &env).await;
    Ok(())
}

/// Resolved Decision 2A graceful shutdown timings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShutdownDrainConfig {
    pub pre_drain_secs: u64,
    pub drain_cap_secs: u64,
}

pub fn resolve_shutdown_drain_config(
    profile: HostProfile,
    bind_addr: SocketAddr,
    is_desktop_watchdog: bool,
    pre_drain_env: Option<&str>,
    drain_cap_env: Option<&str>,
) -> ShutdownDrainConfig {
    let default_pre_drain = if profile == HostProfile::Cloud && !bind_addr.ip().is_loopback() {
        5
    } else {
        0
    };
    let pre_drain_secs = pre_drain_env
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(default_pre_drain)
        .clamp(0, 120);

    let default_drain_cap = if is_desktop_watchdog { 3 } else { 30 };
    let drain_cap_secs = drain_cap_env
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(default_drain_cap)
        .clamp(1, 300);

    ShutdownDrainConfig {
        pre_drain_secs,
        drain_cap_secs,
    }
}

/// Decision 2A decoupled pre-drain state machine:
/// await signal -> immediately mark `/ready` draining -> sleep `pre_drain` -> cancel `shutdown`.
pub(crate) async fn run_decoupled_drain(
    trigger: impl std::future::Future<Output = ()>,
    state: ApiState,
    shutdown: ShutdownSignal,
    pre_drain: Duration,
) {
    trigger.await;
    state.mark_draining();
    if state.plugin_manager.is_cluster_mode() {
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            state.plugin_manager.mark_cluster_draining(),
        )
        .await;
    }
    if !pre_drain.is_zero() {
        tracing::info!(
            pre_drain_ms = pre_drain.as_millis() as u64,
            "shutdown signal received: /ready marked draining; waiting pre-drain window before closing listeners"
        );
        tokio::time::sleep(pre_drain).await;
    }
    shutdown.cancel();
}

/// Default bounded cap for `HostKernel::dispose()` in Cloud profile so shutdown never hangs
/// until Kubernetes `SIGKILL`.
pub const CLOUD_KERNEL_DISPOSE_TIMEOUT: Duration = Duration::from_secs(4);
/// Bounded cap for `HostKernel::dispose()` when the Desktop parent-death watchdog fired.
pub const DESKTOP_WATCHDOG_DISPOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// Resolve the disposal cap for `HostKernel::dispose()` based on runtime profile and watchdog state.
pub fn dispose_timeout_for_profile(
    profile: HostProfile,
    desktop_watchdog_triggered: bool,
) -> Option<Duration> {
    if desktop_watchdog_triggered {
        Some(DESKTOP_WATCHDOG_DISPOSE_TIMEOUT)
    } else if profile == HostProfile::Cloud {
        Some(CLOUD_KERNEL_DISPOSE_TIMEOUT)
    } else {
        None
    }
}

/// Run an async disposal future under an optional timeout cap, returning `true` if completed
/// within the cap and `false` if the timeout fired.
pub(crate) async fn dispose_future_with_cap<F: Future<Output = ()>>(
    cap: Option<Duration>,
    fut: F,
) -> bool {
    match cap {
        Some(limit) => tokio::time::timeout(limit, fut).await.is_ok(),
        None => {
            fut.await;
            true
        }
    }
}

/// Dispose `HostKernel` boundedly: capped at 4s in Cloud profile and 1s on Desktop watchdog trigger.
pub(crate) async fn dispose_kernel_bounded(
    profile: HostProfile,
    desktop_watchdog_triggered: bool,
    kernel: &HostKernel,
) {
    let cap = dispose_timeout_for_profile(profile, desktop_watchdog_triggered);
    if !dispose_future_with_cap(cap, kernel.dispose()).await {
        tracing::warn!(
            profile = profile.as_str(),
            timeout_secs = cap.map(|d| d.as_secs()).unwrap_or(0),
            "shutdown kernel disposal cap reached; exiting"
        );
    }
}

/// Parameters for [`serve_http_with_drain`] and [`serve_http_with_drain_trigger`].
pub(crate) struct HttpDrainContext {
    pub listener: tokio::net::TcpListener,
    pub app: axum::Router,
    pub state: ApiState,
    pub metrics_listener: Option<tokio::net::TcpListener>,
    pub shutdown_token: ShutdownSignal,
    pub desktop_watchdog: Option<ParentDeathWatchdog>,
    pub harness: Option<Arc<HarnessRuntime>>,
    pub drain_cfg: ShutdownDrainConfig,
}

/// Serve the main HTTP router and optional isolated `--metrics-bind` router with
/// Decision 2A decoupled `SIGTERM` pre-drain:
/// `mark_draining()` -> sleep `pre_drain_secs` -> `shutdown_token.cancel()` ->
/// concurrent Axum graceful drain + active Harness turn cancellation/drain (bounded by `drain_cap`) ->
/// stop `/metrics` server ONLY AFTER main HTTP and turn drain completes.
pub(crate) async fn serve_http_with_drain(
    ctx: HttpDrainContext,
) -> Result<(), Box<dyn std::error::Error>> {
    let wd_for_signal = ctx.desktop_watchdog.clone();
    serve_http_with_drain_trigger(ctx, desktop_watchdog::shutdown_signal(wd_for_signal)).await
}

pub(crate) async fn serve_http_with_drain_trigger<F>(
    ctx: HttpDrainContext,
    shutdown_trigger: F,
) -> Result<(), Box<dyn std::error::Error>>
where
    F: Future<Output = ()> + Send + 'static,
{
    let HttpDrainContext {
        listener,
        app,
        state,
        metrics_listener,
        shutdown_token,
        desktop_watchdog,
        harness,
        drain_cfg,
    } = ctx;

    let metrics_shutdown = ShutdownSignal::new();
    let metrics_handle = if let Some(metrics_listener) = metrics_listener {
        let bound_metrics = metrics_listener.local_addr()?;
        tracing::info!(
            metrics_addr = %bound_metrics,
            "serving internal Prometheus /metrics endpoint"
        );
        let metrics_app = build_metrics_router(state.clone());
        let metrics_stop = metrics_shutdown.clone();
        Some(tokio::spawn(async move {
            let server = axum::serve(metrics_listener, metrics_app)
                .with_graceful_shutdown(async move { metrics_stop.cancelled().await });
            if let Err(err) = server.await {
                tracing::warn!(error = %err, "internal metrics server exited with error");
            }
        }))
    } else {
        None
    };

    let drain_cap = Duration::from_secs(drain_cfg.drain_cap_secs);
    let harness_drain_handle = harness.map(|h| {
        let wait_shutdown = shutdown_token.clone();
        tokio::spawn(async move {
            wait_shutdown.cancelled().await;
            let report = h.cancel_and_drain_active_turns(drain_cap).await;
            if report.remaining > 0 {
                tracing::warn!(
                    canceled_turns = report.canceled,
                    remaining_turns = report.remaining,
                    drain_cap_secs = drain_cap.as_secs(),
                    "active harness turns still running after shutdown drain cap"
                );
            }
            let _ = h.evict_idle_slots().await;
        })
    });

    let mut serve_err: Option<std::io::Error> = None;
    if !desktop_watchdog
        .as_ref()
        .is_some_and(ParentDeathWatchdog::is_triggered)
    {
        let state_for_signal = state.clone();
        let shutdown_for_signal = shutdown_token.clone();
        let pre_drain = Duration::from_secs(drain_cfg.pre_drain_secs);
        let graceful_trigger = run_decoupled_drain(
            shutdown_trigger,
            state_for_signal,
            shutdown_for_signal,
            pre_drain,
        );

        let serve_fut = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(graceful_trigger);
        let shutdown_for_main = shutdown_token.clone();
        let main_and_turns = async move {
            let res = serve_fut.await;
            shutdown_for_main.cancel();
            if let Some(handle) = harness_drain_handle {
                let _ = handle.await;
            }
            res
        };
        let drain_guard = async {
            shutdown_token.cancelled().await;
            tokio::time::sleep(drain_cap).await;
        };
        tokio::select! {
            res = main_and_turns => {
                if let Err(err) = res {
                    serve_err = Some(err);
                }
            }
            _ = drain_guard => {
                tracing::warn!(
                    drain_cap_secs = drain_cfg.drain_cap_secs,
                    "shutdown drain cap reached; forcing server exit"
                );
            }
        }
    } else {
        shutdown_token.cancel();
        if let Some(handle) = harness_drain_handle {
            let _ = tokio::time::timeout(drain_cap, handle).await;
        }
    }

    shutdown_token.cancel();
    // Stop `/metrics` strictly AFTER main HTTP + Harness turn drain completes so Prometheus
    // scrapes observe final draining/shutdown counters cleanly.
    metrics_shutdown.cancel();
    if let Some(handle) = metrics_handle {
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }
    if let Some(err) = serve_err {
        return Err(err.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
