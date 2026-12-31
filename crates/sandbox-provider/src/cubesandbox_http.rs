//! SSRF-validated HTTP transport (`agistack-net-guard`), bounded streaming `envd`
//! process reader, HTTP outage classification, and remote `SendSignal` kill helper
//! for `CubeSandboxProvider`.

use std::net::IpAddr;
use std::time::Duration;

use agistack_net_guard::url;
#[cfg(test)]
use agistack_net_guard::ValidatedHttpClient;
use agistack_net_guard::{
    read_response_bytes_truncated, validate_url_static, NetGuardError, NetGuardPolicy,
};
use reqwest::header::HeaderMap;
use serde_json::json;

use crate::cubesandbox_config::CubeSandboxConfig;
#[cfg(test)]
pub(crate) use crate::cubesandbox_parse::parse_envd_process_response_bounded;
use crate::cubesandbox_parse::{
    append_rolling_tail, consume_ndjson_line, extract_unescaped_tail_exit_code,
    parse_envd_process_response_bounded as parse_bounded_body, scan_pid_from_lines,
    NdjsonStreamState, ParsedEnvdExec,
};
use crate::provider::{SandboxProviderError, SandboxProviderResult};

pub(crate) const CUBE_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
pub(crate) const DEFAULT_CUBE_MAX_OUTPUT_BYTES: usize = 256 * 1024;
pub(crate) const MAX_CUBE_JSON_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_CUBE_FILE_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const MAX_CUBE_ERR_BYTES: usize = 16 * 1024;
const MAX_CUBE_WIRE_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_TOTAL_STREAM_DRAIN_BYTES: usize = 64 * 1024 * 1024;
const UNARY_TAIL_BYTES: usize = 4096;

pub(crate) enum EnvdStreamOutcome {
    Completed(ParsedEnvdExec),
    TimedOut { observed_pid: Option<u32> },
    Transport(String),
    Execution(String),
}

/// Operator-configured CubeSandbox endpoint scope permitting VPC/private-network
/// traffic strictly to the configured control-plane API, proxy node, or `*.domain`
/// `envd` virtual hosts without weakening process-wide `NetGuardPolicy::global()`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct CubeEndpointScope {
    pub api_host: Option<String>,
    pub proxy_host: Option<String>,
    pub domain: Option<String>,
}

fn normalize_host(raw: &str) -> Option<String> {
    let cleaned = raw
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    (!cleaned.is_empty()).then_some(cleaned)
}

fn is_loopback_host(host: &str) -> bool {
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    host.parse::<IpAddr>().is_ok_and(|ip| match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    })
}

impl CubeEndpointScope {
    pub(crate) fn from_config(cfg: &CubeSandboxConfig) -> Self {
        let api_host = url::Url::parse(cfg.api_url.trim())
            .ok()
            .and_then(|u| u.host_str().and_then(normalize_host));
        let proxy_host = cfg.proxy_node_ip.as_deref().and_then(normalize_host);
        let domain = normalize_host(&cfg.domain);
        Self {
            api_host,
            proxy_host,
            domain,
        }
    }

    pub(crate) fn matched_allow_loopback(&self, raw_url: &str) -> Option<bool> {
        self.match_request_host(raw_url)
            .map(|h| is_loopback_host(&h))
    }

    fn match_request_host(&self, raw_url: &str) -> Option<String> {
        let parsed = url::Url::parse(raw_url.trim()).ok()?;
        let req_host = parsed.host_str().and_then(normalize_host)?;
        if self.api_host.as_deref() == Some(req_host.as_str())
            || self.proxy_host.as_deref() == Some(req_host.as_str())
        {
            return Some(req_host);
        }
        if let Some(domain) = self.domain.as_deref() {
            if req_host.ends_with(&format!(".{domain}")) {
                return Some(req_host);
            }
        }
        None
    }
}

/// Ensure TCP/TLS connect timeout always expires strictly before `exec_timeout_ms`
/// (minimum `timeout_ms` is 500ms -> 250ms connect timeout, leaving a 250ms margin)
/// while remaining capped at [`CUBE_CONNECT_TIMEOUT`] (3s).
pub(crate) fn cube_exec_connect_timeout(exec_timeout_ms: u64) -> Duration {
    CUBE_CONNECT_TIMEOUT.min(Duration::from_millis((exec_timeout_ms / 2).max(200)))
}

pub(crate) fn is_cube_outage_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 502..=504)
}

pub(crate) fn classify_cube_http_error(
    provider_id: &str,
    op: &str,
    status: reqwest::StatusCode,
    detail: Option<&str>,
) -> SandboxProviderError {
    let msg = match detail.map(str::trim).filter(|s| !s.is_empty()) {
        Some(body) => format!("{op} ({status}): {body}"),
        None => format!("{op} ({status})"),
    };
    if is_cube_outage_status(status) {
        SandboxProviderError::Unavailable(provider_id.to_string(), msg)
    } else {
        SandboxProviderError::Execution(msg)
    }
}

/// Build the per-request [`NetGuardPolicy`] for CubeSandbox control-plane and `envd` traffic.
///
/// When `raw_url` targets an operator-configured CubeSandbox host (`api_url` host,
/// `proxy_node_ip`, or `*.<domain>`), allows private RFC1918/ULA IPs (and loopback ONLY
/// when the matched configured endpoint itself is loopback/localhost) while unconditionally
/// blocking cloud metadata/link-local/special IPs, redirects, and system proxies.
/// For any host outside `scope`, falls back fail-closed to `NetGuardPolicy::global()`.
pub(crate) fn cube_net_guard_policy(
    raw_url: &str,
    scope: &CubeEndpointScope,
    timeout: Duration,
    max_response_bytes: usize,
) -> NetGuardPolicy {
    let base = if let Some(matched_host) = scope.match_request_host(raw_url) {
        NetGuardPolicy::strict()
            .with_allow_private_ips(true)
            .with_allow_loopback(is_loopback_host(&matched_host))
    } else {
        NetGuardPolicy::global()
    };
    base.with_allow_special_ips(false)
        .with_follow_redirects(false)
        .with_allow_system_proxy(false)
        .with_connect_timeout(CUBE_CONNECT_TIMEOUT)
        .with_timeout(timeout)
        .with_max_response_bytes(max_response_bytes)
}

/// Static constructor validation rejecting disallowed schemes and cloud metadata/special IPs
/// while still allowing loopback/private endpoints to construct cleanly during Cloud boot.
pub(crate) fn validate_cube_endpoint_static(raw_url: &str) -> SandboxProviderResult<()> {
    let policy = NetGuardPolicy::strict()
        .with_allow_loopback(true)
        .with_allow_private_ips(true)
        .with_allow_special_ips(false)
        .with_follow_redirects(false)
        .with_allow_system_proxy(false);
    validate_url_static(raw_url, &policy)
        .map(|_| ())
        .map_err(|e| SandboxProviderError::InvalidConfig(e.to_string()))
}

pub(crate) fn map_net_guard_err(err: NetGuardError) -> SandboxProviderError {
    SandboxProviderError::Transport(err.to_string())
}

#[cfg(test)]
pub(crate) async fn prepare_cube_request(
    url: &str,
    scope: &CubeEndpointScope,
    timeout: Duration,
    max_response_bytes: usize,
) -> SandboxProviderResult<(reqwest::Client, url::Url)> {
    let policy = cube_net_guard_policy(url, scope, timeout, max_response_bytes);
    ValidatedHttpClient::new(policy)
        .prepare_url(url)
        .await
        .map_err(map_net_guard_err)
}

pub(crate) async fn read_bounded_err_text(resp: reqwest::Response) -> String {
    match read_response_bytes_truncated(resp, MAX_CUBE_ERR_BYTES).await {
        Ok(body) => String::from_utf8_lossy(&body.bytes).into_owned(),
        Err(_) => String::new(),
    }
}

/// Stream an `envd` `/process.Process/Start` HTTP response with a hard wall-clock deadline and
/// bounded output buffers. Older emulators can still return unary JSON or NDJSON.
pub(crate) async fn stream_and_parse_envd_process(
    mut resp: reqwest::Response,
    deadline: tokio::time::Instant,
    max_output_bytes: usize,
) -> EnvdStreamOutcome {
    let max_output_bytes = max_output_bytes.max(1024);
    let mime = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.split(';').next())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if mime == crate::cubesandbox_connect::CONNECT_JSON {
        return crate::cubesandbox_connect::read_stream(resp, deadline, max_output_bytes).await;
    }
    if mime.starts_with("application/connect+") {
        return EnvdStreamOutcome::Execution("unsupported envd Connect content type".into());
    }
    let unary_wire_limit = max_output_bytes
        .saturating_mul(3)
        .saturating_add(64 * 1024)
        .min(MAX_CUBE_WIRE_BYTES);
    let max_ndjson_line_bytes = max_output_bytes
        .saturating_mul(2)
        .saturating_add(64 * 1024)
        .min(4 * 1024 * 1024);

    let mut ndjson_mode = false;
    let mut ndjson_state = NdjsonStreamState::default();
    let mut line_buf: Vec<u8> = Vec::new();
    let mut line_overflowing = false;

    let mut unary_prefix = Vec::with_capacity(unary_wire_limit.min(64 * 1024));
    let mut unary_wire_truncated = false;
    let mut unary_tail: Vec<u8> = Vec::new();
    let mut total_bytes_read: usize = 0;
    let mut stream_cap_hit = false;

    loop {
        match tokio::time::timeout_at(deadline, resp.chunk()).await {
            Err(_) => {
                let pid = ndjson_state
                    .observed_pid
                    .or_else(|| scan_pid_from_lines(&line_buf));
                return EnvdStreamOutcome::TimedOut { observed_pid: pid };
            }
            Ok(Err(err)) => return EnvdStreamOutcome::Transport(err.to_string()),
            Ok(Ok(None)) => break,
            Ok(Ok(Some(chunk))) => {
                let remaining_total = MAX_TOTAL_STREAM_DRAIN_BYTES.saturating_sub(total_bytes_read);
                let slice: &[u8] = if chunk.len() > remaining_total {
                    stream_cap_hit = true;
                    &chunk[..remaining_total]
                } else {
                    &chunk[..]
                };
                total_bytes_read = total_bytes_read.saturating_add(slice.len());

                if !ndjson_mode {
                    if !unary_wire_truncated {
                        let rem = unary_wire_limit.saturating_sub(unary_prefix.len());
                        if slice.len() > rem {
                            unary_prefix.extend_from_slice(&slice[..rem]);
                            unary_wire_truncated = true;
                            append_rolling_tail(&mut unary_tail, &slice[rem..], UNARY_TAIL_BYTES);
                        } else {
                            unary_prefix.extend_from_slice(slice);
                        }
                    } else {
                        append_rolling_tail(&mut unary_tail, slice, UNARY_TAIL_BYTES);
                    }
                }

                for &b in slice {
                    if b == b'\n' {
                        consume_ndjson_line(
                            &line_buf,
                            line_overflowing,
                            &mut ndjson_state,
                            max_output_bytes,
                        );
                        if ndjson_state.parsed_any && !ndjson_mode {
                            ndjson_mode = true;
                            unary_prefix.clear();
                            unary_prefix.shrink_to_fit();
                            unary_tail.clear();
                            unary_tail.shrink_to_fit();
                        }
                        line_buf.clear();
                        line_overflowing = false;
                    } else if !line_overflowing {
                        if line_buf.len() < max_ndjson_line_bytes {
                            line_buf.push(b);
                        } else {
                            line_overflowing = true;
                        }
                    }
                }

                if stream_cap_hit {
                    break;
                }
            }
        }
    }

    if !line_buf.is_empty() {
        consume_ndjson_line(
            &line_buf,
            line_overflowing,
            &mut ndjson_state,
            max_output_bytes,
        );
        if ndjson_state.parsed_any {
            ndjson_mode = true;
        }
    }

    if ndjson_mode {
        let exit_code = if stream_cap_hit && !ndjson_state.saw_end {
            ndjson_state.stdout_truncated = true;
            ndjson_state.stderr_truncated = true;
            ndjson_state.exit_code.unwrap_or(-1)
        } else {
            ndjson_state.exit_code.unwrap_or(0)
        };
        return EnvdStreamOutcome::Completed(ParsedEnvdExec {
            exit_code,
            stdout: ndjson_state.stdout,
            stderr: ndjson_state.stderr,
            stdout_truncated: ndjson_state.stdout_truncated,
            stderr_truncated: ndjson_state.stderr_truncated,
        });
    }

    let mut parsed = parse_bounded_body(
        &unary_prefix,
        unary_wire_truncated || stream_cap_hit,
        max_output_bytes,
    );
    if unary_wire_truncated && !stream_cap_hit && parsed.exit_code == -1 {
        if let Some(code) = extract_unescaped_tail_exit_code(&unary_tail) {
            parsed.exit_code = code;
        }
    }
    EnvdStreamOutcome::Completed(parsed)
}

/// Best-effort remote `SIGNAL_SIGKILL` to `envd` on exec timeout using either the observed PID
/// or the per-execution `tag` sent in `process.Process/Start`.
pub(crate) async fn send_envd_kill_signal(
    pool: &crate::cubesandbox_client::CubeHttpClientPool,
    envd_base: &str,
    scope: &CubeEndpointScope,
    headers: &HeaderMap,
    observed_pid: Option<u32>,
    tag: &str,
) {
    let url = format!(
        "{}/process.Process/SendSignal",
        envd_base.trim_end_matches('/')
    );
    let Ok((client, validated_url)) =
        pool.prepare_request(&url, scope, Duration::from_secs(2), MAX_CUBE_ERR_BYTES)
    else {
        return;
    };
    let process_selector = match observed_pid {
        Some(pid) => json!({ "pid": pid }),
        None => json!({ "tag": tag }),
    };
    let payload = json!({
        "process": process_selector,
        "signal": "SIGNAL_SIGKILL",
    });
    let _ = client
        .post(validated_url)
        .headers(headers.clone())
        .json(&payload)
        .send()
        .await;
}

#[cfg(test)]
mod tests {
    use agistack_net_guard::{with_global_policy_async, GlobalNetworkPolicyConfig};

    use super::*;

    #[tokio::test]
    async fn scoped_policy_allows_configured_private_vpc_hosts_and_blocks_imds_and_unconfigured_hosts(
    ) {
        with_global_policy_async(GlobalNetworkPolicyConfig::strict(), || async {
            let cfg = CubeSandboxConfig {
                api_url: "http://10.20.30.40:3000".into(),
                proxy_node_ip: Some("10.20.30.41".into()),
                proxy_port: 80,
                domain: "cube.vpc.example".into(),
                ..Default::default()
            };
            let scope = CubeEndpointScope::from_config(&cfg);

            // Configured private API host and proxy host succeed under global strict().
            assert!(prepare_cube_request(
                "http://10.20.30.40:3000/sandboxes",
                &scope,
                Duration::from_secs(2),
                MAX_CUBE_JSON_BYTES,
            )
            .await
            .is_ok());
            assert!(prepare_cube_request(
                "http://10.20.30.41:80/health",
                &scope,
                Duration::from_secs(2),
                MAX_CUBE_JSON_BYTES,
            )
            .await
            .is_ok());

            // Configured private endpoint MUST NOT enable loopback or special/metadata IPs.
            let api_policy = cube_net_guard_policy(
                "http://10.20.30.40:3000/sandboxes",
                &scope,
                Duration::from_secs(2),
                MAX_CUBE_JSON_BYTES,
            );
            assert!(api_policy.allow_private_ips);
            assert!(!api_policy.allow_loopback);
            assert!(!api_policy.allow_special_ips);
            assert!(!api_policy.follow_redirects);
            assert!(!api_policy.allow_system_proxy);

            // Wildcard `*.<domain>` allows private IPs (without loopback/special IPs).
            let envd_policy = cube_net_guard_policy(
                "https://49983-sbx1.cube.vpc.example/files",
                &scope,
                Duration::from_secs(2),
                MAX_CUBE_JSON_BYTES,
            );
            assert!(envd_policy.allow_private_ips);
            assert!(!envd_policy.allow_loopback);
            assert!(!envd_policy.allow_special_ips);

            // Unconfigured private IP, loopback, link-local, IMDS, and metadata hosts MUST fail closed.
            for blocked in [
                "http://10.99.99.99:3000/sandboxes",
                "http://192.168.1.10:3000/sandboxes",
                "http://127.0.0.1:3000/sandboxes",
                "http://169.254.169.254/latest/meta-data/",
                "http://[fe80::1]/",
                "http://metadata.google.internal/computeMetadata/v1/",
                "http://metadata.azure.com/metadata/instance",
            ] {
                let err = prepare_cube_request(
                    blocked,
                    &scope,
                    Duration::from_secs(2),
                    MAX_CUBE_JSON_BYTES,
                )
                .await
                .unwrap_err();
                assert!(
                    err.to_string().contains("SSRF_DENIED"),
                    "expected SSRF_DENIED for out-of-scope or metadata URL '{blocked}', got: {err}"
                );
            }
        })
        .await;
    }
}
