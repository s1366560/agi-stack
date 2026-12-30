//! Pooled SSRF-validated HTTP client cache, bounded idempotent retry runner,
//! and strict path-segment ID validation for [`crate::CubeSandboxProvider`].

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::RwLock;
use std::time::Duration;

use agistack_net_guard::url;
use agistack_net_guard::{global_policy_revision, validate_url_static, ValidatedHttpClient};
use reqwest::StatusCode;

use crate::cubesandbox_http::{cube_net_guard_policy, map_net_guard_err, CubeEndpointScope};
use crate::provider::{SandboxProviderError, SandboxProviderResult};

/// Maximum path-segment identifier length for CubeSandbox IDs.
pub(crate) const MAX_CUBE_PATH_ID_LEN: usize = 128;

/// Maximum attempts for strictly idempotent CubeSandbox requests (`GET`, `DELETE`, health).
pub(crate) const MAX_IDEMPOTENT_ATTEMPTS: usize = 3;

/// Exponential backoff delays between retry attempts for idempotent requests.
const IDEMPOTENT_RETRY_DELAYS_MS: [u64; 3] = [100, 250, 500];

const MAX_POOLED_CLIENTS: usize = 16;

/// Strictly validate `sandbox_id`, `snapshot_id`, or `volume_id` before interpolating into
/// any CubeSandbox URL path segment.
///
/// Accepts strictly non-empty ASCII `[A-Za-z0-9._-]` (`<= 128` chars), rejecting `.`, `..`,
/// any `..` traversal sequence, `/`, `?`, `#`, whitespace, and control characters.
pub(crate) fn validate_cube_path_id<'a>(kind: &str, id: &'a str) -> SandboxProviderResult<&'a str> {
    if id.is_empty() || id.len() > MAX_CUBE_PATH_ID_LEN {
        return Err(SandboxProviderError::InvalidConfig(format!(
            "invalid {kind}: must be 1..={MAX_CUBE_PATH_ID_LEN} ASCII [A-Za-z0-9._-] characters"
        )));
    }
    if id == "." || id == ".." || id.contains("..") {
        return Err(SandboxProviderError::InvalidConfig(format!(
            "invalid {kind}: path traversal segments are disallowed"
        )));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(SandboxProviderError::InvalidConfig(format!(
            "invalid {kind}: must contain strictly ASCII [A-Za-z0-9._-] characters"
        )));
    }
    Ok(id)
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct PooledClientKey {
    scope: CubeEndpointScope,
    global_policy_rev: u64,
    scoped_allow_loopback: Option<bool>,
    apply_total_timeout: bool,
    connect_timeout_ms: u64,
    timeout_ms: u64,
}

/// Reusable `reqwest::Client` pool enforcing `PolicyValidatingDnsResolver` and SSRF rules,
/// automatically invalidated when [`CubeEndpointScope`] or `agistack_net_guard::global_policy_revision()`
/// changes.
#[derive(Default)]
pub(crate) struct CubeHttpClientPool {
    clients: RwLock<BTreeMap<PooledClientKey, reqwest::Client>>,
    build_count: AtomicUsize,
}

impl CubeHttpClientPool {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(crate) fn build_count(&self) -> usize {
        self.build_count.load(Ordering::SeqCst)
    }

    pub(crate) fn invalidate(&self) {
        if let Ok(mut guard) = self.clients.write() {
            guard.clear();
        }
    }

    pub(crate) fn prepare_request(
        &self,
        raw_url: &str,
        scope: &CubeEndpointScope,
        timeout: Duration,
        max_response_bytes: usize,
    ) -> SandboxProviderResult<(reqwest::Client, url::Url)> {
        self.prepare_inner(raw_url, scope, None, timeout, max_response_bytes, true)
    }

    pub(crate) fn prepare_streaming_request(
        &self,
        raw_url: &str,
        scope: &CubeEndpointScope,
        connect_timeout: Duration,
        max_response_bytes: usize,
    ) -> SandboxProviderResult<(reqwest::Client, url::Url)> {
        self.prepare_inner(
            raw_url,
            scope,
            Some(connect_timeout),
            Duration::from_secs(300),
            max_response_bytes,
            false,
        )
    }

    fn prepare_inner(
        &self,
        raw_url: &str,
        scope: &CubeEndpointScope,
        connect_timeout_override: Option<Duration>,
        timeout: Duration,
        max_response_bytes: usize,
        apply_total_timeout: bool,
    ) -> SandboxProviderResult<(reqwest::Client, url::Url)> {
        // Capture the revision BEFORE reading global policy so a concurrent update
        // cannot cache a client built from an older policy under a newer revision key.
        let rev = global_policy_revision();
        let mut policy = cube_net_guard_policy(raw_url, scope, timeout, max_response_bytes);
        if let Some(ct) = connect_timeout_override {
            policy = policy.with_connect_timeout(ct);
        }
        let validated_url = validate_url_static(raw_url, &policy).map_err(map_net_guard_err)?;
        let key = PooledClientKey {
            scope: scope.clone(),
            global_policy_rev: rev,
            scoped_allow_loopback: scope.matched_allow_loopback(raw_url),
            apply_total_timeout,
            connect_timeout_ms: policy.connect_timeout.as_millis() as u64,
            timeout_ms: if apply_total_timeout {
                timeout.as_millis() as u64
            } else {
                0
            },
        };

        if let Ok(guard) = self.clients.read() {
            if let Some(client) = guard.get(&key) {
                return Ok((client.clone(), validated_url));
            }
        }

        let client = ValidatedHttpClient::new(policy)
            .build_pooled_client(apply_total_timeout)
            .map_err(map_net_guard_err)?;
        self.build_count.fetch_add(1, Ordering::SeqCst);

        if let Ok(mut guard) = self.clients.write() {
            // Drop stale revisions/scopes immediately so old TLS pools are released promptly.
            guard.retain(|k, _| k.global_policy_rev == rev && k.scope == *scope);
            if guard.len() >= MAX_POOLED_CLIENTS {
                guard.clear();
            }
            guard.insert(key, client.clone());
        }
        Ok((client, validated_url))
    }
}

pub(crate) fn is_retryable_status(status: StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 502 | 503 | 504)
}

/// Execute a strictly idempotent HTTP request (`GET`, `DELETE`, health probe) with bounded
/// exponential backoff retries (up to 3 total attempts) on transient transport errors or
/// retryable status codes (`429`, `502`, `503`, `504`).
///
/// Never retries SSRF policy rejections (`SSRF_DENIED`) and must NEVER be used for
/// non-idempotent mutations (`POST /sandboxes`, `exec`, etc.).
pub(crate) async fn send_idempotent_with_retry<F, Fut>(
    mut send_once: F,
) -> SandboxProviderResult<reqwest::Response>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<reqwest::Response, reqwest::Error>>,
{
    let mut attempt = 0usize;
    loop {
        match send_once().await {
            Ok(resp) => {
                if attempt + 1 < MAX_IDEMPOTENT_ATTEMPTS && is_retryable_status(resp.status()) {
                    let delay_ms = IDEMPOTENT_RETRY_DELAYS_MS
                        .get(attempt)
                        .copied()
                        .unwrap_or(500);
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    continue;
                }
                return Ok(resp);
            }
            Err(err) => {
                let msg = err.to_string();
                if msg.contains("SSRF_DENIED") || attempt + 1 >= MAX_IDEMPOTENT_ATTEMPTS {
                    return Err(SandboxProviderError::Transport(msg));
                }
                let delay_ms = IDEMPOTENT_RETRY_DELAYS_MS
                    .get(attempt)
                    .copied()
                    .unwrap_or(500);
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
        }
    }
}
