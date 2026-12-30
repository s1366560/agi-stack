//! Pluggable CubeSandbox / external provider admin HTTP client (`CubeSandboxAdminClient`),
//! SSRF-hardened via `agistack-net-guard`, plus offline `MockCubeSandboxClient`.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use agistack_admin_contracts::ExternalProviderDto;
use async_trait::async_trait;
use serde_json::Value;

use crate::error::{AdminError, AdminResult};
use crate::http_guard::{build_ssrf_safe_http_client, extract_url_host};

const PROVIDER_HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const PROVIDER_MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// Normalized remote template record returned by an external provider's `/templates` API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteTemplateInfo {
    pub template_id: String,
    pub alias: Option<String>,
    pub status: String,
    pub vcpu_millis: Option<u64>,
    pub memory_mb: Option<u64>,
    pub disk_mb: Option<u64>,
}

/// Normalized remote sandbox record returned by an external provider's `/sandboxes` API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSandboxInfo {
    pub external_sandbox_id: String,
    pub template_id: String,
    pub state: String,
    pub vcpu_millis: Option<u64>,
    pub memory_mb: Option<u64>,
    pub expires_at_ms: Option<i64>,
}

/// Admin control-plane client for external sandbox providers (never touches `/internal/v1/*`).
#[async_trait]
pub trait CubeSandboxAdminClient: Send + Sync {
    async fn health_check(
        &self,
        provider: &ExternalProviderDto,
        api_key: Option<&str>,
    ) -> AdminResult<String>;

    async fn list_templates(
        &self,
        provider: &ExternalProviderDto,
        api_key: Option<&str>,
    ) -> AdminResult<Vec<RemoteTemplateInfo>>;

    async fn list_sandboxes(
        &self,
        provider: &ExternalProviderDto,
        api_key: Option<&str>,
    ) -> AdminResult<Vec<RemoteSandboxInfo>>;

    async fn terminate_sandbox(
        &self,
        provider: &ExternalProviderDto,
        api_key: Option<&str>,
        external_sandbox_id: &str,
    ) -> AdminResult<()>;
}

/// SSRF-safe live HTTP client calling public CubeAPI / E2B-compatible endpoints.
#[derive(Debug, Clone, Default)]
pub struct HttpCubeSandboxClient;

impl HttpCubeSandboxClient {
    pub fn new() -> Self {
        Self
    }

    fn endpoint_path(provider: &ExternalProviderDto, suffix: &str) -> String {
        let base = provider.endpoint_url.trim().trim_end_matches('/');
        format!("{base}{suffix}")
    }

    fn allowed_hosts(provider: &ExternalProviderDto) -> Vec<String> {
        extract_url_host(&provider.endpoint_url)
            .into_iter()
            .collect()
    }
}

fn parse_templates_payload(val: &Value) -> Vec<RemoteTemplateInfo> {
    let items = val
        .as_array()
        .or_else(|| val.get("templates").and_then(Value::as_array))
        .or_else(|| val.get("items").and_then(Value::as_array))
        .cloned()
        .unwrap_or_default();
    items
        .into_iter()
        .filter_map(|item| {
            let template_id = item
                .get("templateID")
                .or_else(|| item.get("template_id"))
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)?
                .trim()
                .to_string();
            if template_id.is_empty() {
                return None;
            }
            let alias = item
                .get("alias")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    item.get("aliases")
                        .and_then(Value::as_array)
                        .and_then(|a| a.first())
                        .and_then(Value::as_str)
                        .map(str::to_string)
                });
            let status = item
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("ready")
                .to_string();
            let vcpu_millis = item.get("vcpu_millis").and_then(Value::as_u64).or_else(|| {
                item.get("cpuCount")
                    .or_else(|| item.get("cpu_count"))
                    .and_then(Value::as_u64)
                    .map(|c| c.saturating_mul(1000))
            });
            let memory_mb = item
                .get("memoryMB")
                .or_else(|| item.get("memory_mb"))
                .and_then(Value::as_u64);
            let disk_mb = item
                .get("diskSizeMB")
                .or_else(|| item.get("disk_mb"))
                .and_then(Value::as_u64);
            Some(RemoteTemplateInfo {
                template_id,
                alias,
                status,
                vcpu_millis,
                memory_mb,
                disk_mb,
            })
        })
        .collect()
}

fn parse_sandboxes_payload(val: &Value) -> Vec<RemoteSandboxInfo> {
    let items = val
        .as_array()
        .or_else(|| val.get("sandboxes").and_then(Value::as_array))
        .or_else(|| val.get("items").and_then(Value::as_array))
        .cloned()
        .unwrap_or_default();
    items
        .into_iter()
        .filter_map(|item| {
            let external_sandbox_id = item
                .get("sandboxID")
                .or_else(|| item.get("sandbox_id"))
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)?
                .trim()
                .to_string();
            if external_sandbox_id.is_empty() {
                return None;
            }
            let template_id = item
                .get("templateID")
                .or_else(|| item.get("template_id"))
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            let state = item
                .get("state")
                .or_else(|| item.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("running")
                .to_ascii_lowercase();
            let vcpu_millis = item.get("vcpu_millis").and_then(Value::as_u64).or_else(|| {
                item.get("cpuCount")
                    .and_then(Value::as_u64)
                    .map(|c| c.saturating_mul(1000))
            });
            let memory_mb = item
                .get("memoryMB")
                .or_else(|| item.get("memory_mb"))
                .and_then(Value::as_u64);
            let expires_at_ms = item.get("expires_at_ms").and_then(Value::as_i64);
            Some(RemoteSandboxInfo {
                external_sandbox_id,
                template_id,
                state,
                vcpu_millis,
                memory_mb,
                expires_at_ms,
            })
        })
        .collect()
}

#[async_trait]
impl CubeSandboxAdminClient for HttpCubeSandboxClient {
    async fn health_check(
        &self,
        provider: &ExternalProviderDto,
        api_key: Option<&str>,
    ) -> AdminResult<String> {
        let target = Self::endpoint_path(provider, "/health");
        let hosts = Self::allowed_hosts(provider);
        let (client, url) = build_ssrf_safe_http_client(
            &target,
            &hosts,
            PROVIDER_HTTP_TIMEOUT,
            PROVIDER_MAX_RESPONSE_BYTES,
        )
        .await
        .map_err(|e| AdminError::BadGateway(format!("provider endpoint blocked: {e}")))?;
        let mut req = client.get(url);
        if let Some(key) = api_key {
            req = req.header("X-API-Key", key);
        }
        match req.send().await {
            Ok(resp) if resp.status().is_success() => Ok("healthy".into()),
            Ok(resp) if resp.status().as_u16() < 500 => Ok("degraded".into()),
            Ok(_) | Err(_) => Ok("unhealthy".into()),
        }
    }

    async fn list_templates(
        &self,
        provider: &ExternalProviderDto,
        api_key: Option<&str>,
    ) -> AdminResult<Vec<RemoteTemplateInfo>> {
        let target = Self::endpoint_path(provider, "/templates");
        let hosts = Self::allowed_hosts(provider);
        let (client, url) = build_ssrf_safe_http_client(
            &target,
            &hosts,
            PROVIDER_HTTP_TIMEOUT,
            PROVIDER_MAX_RESPONSE_BYTES,
        )
        .await
        .map_err(|e| AdminError::BadGateway(format!("provider endpoint blocked: {e}")))?;
        let mut req = client.get(url);
        if let Some(key) = api_key {
            req = req.header("X-API-Key", key);
        }
        let resp = req.send().await.map_err(|e| {
            AdminError::BadGateway(format!("provider templates request failed: {e}"))
        })?;
        if !resp.status().is_success() {
            return Err(AdminError::BadGateway(format!(
                "provider /templates returned HTTP {}",
                resp.status().as_u16()
            )));
        }
        let payload: Value = resp.json().await.map_err(|e| {
            AdminError::BadGateway(format!("invalid provider /templates JSON: {e}"))
        })?;
        Ok(parse_templates_payload(&payload))
    }

    async fn list_sandboxes(
        &self,
        provider: &ExternalProviderDto,
        api_key: Option<&str>,
    ) -> AdminResult<Vec<RemoteSandboxInfo>> {
        let target = Self::endpoint_path(provider, "/sandboxes");
        let hosts = Self::allowed_hosts(provider);
        let (client, url) = build_ssrf_safe_http_client(
            &target,
            &hosts,
            PROVIDER_HTTP_TIMEOUT,
            PROVIDER_MAX_RESPONSE_BYTES,
        )
        .await
        .map_err(|e| AdminError::BadGateway(format!("provider endpoint blocked: {e}")))?;
        let mut req = client.get(url);
        if let Some(key) = api_key {
            req = req.header("X-API-Key", key);
        }
        let resp = req.send().await.map_err(|e| {
            AdminError::BadGateway(format!("provider sandboxes request failed: {e}"))
        })?;
        if !resp.status().is_success() {
            return Err(AdminError::BadGateway(format!(
                "provider /sandboxes returned HTTP {}",
                resp.status().as_u16()
            )));
        }
        let payload: Value = resp.json().await.map_err(|e| {
            AdminError::BadGateway(format!("invalid provider /sandboxes JSON: {e}"))
        })?;
        Ok(parse_sandboxes_payload(&payload))
    }

    async fn terminate_sandbox(
        &self,
        provider: &ExternalProviderDto,
        api_key: Option<&str>,
        external_sandbox_id: &str,
    ) -> AdminResult<()> {
        let clean_id = external_sandbox_id.trim();
        if clean_id.is_empty()
            || clean_id.contains('/')
            || clean_id.contains("..")
            || clean_id.chars().any(char::is_whitespace)
        {
            return Err(AdminError::BadRequest(
                "external_sandbox_id contains invalid path characters".into(),
            ));
        }
        let target = Self::endpoint_path(provider, &format!("/sandboxes/{clean_id}"));
        let hosts = Self::allowed_hosts(provider);
        let (client, url) = build_ssrf_safe_http_client(
            &target,
            &hosts,
            PROVIDER_HTTP_TIMEOUT,
            PROVIDER_MAX_RESPONSE_BYTES,
        )
        .await
        .map_err(|e| AdminError::BadGateway(format!("provider endpoint blocked: {e}")))?;
        let mut req = client.delete(url);
        if let Some(key) = api_key {
            req = req.header("X-API-Key", key);
        }
        let resp = req.send().await.map_err(|e| {
            AdminError::BadGateway(format!("provider terminate request failed: {e}"))
        })?;
        if resp.status().is_success() || resp.status().as_u16() == 404 {
            Ok(())
        } else {
            Err(AdminError::BadGateway(format!(
                "provider terminate returned HTTP {}",
                resp.status().as_u16()
            )))
        }
    }
}

#[derive(Default)]
struct MockCubeSandboxState {
    templates: BTreeMap<String, Vec<RemoteTemplateInfo>>,
    sandboxes: BTreeMap<String, Vec<RemoteSandboxInfo>>,
    terminated: Vec<(String, String)>,
}

/// Deterministic offline [`CubeSandboxAdminClient`] for unit & router integration tests.
#[derive(Clone, Default)]
pub struct MockCubeSandboxClient {
    inner: Arc<RwLock<MockCubeSandboxState>>,
}

impl MockCubeSandboxClient {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_templates(&self, provider_id: &str, templates: Vec<RemoteTemplateInfo>) {
        if let Ok(mut g) = self.inner.write() {
            g.templates.insert(provider_id.to_string(), templates);
        }
    }

    pub fn set_sandboxes(&self, provider_id: &str, sandboxes: Vec<RemoteSandboxInfo>) {
        if let Ok(mut g) = self.inner.write() {
            g.sandboxes.insert(provider_id.to_string(), sandboxes);
        }
    }

    pub fn terminated_calls(&self) -> Vec<(String, String)> {
        self.inner
            .read()
            .map(|g| g.terminated.clone())
            .unwrap_or_default()
    }
}

#[async_trait]
impl CubeSandboxAdminClient for MockCubeSandboxClient {
    async fn health_check(
        &self,
        _provider: &ExternalProviderDto,
        _api_key: Option<&str>,
    ) -> AdminResult<String> {
        Ok("healthy".into())
    }

    async fn list_templates(
        &self,
        provider: &ExternalProviderDto,
        _api_key: Option<&str>,
    ) -> AdminResult<Vec<RemoteTemplateInfo>> {
        let g = self
            .inner
            .read()
            .map_err(|_| AdminError::Internal("mock cubesandbox lock poisoned".into()))?;
        Ok(g.templates
            .get(&provider.provider_id)
            .cloned()
            .unwrap_or_default())
    }

    async fn list_sandboxes(
        &self,
        provider: &ExternalProviderDto,
        _api_key: Option<&str>,
    ) -> AdminResult<Vec<RemoteSandboxInfo>> {
        let g = self
            .inner
            .read()
            .map_err(|_| AdminError::Internal("mock cubesandbox lock poisoned".into()))?;
        Ok(g.sandboxes
            .get(&provider.provider_id)
            .cloned()
            .unwrap_or_default())
    }

    async fn terminate_sandbox(
        &self,
        provider: &ExternalProviderDto,
        _api_key: Option<&str>,
        external_sandbox_id: &str,
    ) -> AdminResult<()> {
        let mut g = self
            .inner
            .write()
            .map_err(|_| AdminError::Internal("mock cubesandbox lock poisoned".into()))?;
        g.terminated.push((
            provider.provider_id.clone(),
            external_sandbox_id.to_string(),
        ));
        if let Some(list) = g.sandboxes.get_mut(&provider.provider_id) {
            list.retain(|s| s.external_sandbox_id != external_sandbox_id);
        }
        Ok(())
    }
}
