//! Decision D-2 Host telemetry scraping and PlatformSuperadmin-only Host write forwarding:
//! - Bounded SSRF-safe Host `/metrics` scraper (`Fresh`/`Stale`/`Unknown`).
//! - Strictly PlatformSuperadmin-only Host write forwarder forwarding the caller's own verified
//!   bearer token (ZERO god-credentials, ZERO static service tokens).
//! - Re-exports RFC 0001/0002 shared-PG observability readers from `cluster_observability`.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use agistack_admin_contracts::{
    ForwardHostPluginWriteRequest, ForwardHostWorkspaceRecoverRequest, FreshnessState,
    HostForwardResponseDto,
};
use agistack_net_guard::reqwest;
use async_trait::async_trait;
use serde_json::{json, Value};

pub use crate::cluster_observability::{
    ClusterObservabilityReader, InMemoryClusterObservabilityReader, PgClusterObservabilityReader,
};
use crate::error::{AdminError, AdminResult};
use crate::http_guard::{build_ssrf_safe_http_client, extract_url_host};
use crate::kube_mapping::parse_prom_metric_sum;

const HOST_METRICS_TIMEOUT: Duration = Duration::from_secs(2);
const HOST_METRICS_MAX_BYTES: usize = 1_048_576;
const HOST_FORWARD_TIMEOUT: Duration = Duration::from_secs(15);
const HOST_FORWARD_MAX_BYTES: usize = 2 * 1024 * 1024;
const HOST_HTTP_PORT: u16 = 8000;
const HOST_METRICS_PORT: u16 = 9090;

/// Snapshot of scraped cluster Host Prometheus metrics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostMetricsSnapshot {
    pub freshness: FreshnessState,
    pub active_ws_connections: Option<u64>,
    pub active_sse_connections: Option<u64>,
    pub active_plugins: Option<u64>,
    pub error: Option<String>,
}

impl HostMetricsSnapshot {
    pub fn unknown(reason: impl Into<String>) -> Self {
        Self {
            freshness: FreshnessState::Unknown,
            active_ws_connections: None,
            active_sse_connections: None,
            active_plugins: None,
            error: Some(reason.into()),
        }
    }
}

/// Port for scraping target cluster Host `/metrics` via in-cluster Service DNS or override.
#[async_trait]
pub trait HostMetricsScraper: Send + Sync {
    async fn scrape_cluster_host(&self, namespace: &str, cluster_name: &str)
        -> HostMetricsSnapshot;
}

/// SSRF-safe live Host `/metrics` scraper (`http://<cluster>.<ns>.svc.cluster.local:9090/metrics`).
#[derive(Debug, Clone, Default)]
pub struct HttpHostMetricsScraper {
    host_url_override: Option<String>,
}

impl HttpHostMetricsScraper {
    pub fn new(host_url_override: Option<String>) -> Self {
        Self { host_url_override }
    }

    fn resolve_metrics_url(&self, namespace: &str, cluster_name: &str) -> String {
        if let Some(ref base) = self.host_url_override {
            let trimmed = base.trim().trim_end_matches('/');
            return format!("{trimmed}/metrics");
        }
        format!("http://{cluster_name}.{namespace}.svc.cluster.local:{HOST_METRICS_PORT}/metrics")
    }
}

#[async_trait]
impl HostMetricsScraper for HttpHostMetricsScraper {
    async fn scrape_cluster_host(
        &self,
        namespace: &str,
        cluster_name: &str,
    ) -> HostMetricsSnapshot {
        let target_url = self.resolve_metrics_url(namespace, cluster_name);
        let allowed_hosts: Vec<String> = self
            .host_url_override
            .as_deref()
            .and_then(extract_url_host)
            .into_iter()
            .collect();
        let (client, url) = match build_ssrf_safe_http_client(
            &target_url,
            &allowed_hosts,
            HOST_METRICS_TIMEOUT,
            HOST_METRICS_MAX_BYTES,
        )
        .await
        {
            Ok(pair) => pair,
            Err(err) => {
                return HostMetricsSnapshot::unknown(format!(
                    "host metrics URL rejected by net-guard: {err}"
                ));
            }
        };

        match client.get(url).send().await {
            Ok(resp) if resp.status().is_success() => {
                let text = resp.text().await.unwrap_or_default();
                HostMetricsSnapshot {
                    freshness: FreshnessState::Fresh,
                    active_ws_connections: parse_prom_metric_sum(
                        &text,
                        "agistack_active_ws_connections",
                    ),
                    active_sse_connections: parse_prom_metric_sum(
                        &text,
                        "agistack_active_sse_connections",
                    ),
                    active_plugins: parse_prom_metric_sum(&text, "agistack_active_plugins"),
                    error: None,
                }
            }
            Ok(resp) => HostMetricsSnapshot::unknown(format!(
                "host /metrics returned HTTP {}",
                resp.status().as_u16()
            )),
            Err(err) => HostMetricsSnapshot::unknown(format!("host /metrics unreachable: {err}")),
        }
    }
}

/// Offline mock [`HostMetricsScraper`] for unit and router tests.
#[derive(Clone, Default)]
pub struct MockHostMetricsScraper {
    snapshots: Arc<RwLock<BTreeMap<(String, String), HostMetricsSnapshot>>>,
}

impl MockHostMetricsScraper {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_snapshot(&self, namespace: &str, cluster: &str, snap: HostMetricsSnapshot) {
        if let Ok(mut g) = self.snapshots.write() {
            g.insert((namespace.to_string(), cluster.to_string()), snap);
        }
    }
}

#[async_trait]
impl HostMetricsScraper for MockHostMetricsScraper {
    async fn scrape_cluster_host(
        &self,
        namespace: &str,
        cluster_name: &str,
    ) -> HostMetricsSnapshot {
        if let Ok(g) = self.snapshots.read() {
            if let Some(snap) = g.get(&(namespace.to_string(), cluster_name.to_string())) {
                return snap.clone();
            }
        }
        HostMetricsSnapshot::unknown("no mock host metrics configured for cluster")
    }
}

/// Validate a forwarded RFC 0001 plugin write method & path strictly against `/api/v1/plugins/*`.
pub fn validate_plugin_forward_request(
    req: &ForwardHostPluginWriteRequest,
) -> AdminResult<(reqwest::Method, String)> {
    let method_upper = req.method.trim().to_ascii_uppercase();
    let method = match method_upper.as_str() {
        "POST" => reqwest::Method::POST,
        "PUT" => reqwest::Method::PUT,
        "PATCH" => reqwest::Method::PATCH,
        "DELETE" => reqwest::Method::DELETE,
        other => {
            return Err(AdminError::BadRequest(format!(
                "forwarded plugin write method '{other}' must be POST, PUT, PATCH, or DELETE"
            )));
        }
    };
    let path = req.path.trim();
    if !path.starts_with("/api/v1/plugins/")
        || path.contains("..")
        || path.contains("://")
        || path.contains('@')
        || path.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(AdminError::BadRequest(
            "forwarded plugin path must be a clean relative path under /api/v1/plugins/".into(),
        ));
    }
    Ok((method, path.to_string()))
}

/// Port for forwarding PlatformSuperadmin writes to a target cluster Host using ONLY
/// the caller's own verified bearer token.
#[async_trait]
pub trait HostForwardClient: Send + Sync {
    async fn forward_plugin_write(
        &self,
        namespace: &str,
        cluster_name: &str,
        caller_bearer_token: &str,
        trace_id: &str,
        req: &ForwardHostPluginWriteRequest,
    ) -> AdminResult<HostForwardResponseDto>;

    async fn forward_workspace_recover(
        &self,
        namespace: &str,
        cluster_name: &str,
        workspace_id: &str,
        caller_bearer_token: &str,
        trace_id: &str,
        req: &ForwardHostWorkspaceRecoverRequest,
    ) -> AdminResult<HostForwardResponseDto>;
}

/// SSRF-safe live Host write forwarder (Decision D-2).
#[derive(Debug, Clone, Default)]
pub struct HttpHostForwardClient {
    host_url_override: Option<String>,
}

struct ForwardEnvelope<'a> {
    namespace: &'a str,
    cluster_name: &'a str,
    method: reqwest::Method,
    path: &'a str,
    caller_bearer_token: &'a str,
    trace_id: &'a str,
    idempotency_key: Option<&'a str>,
    body: Option<&'a Value>,
}

impl HttpHostForwardClient {
    pub fn new(host_url_override: Option<String>) -> Self {
        Self { host_url_override }
    }

    fn resolve_base_url(&self, namespace: &str, cluster_name: &str) -> String {
        if let Some(ref base) = self.host_url_override {
            return base.trim().trim_end_matches('/').to_string();
        }
        format!("http://{cluster_name}.{namespace}.svc.cluster.local:{HOST_HTTP_PORT}")
    }

    async fn send_forwarded(
        &self,
        env: ForwardEnvelope<'_>,
    ) -> AdminResult<HostForwardResponseDto> {
        let base = self.resolve_base_url(env.namespace, env.cluster_name);
        let full_url = format!("{base}{}", env.path);
        let allowed_hosts: Vec<String> = self
            .host_url_override
            .as_deref()
            .and_then(extract_url_host)
            .into_iter()
            .collect();
        let (client, url) = build_ssrf_safe_http_client(
            &full_url,
            &allowed_hosts,
            HOST_FORWARD_TIMEOUT,
            HOST_FORWARD_MAX_BYTES,
        )
        .await
        .map_err(|e| AdminError::BadGateway(format!("target host URL blocked: {e}")))?;

        let mut builder = client
            .request(env.method, url)
            .header(
                "Authorization",
                format!("Bearer {}", env.caller_bearer_token),
            )
            .header("X-Request-Id", env.trace_id);
        if let Some(idem) = env.idempotency_key.map(str::trim).filter(|s| !s.is_empty()) {
            builder = builder.header("Idempotency-Key", idem);
        }
        if let Some(payload) = env.body {
            builder = builder.json(payload);
        }
        let resp = builder
            .send()
            .await
            .map_err(|e| AdminError::BadGateway(format!("target host unreachable: {e}")))?;
        let upstream_status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let parsed_body =
            serde_json::from_str::<Value>(&text).unwrap_or_else(|_| json!({ "raw_body": text }));
        Ok(HostForwardResponseDto {
            target_cluster: format!("{}/{}", env.namespace, env.cluster_name),
            forwarded_path: env.path.to_string(),
            upstream_status,
            body: parsed_body,
        })
    }
}

#[async_trait]
impl HostForwardClient for HttpHostForwardClient {
    async fn forward_plugin_write(
        &self,
        namespace: &str,
        cluster_name: &str,
        caller_bearer_token: &str,
        trace_id: &str,
        req: &ForwardHostPluginWriteRequest,
    ) -> AdminResult<HostForwardResponseDto> {
        let (method, path) = validate_plugin_forward_request(req)?;
        self.send_forwarded(ForwardEnvelope {
            namespace,
            cluster_name,
            method,
            path: &path,
            caller_bearer_token,
            trace_id,
            idempotency_key: req.idempotency_key.as_deref(),
            body: req.body.as_ref(),
        })
        .await
    }

    async fn forward_workspace_recover(
        &self,
        namespace: &str,
        cluster_name: &str,
        workspace_id: &str,
        caller_bearer_token: &str,
        trace_id: &str,
        req: &ForwardHostWorkspaceRecoverRequest,
    ) -> AdminResult<HostForwardResponseDto> {
        let clean_ws = workspace_id.trim();
        if clean_ws.is_empty()
            || clean_ws.contains('/')
            || clean_ws.contains("..")
            || clean_ws.chars().any(char::is_whitespace)
        {
            return Err(AdminError::BadRequest("invalid workspace_id".into()));
        }
        if !req.confirm_cube_master_checked {
            return Err(AdminError::BadRequest(
                "confirm_cube_master_checked must be true before recovering a reconciling workspace"
                    .into(),
            ));
        }
        let path = format!("/api/v1/p/agistack.cloud-sandbox/workspaces/{clean_ws}/recover");
        let payload = json!({
            "tenant_id": req.tenant_id,
            "reason": req.reason,
            "confirm_cube_master_checked": req.confirm_cube_master_checked,
        });
        self.send_forwarded(ForwardEnvelope {
            namespace,
            cluster_name,
            method: reqwest::Method::POST,
            path: &path,
            caller_bearer_token,
            trace_id,
            idempotency_key: req.idempotency_key.as_deref(),
            body: Some(&payload),
        })
        .await
    }
}

/// Recorded forwarded call captured by [`MockHostForwardClient`] for assertions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedHostForwardCall {
    pub namespace: String,
    pub cluster_name: String,
    pub method: String,
    pub path: String,
    pub bearer_token: String,
}

/// Offline recording mock [`HostForwardClient`] verifying exact bearer token forwarding.
#[derive(Clone, Default)]
pub struct MockHostForwardClient {
    calls: Arc<RwLock<Vec<RecordedHostForwardCall>>>,
}

impl MockHostForwardClient {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn recorded_calls(&self) -> Vec<RecordedHostForwardCall> {
        self.calls.read().map(|g| g.clone()).unwrap_or_default()
    }
}

#[async_trait]
impl HostForwardClient for MockHostForwardClient {
    async fn forward_plugin_write(
        &self,
        namespace: &str,
        cluster_name: &str,
        caller_bearer_token: &str,
        _trace_id: &str,
        req: &ForwardHostPluginWriteRequest,
    ) -> AdminResult<HostForwardResponseDto> {
        let (method, path) = validate_plugin_forward_request(req)?;
        if let Ok(mut g) = self.calls.write() {
            g.push(RecordedHostForwardCall {
                namespace: namespace.to_string(),
                cluster_name: cluster_name.to_string(),
                method: method.as_str().to_string(),
                path: path.clone(),
                bearer_token: caller_bearer_token.to_string(),
            });
        }
        Ok(HostForwardResponseDto {
            target_cluster: format!("{namespace}/{cluster_name}"),
            forwarded_path: path,
            upstream_status: 200,
            body: json!({ "forwarded": true, "ok": true }),
        })
    }

    async fn forward_workspace_recover(
        &self,
        namespace: &str,
        cluster_name: &str,
        workspace_id: &str,
        caller_bearer_token: &str,
        _trace_id: &str,
        req: &ForwardHostWorkspaceRecoverRequest,
    ) -> AdminResult<HostForwardResponseDto> {
        if !req.confirm_cube_master_checked {
            return Err(AdminError::BadRequest(
                "confirm_cube_master_checked must be true before recovering a reconciling workspace"
                    .into(),
            ));
        }
        let path = format!("/api/v1/p/agistack.cloud-sandbox/workspaces/{workspace_id}/recover");
        if let Ok(mut g) = self.calls.write() {
            g.push(RecordedHostForwardCall {
                namespace: namespace.to_string(),
                cluster_name: cluster_name.to_string(),
                method: "POST".into(),
                path: path.clone(),
                bearer_token: caller_bearer_token.to_string(),
            });
        }
        Ok(HostForwardResponseDto {
            target_cluster: format!("{namespace}/{cluster_name}"),
            forwarded_path: path,
            upstream_status: 200,
            body: json!({ "recovered": true, "workspace_id": workspace_id }),
        })
    }
}
