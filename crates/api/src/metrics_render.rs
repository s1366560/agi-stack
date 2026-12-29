//! Low-cardinality lock-free metric labels, histograms, and Prometheus text 0.0.4
//! exposition renderer for `agistack-host` (`GET /metrics`).

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use agistack_plugins::BootstrapStatus;

use crate::governance::{ApiQuotaDimension, GovernanceDenial};
use crate::state::ApiState;

pub(crate) const HTTP_DURATION_BUCKETS: [f64; 11] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// Fixed closed set of HTTP methods for low-cardinality Prometheus labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMethodLabel {
    Get = 0,
    Post = 1,
    Put = 2,
    Patch = 3,
    Delete = 4,
    Other = 5,
}

impl HttpMethodLabel {
    pub const ALL: [Self; 6] = [
        Self::Get,
        Self::Post,
        Self::Put,
        Self::Patch,
        Self::Delete,
        Self::Other,
    ];

    pub fn from_method(method: &axum::http::Method) -> Self {
        match *method {
            axum::http::Method::GET => Self::Get,
            axum::http::Method::POST => Self::Post,
            axum::http::Method::PUT => Self::Put,
            axum::http::Method::PATCH => Self::Patch,
            axum::http::Method::DELETE => Self::Delete,
            _ => Self::Other,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
            Self::Other => "OTHER",
        }
    }
}

/// Fixed closed set of HTTP status classes (`2xx|3xx|4xx|5xx`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpStatusClass {
    Class2xx = 0,
    Class3xx = 1,
    Class4xx = 2,
    Class5xx = 3,
}

impl HttpStatusClass {
    pub const ALL: [Self; 4] = [
        Self::Class2xx,
        Self::Class3xx,
        Self::Class4xx,
        Self::Class5xx,
    ];

    pub fn from_status(status: u16) -> Self {
        match status {
            0..=299 => Self::Class2xx,
            300..=399 => Self::Class3xx,
            400..=499 => Self::Class4xx,
            _ => Self::Class5xx,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Class2xx => "2xx",
            Self::Class3xx => "3xx",
            Self::Class4xx => "4xx",
            Self::Class5xx => "5xx",
        }
    }
}

/// Fixed closed set of governance denial reasons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GovernanceDenialReason {
    TenantSuspended = 0,
    SessionRevoked = 1,
    UserInactive = 2,
    QuotaExceeded = 3,
    Unavailable = 4,
}

impl GovernanceDenialReason {
    pub const ALL: [Self; 5] = [
        Self::TenantSuspended,
        Self::SessionRevoked,
        Self::UserInactive,
        Self::QuotaExceeded,
        Self::Unavailable,
    ];

    pub fn from_denial(denial: &GovernanceDenial) -> Self {
        match denial {
            GovernanceDenial::TenantSuspended(_) => Self::TenantSuspended,
            GovernanceDenial::SessionRevoked(_) => Self::SessionRevoked,
            GovernanceDenial::UserInactive(_) => Self::UserInactive,
            GovernanceDenial::QuotaExceeded(_) => Self::QuotaExceeded,
            GovernanceDenial::Unavailable(_) => Self::Unavailable,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TenantSuspended => "tenant_suspended",
            Self::SessionRevoked => "session_revoked",
            Self::UserInactive => "user_inactive",
            Self::QuotaExceeded => "quota_exceeded",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Fixed closed set of quota dimensions for `agistack_quota_denials_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaDimensionLabel {
    Members = 0,
    ApiKeys = 1,
    UiLeases = 2,
    Sessions = 3,
    ConcurrentTurns = 4,
    ConcurrentSandboxes = 5,
    StorageBytes = 6,
    MonthlyModelTokens = 7,
    SandboxVcpuMillis = 8,
    SandboxMemoryMb = 9,
    Other = 10,
}

impl QuotaDimensionLabel {
    pub const ALL: [Self; 11] = [
        Self::Members,
        Self::ApiKeys,
        Self::UiLeases,
        Self::Sessions,
        Self::ConcurrentTurns,
        Self::ConcurrentSandboxes,
        Self::StorageBytes,
        Self::MonthlyModelTokens,
        Self::SandboxVcpuMillis,
        Self::SandboxMemoryMb,
        Self::Other,
    ];

    pub fn from_api_dimension(dim: ApiQuotaDimension) -> Self {
        match dim {
            ApiQuotaDimension::Members => Self::Members,
            ApiQuotaDimension::ApiKeys => Self::ApiKeys,
            ApiQuotaDimension::UiLeases => Self::UiLeases,
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "members" => Self::Members,
            "api_keys" => Self::ApiKeys,
            "ui_leases" => Self::UiLeases,
            "sessions" => Self::Sessions,
            "concurrent_turns" => Self::ConcurrentTurns,
            "concurrent_sandboxes" => Self::ConcurrentSandboxes,
            "storage_bytes" => Self::StorageBytes,
            "monthly_model_tokens" => Self::MonthlyModelTokens,
            "sandbox_vcpu_millis" => Self::SandboxVcpuMillis,
            "sandbox_memory_mb" => Self::SandboxMemoryMb,
            _ => Self::Other,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Members => "members",
            Self::ApiKeys => "api_keys",
            Self::UiLeases => "ui_leases",
            Self::Sessions => "sessions",
            Self::ConcurrentTurns => "concurrent_turns",
            Self::ConcurrentSandboxes => "concurrent_sandboxes",
            Self::StorageBytes => "storage_bytes",
            Self::MonthlyModelTokens => "monthly_model_tokens",
            Self::SandboxVcpuMillis => "sandbox_vcpu_millis",
            Self::SandboxMemoryMb => "sandbox_memory_mb",
            Self::Other => "other",
        }
    }
}

/// Fixed closed set of authentication methods for `agistack_auth_failures_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMethodLabel {
    Jwt = 0,
    ApiKey = 1,
    DeviceToken = 2,
    Login = 3,
    Ipc = 4,
    Unknown = 5,
}

impl AuthMethodLabel {
    pub const ALL: [Self; 6] = [
        Self::Jwt,
        Self::ApiKey,
        Self::DeviceToken,
        Self::Login,
        Self::Ipc,
        Self::Unknown,
    ];

    pub fn from_auth_method(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "jwt" => Self::Jwt,
            "api_key" => Self::ApiKey,
            "device_token" => Self::DeviceToken,
            "login" => Self::Login,
            "local_ipc" | "ipc" => Self::Ipc,
            _ => Self::Unknown,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Jwt => "jwt",
            Self::ApiKey => "api_key",
            Self::DeviceToken => "device_token",
            Self::Login => "login",
            Self::Ipc => "ipc",
            Self::Unknown => "unknown",
        }
    }
}

/// Fixed closed set of authentication/authorization failure reasons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthFailureReason {
    InvalidCredentials = 0,
    Expired = 1,
    Revoked = 2,
    RateLimited = 3,
    Missing = 4,
    Forbidden = 5,
}

impl AuthFailureReason {
    pub const ALL: [Self; 6] = [
        Self::InvalidCredentials,
        Self::Expired,
        Self::Revoked,
        Self::RateLimited,
        Self::Missing,
        Self::Forbidden,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidCredentials => "invalid_credentials",
            Self::Expired => "expired",
            Self::Revoked => "revoked",
            Self::RateLimited => "rate_limited",
            Self::Missing => "missing",
            Self::Forbidden => "forbidden",
        }
    }
}

/// Fixed closed set of sandbox providers for low-cardinality Prometheus metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxProviderLabel {
    CubeSandbox = 0,
    E2b = 1,
    Docker = 2,
    Local = 3,
    Custom = 4,
}

impl SandboxProviderLabel {
    pub const ALL: [Self; 5] = [
        Self::CubeSandbox,
        Self::E2b,
        Self::Docker,
        Self::Local,
        Self::Custom,
    ];

    pub fn from_provider_id(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "cubesandbox" | "cube" => Self::CubeSandbox,
            "e2b" | "e2b_compat" => Self::E2b,
            "docker" => Self::Docker,
            "local" | "os_local" => Self::Local,
            _ => Self::Custom,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CubeSandbox => "cubesandbox",
            Self::E2b => "e2b",
            Self::Docker => "docker",
            Self::Local => "local",
            Self::Custom => "custom",
        }
    }
}

/// Fixed closed set of sandbox operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxOpLabel {
    Create = 0,
    Exec = 1,
    Fs = 2,
    Pause = 3,
    Resume = 4,
    Destroy = 5,
}

impl SandboxOpLabel {
    pub const ALL: [Self; 6] = [
        Self::Create,
        Self::Exec,
        Self::Fs,
        Self::Pause,
        Self::Resume,
        Self::Destroy,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Exec => "exec",
            Self::Fs => "fs",
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::Destroy => "destroy",
        }
    }
}

/// Fixed closed set of sandbox operation outcomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxResultLabel {
    Ok = 0,
    Error = 1,
    QuotaExceeded = 2,
}

impl SandboxResultLabel {
    pub const ALL: [Self; 3] = [Self::Ok, Self::Error, Self::QuotaExceeded];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
            Self::QuotaExceeded => "quota_exceeded",
        }
    }
}

/// Lock-free fixed-bucket duration histogram storing nanosecond sum and per-bucket counts.
/// Total `_count` is derived directly from `cumulative[+Inf]` so `le="+Inf"` and `_count`
/// can never skew under concurrent HTTP traffic.
#[derive(Debug)]
pub(crate) struct DurationHistogram {
    buckets: [AtomicU64; 12],
    sum_nanos: AtomicU64,
}

impl DurationHistogram {
    pub(crate) fn new() -> Self {
        Self {
            buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            sum_nanos: AtomicU64::new(0),
        }
    }

    pub(crate) fn observe(&self, duration: Duration) {
        let secs = duration.as_secs_f64();
        let idx = HTTP_DURATION_BUCKETS
            .iter()
            .position(|&le| secs <= le)
            .unwrap_or(HTTP_DURATION_BUCKETS.len());
        self.buckets[idx].fetch_add(1, Ordering::Relaxed);
        let nanos = duration.as_nanos().min(u64::MAX as u128) as u64;
        self.sum_nanos.fetch_add(nanos, Ordering::Relaxed);
    }

    pub(crate) fn snapshot(&self) -> ([u64; 12], u64, f64) {
        let mut cumulative = [0u64; 12];
        let mut running = 0u64;
        for (i, slot) in self.buckets.iter().enumerate() {
            running = running.saturating_add(slot.load(Ordering::Relaxed));
            cumulative[i] = running;
        }
        let count = cumulative[HTTP_DURATION_BUCKETS.len()];
        let sum_secs = self.sum_nanos.load(Ordering::Relaxed) as f64 / 1_000_000_000.0;
        (cumulative, count, sum_secs)
    }
}

/// Point-in-time PostgreSQL pool connection stats exposed as `agistack_pg_pool_connections`
/// and `agistack_pg_pool_max_connections`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PgPoolStats {
    pub main_active: u64,
    pub main_idle: u64,
    pub main_max: u64,
    pub lease_active: u64,
    pub lease_idle: u64,
    pub lease_max: u64,
}

/// Render all Host Prometheus metrics in exposition format 0.0.4 strictly in O(1) memory/CPU
/// without executing any live external readiness queries.
pub(crate) fn render_host_prometheus(state: &ApiState) -> String {
    let plugins_status = state.plugin_manager.bootstrap_state().status;
    let cluster_ready = state.plugin_manager.cluster_readiness();
    let plugins_ok = if let Some(ref cr) = cluster_ready {
        cr.is_ready()
    } else {
        !state.require_plugin_bootstrap_ready || plugins_status == BootstrapStatus::Completed
    };
    let external_ok = if state.readiness_check.is_some() {
        state.metrics.cached_ready()
    } else {
        true
    };
    let ready_val = u8::from(!state.is_draining() && plugins_ok && external_ok);
    let active_ws = state.metrics.active_ws_connections();
    let active_sse = state.metrics.active_sse_connections();
    let http_total = state.metrics.http_requests_total();
    let active_plugins = state.kernel.active_manifests().len();
    let uptime_secs = state.metrics.uptime_seconds();
    let plugin_sync_degraded = u8::from(
        plugins_status == BootstrapStatus::Failed
            || state.metrics.is_plugin_sync_degraded()
            || cluster_ready.as_ref().is_some_and(|r| r.degraded),
    );
    let plugin_sync_lag_revisions = cluster_ready.as_ref().map_or(0, |r| r.lag_revisions());
    let plugin_sync_catchup_total = cluster_ready.as_ref().map_or(0, |r| r.catchup_total);

    let mut body = String::with_capacity(4096);
    let _ = writeln!(
        body,
        "# HELP agistack_up Whether the agistack-host process is alive."
    );
    let _ = writeln!(body, "# TYPE agistack_up gauge");
    let _ = writeln!(body, "agistack_up 1");

    let _ = writeln!(
        body,
        "# HELP agistack_ready Whether the agistack-host instance is ready to serve traffic."
    );
    let _ = writeln!(body, "# TYPE agistack_ready gauge");
    let _ = writeln!(body, "agistack_ready {ready_val}");

    let _ = writeln!(
        body,
        "# HELP agistack_active_ws_connections Number of active WebSocket connections."
    );
    let _ = writeln!(body, "# TYPE agistack_active_ws_connections gauge");
    let _ = writeln!(body, "agistack_active_ws_connections {active_ws}");

    let _ = writeln!(
        body,
        "# HELP agistack_active_sse_connections Number of active SSE streams."
    );
    let _ = writeln!(body, "# TYPE agistack_active_sse_connections gauge");
    let _ = writeln!(body, "agistack_active_sse_connections {active_sse}");

    let _ = writeln!(
        body,
        "# HELP agistack_http_requests_total Total HTTP requests handled by the main router."
    );
    let _ = writeln!(body, "# TYPE agistack_http_requests_total counter");
    let _ = writeln!(body, "agistack_http_requests_total {http_total}");

    let _ = writeln!(
        body,
        "# HELP agistack_active_plugins Number of currently active plugins."
    );
    let _ = writeln!(body, "# TYPE agistack_active_plugins gauge");
    let _ = writeln!(body, "agistack_active_plugins {active_plugins}");

    let _ = writeln!(
        body,
        "# HELP agistack_uptime_seconds Process uptime in seconds."
    );
    let _ = writeln!(body, "# TYPE agistack_uptime_seconds gauge");
    let _ = writeln!(body, "agistack_uptime_seconds {uptime_secs}");

    // 1. HTTP requests by method & status class + request duration histogram.
    let _ = writeln!(
        body,
        "# HELP agistack_http_requests_by_class_total Total HTTP responses classified by method and status class."
    );
    let _ = writeln!(body, "# TYPE agistack_http_requests_by_class_total counter");
    for method in HttpMethodLabel::ALL {
        for class in HttpStatusClass::ALL {
            let count = state.metrics.http_class_count(method, class);
            if count > 0 || (method == HttpMethodLabel::Get && class == HttpStatusClass::Class2xx) {
                let _ = writeln!(
                    body,
                    r#"agistack_http_requests_by_class_total{{method="{}",status_class="{}"}} {count}"#,
                    method.as_str(),
                    class.as_str()
                );
            }
        }
    }

    let (buckets, dur_count, dur_sum) = state.metrics.http_duration_snapshot();
    let _ = writeln!(
        body,
        "# HELP agistack_http_request_duration_seconds HTTP request latency distribution in seconds."
    );
    let _ = writeln!(
        body,
        "# TYPE agistack_http_request_duration_seconds histogram"
    );
    for (idx, le) in HTTP_DURATION_BUCKETS.iter().enumerate() {
        let _ = writeln!(
            body,
            r#"agistack_http_request_duration_seconds_bucket{{le="{le}"}} {}"#,
            buckets[idx]
        );
    }
    let _ = writeln!(
        body,
        r#"agistack_http_request_duration_seconds_bucket{{le="+Inf"}} {}"#,
        buckets[HTTP_DURATION_BUCKETS.len()]
    );
    let _ = writeln!(
        body,
        "agistack_http_request_duration_seconds_sum {dur_sum:.6}"
    );
    let _ = writeln!(
        body,
        "agistack_http_request_duration_seconds_count {dur_count}"
    );

    // 2. PostgreSQL connection pool gauges (main & lease pools).
    let pg_stats = state.metrics.pg_pool_stats().unwrap_or_default();
    let _ = writeln!(
        body,
        "# HELP agistack_pg_pool_connections PostgreSQL pool connection counts by pool and state."
    );
    let _ = writeln!(body, "# TYPE agistack_pg_pool_connections gauge");
    let _ = writeln!(
        body,
        r#"agistack_pg_pool_connections{{pool="main",state="active"}} {}"#,
        pg_stats.main_active
    );
    let _ = writeln!(
        body,
        r#"agistack_pg_pool_connections{{pool="main",state="idle"}} {}"#,
        pg_stats.main_idle
    );
    let _ = writeln!(
        body,
        r#"agistack_pg_pool_connections{{pool="lease",state="active"}} {}"#,
        pg_stats.lease_active
    );
    let _ = writeln!(
        body,
        r#"agistack_pg_pool_connections{{pool="lease",state="idle"}} {}"#,
        pg_stats.lease_idle
    );
    let _ = writeln!(
        body,
        "# HELP agistack_pg_pool_max_connections Configured maximum connections per PostgreSQL pool."
    );
    let _ = writeln!(body, "# TYPE agistack_pg_pool_max_connections gauge");
    let _ = writeln!(
        body,
        r#"agistack_pg_pool_max_connections{{pool="main"}} {}"#,
        pg_stats.main_max
    );
    let _ = writeln!(
        body,
        r#"agistack_pg_pool_max_connections{{pool="lease"}} {}"#,
        pg_stats.lease_max
    );

    // 3. Governance denials counter.
    let _ = writeln!(
        body,
        "# HELP agistack_governance_denials_total Total data-plane governance denials by reason."
    );
    let _ = writeln!(body, "# TYPE agistack_governance_denials_total counter");
    for reason in GovernanceDenialReason::ALL {
        let count = state.metrics.governance_denials(reason);
        let _ = writeln!(
            body,
            r#"agistack_governance_denials_total{{reason="{}"}} {count}"#,
            reason.as_str()
        );
    }

    // 4. Quota denials counter by fixed dimension.
    let _ = writeln!(
        body,
        "# HELP agistack_quota_denials_total Total tenant quota denials by resource dimension."
    );
    let _ = writeln!(body, "# TYPE agistack_quota_denials_total counter");
    for dim in QuotaDimensionLabel::ALL {
        let count = state.metrics.quota_denials(dim);
        if count > 0 {
            let _ = writeln!(
                body,
                r#"agistack_quota_denials_total{{dimension="{}"}} {count}"#,
                dim.as_str()
            );
        }
    }

    // 5. Authentication & authorization failures counter.
    let _ = writeln!(
        body,
        "# HELP agistack_auth_failures_total Total authentication and authorization failures by method and reason."
    );
    let _ = writeln!(body, "# TYPE agistack_auth_failures_total counter");
    for method in AuthMethodLabel::ALL {
        for reason in AuthFailureReason::ALL {
            let count = state.metrics.auth_failures(method, reason);
            if count > 0 {
                let _ = writeln!(
                    body,
                    r#"agistack_auth_failures_total{{method="{}",reason="{}"}} {count}"#,
                    method.as_str(),
                    reason.as_str()
                );
            }
        }
    }

    // 6. Sandbox operations counter.
    let _ = writeln!(
        body,
        "# HELP agistack_sandbox_operations_total Total sandbox operations by provider, operation, and result."
    );
    let _ = writeln!(body, "# TYPE agistack_sandbox_operations_total counter");
    for provider in SandboxProviderLabel::ALL {
        for op in SandboxOpLabel::ALL {
            for result in SandboxResultLabel::ALL {
                let count = state.metrics.sandbox_operations(provider, op, result);
                if count > 0 {
                    let _ = writeln!(
                        body,
                        r#"agistack_sandbox_operations_total{{provider="{}",op="{}",result="{}"}} {count}"#,
                        provider.as_str(),
                        op.as_str(),
                        result.as_str()
                    );
                }
            }
        }
    }

    // 7. Plugin sync / bootstrap degraded gauge, revision lag gauge, and catch-up counter.
    let _ = writeln!(
        body,
        "# HELP agistack_plugin_sync_degraded Whether plugin bootstrap or multi-replica plugin sync is degraded (1 = degraded, 0 = healthy)."
    );
    let _ = writeln!(body, "# TYPE agistack_plugin_sync_degraded gauge");
    let _ = writeln!(body, "agistack_plugin_sync_degraded {plugin_sync_degraded}");

    let _ = writeln!(
        body,
        "# HELP agistack_plugin_sync_lag_revisions Number of desired plugin revisions this replica is behind PostgreSQL head."
    );
    let _ = writeln!(body, "# TYPE agistack_plugin_sync_lag_revisions gauge");
    let _ = writeln!(
        body,
        "agistack_plugin_sync_lag_revisions {plugin_sync_lag_revisions}"
    );

    let _ = writeln!(
        body,
        "# HELP agistack_plugin_sync_catchup_total Total single-flight data-plane plugin catch-up passes executed on this replica."
    );
    let _ = writeln!(body, "# TYPE agistack_plugin_sync_catchup_total counter");
    let _ = writeln!(
        body,
        "agistack_plugin_sync_catchup_total {plugin_sync_catchup_total}"
    );

    body
}
