//! Pinned HTTP client builder, fail-closed DNS resolver, and bounded streaming body readers.

use std::net::SocketAddr;
use std::sync::Arc;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use serde::de::DeserializeOwned;
use url::Url;

use crate::{
    validate_and_resolve, validate_hostname, validate_ip, NetGuardError, NetGuardPolicy,
    ValidatedTarget,
};

/// DNS resolver that unconditionally fails closed for any unpinned domain lookup.
///
/// Paired with `reqwest::ClientBuilder::resolve_to_addrs(domain, addrs)`, `reqwest`
/// resolves the single validated domain strictly from its pinned override list while
/// rejecting any accidental resolution of any other hostname.
struct FailClosedDnsResolver;

impl Resolve for FailClosedDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let err = std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("SSRF_DENIED: unpinned DNS lookup blocked for '{host}'"),
            );
            Err(Box::new(err) as Box<dyn std::error::Error + Send + Sync>)
        })
    }
}

/// Async DNS resolver enforcing [`NetGuardPolicy`] on every DNS lookup, including
/// redirect hops when `follow_redirects` is enabled.
///
/// Pre-seeded with the initial validated target's pinned `(domain, addrs)` so the
/// first hop never suffers a DNS-rebinding TOCTOU window between `validate_and_resolve`
/// and TCP connect. Any redirect hop to another domain resolves via
/// `tokio::net::lookup_host` and fails closed if zero addresses are returned or if
/// ANY returned IP violates `policy`.
struct PolicyValidatingDnsResolver {
    policy: NetGuardPolicy,
    pinned: Option<(String, Vec<SocketAddr>)>,
}

impl PolicyValidatingDnsResolver {
    fn new(policy: NetGuardPolicy, pinned: Option<(String, Vec<SocketAddr>)>) -> Self {
        let normalized_pinned = pinned.map(|(domain, addrs)| {
            let key = domain.trim_end_matches('.').to_ascii_lowercase();
            // Port 0 tells hyper/reqwest to substitute the URL's actual destination port
            // even if a redirect stays on the same domain with a different port.
            let zero_port_addrs = addrs
                .into_iter()
                .map(|a| SocketAddr::new(a.ip(), 0))
                .collect();
            (key, zero_port_addrs)
        });
        Self {
            policy,
            pinned: normalized_pinned,
        }
    }
}

fn validate_resolved_addrs(
    host: &str,
    addrs: &[SocketAddr],
    policy: &NetGuardPolicy,
) -> Result<Vec<SocketAddr>, NetGuardError> {
    if addrs.is_empty() {
        return Err(NetGuardError::NoResolvedAddresses {
            host: host.to_owned(),
        });
    }
    let mut deduped = Vec::with_capacity(addrs.len());
    for addr in addrs {
        let normalized = SocketAddr::new(addr.ip(), 0);
        if !deduped.contains(&normalized) {
            deduped.push(normalized);
        }
    }
    if let Err(blocked) = deduped
        .iter()
        .try_for_each(|addr| validate_ip(addr.ip(), policy))
    {
        if deduped.iter().any(|a| validate_ip(a.ip(), policy).is_ok()) {
            return Err(NetGuardError::MixedDns);
        }
        return Err(blocked);
    }
    Ok(deduped)
}

impl Resolve for PolicyValidatingDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        let normalized = host.trim_end_matches('.').to_ascii_lowercase();
        if let Some((pinned_domain, pinned_addrs)) = &self.pinned {
            if &normalized == pinned_domain && !pinned_addrs.is_empty() {
                let addrs = pinned_addrs.clone();
                return Box::pin(async move { Ok(Box::new(addrs.into_iter()) as Addrs) });
            }
        }
        let policy = self.policy.clone();
        Box::pin(async move {
            if let Err(err) = validate_hostname(&host, &policy) {
                let io_err =
                    std::io::Error::new(std::io::ErrorKind::PermissionDenied, err.to_string());
                return Err(Box::new(io_err) as Box<dyn std::error::Error + Send + Sync>);
            }
            let lookup = tokio::time::timeout(
                policy.connect_timeout,
                tokio::net::lookup_host((host.as_str(), 0)),
            )
            .await
            .map_err(|_| {
                let err = NetGuardError::DnsLookupFailed {
                    host: host.clone(),
                    detail: format!("DNS lookup timed out after {:?}", policy.connect_timeout),
                };
                Box::new(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    err.to_string(),
                )) as Box<dyn std::error::Error + Send + Sync>
            })?
            .map_err(|e| {
                let err = NetGuardError::DnsLookupFailed {
                    host: host.clone(),
                    detail: e.to_string(),
                };
                Box::new(std::io::Error::other(err.to_string()))
                    as Box<dyn std::error::Error + Send + Sync>
            })?;

            let raw: Vec<SocketAddr> = lookup.collect();
            let valid = validate_resolved_addrs(&host, &raw, &policy).map_err(|err| {
                Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    err.to_string(),
                )) as Box<dyn std::error::Error + Send + Sync>
            })?;
            Ok(Box::new(valid.into_iter()) as Addrs)
        })
    }
}

/// Result of a bounded streaming response read that truncates at `max_bytes`.
#[derive(Debug, Clone)]
pub struct BoundedBody {
    pub bytes: Vec<u8>,
    pub truncated: bool,
}

/// Reusable policy holder that produces per-request DNS-pinned `reqwest::Client` instances.
#[derive(Debug, Clone)]
pub struct ValidatedHttpClient {
    policy: NetGuardPolicy,
}

impl ValidatedHttpClient {
    pub fn new(policy: NetGuardPolicy) -> Self {
        Self { policy }
    }

    pub fn policy(&self) -> &NetGuardPolicy {
        &self.policy
    }

    /// Validate, resolve, and pin `raw_url` and build a `reqwest::Client` configured with
    /// both `connect_timeout` and total request `timeout`.
    ///
    /// When the policy is unrestricted, or when `allow_system_proxy` is enabled AND an
    /// explicit system proxy environment variable actually applies to `raw_url`, uses the
    /// standard proxy-aware client while still validating URL syntax, scheme, host lists,
    /// and every redirect hop statically. Otherwise runs full DNS resolution and address
    /// validation/pinning.
    pub async fn prepare_url(
        &self,
        raw_url: &str,
    ) -> Result<(reqwest::Client, Url), NetGuardError> {
        self.prepare_inner(raw_url, true).await
    }

    /// Validate, resolve, and pin `raw_url` for long-lived streaming responses (e.g. LLM SSE)
    /// WITHOUT a total-body `timeout`.
    pub async fn prepare_streaming_url(
        &self,
        raw_url: &str,
    ) -> Result<(reqwest::Client, Url), NetGuardError> {
        self.prepare_inner(raw_url, false).await
    }

    async fn prepare_inner(
        &self,
        raw_url: &str,
        apply_total_timeout: bool,
    ) -> Result<(reqwest::Client, Url), NetGuardError> {
        if self.policy.is_unrestricted() {
            let url = crate::validate_url_static(raw_url, &self.policy)?;
            let client = self.build_standard_client(apply_total_timeout)?;
            return Ok((client, url));
        }
        if self.policy.allow_system_proxy {
            let url = crate::validate_url_static(raw_url, &self.policy)?;
            if crate::proxy::system_proxy_applies(&url) {
                let client = self.build_standard_client(apply_total_timeout)?;
                return Ok((client, url));
            }
        }
        let target = validate_and_resolve(raw_url, &self.policy).await?;
        let client = self.build_pinned_client(&target, apply_total_timeout)?;
        Ok((client, target.into_url()))
    }

    fn build_redirect_policy(&self) -> reqwest::redirect::Policy {
        if self.policy.follow_redirects {
            let policy = self.policy.clone();
            reqwest::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() >= 10 {
                    return attempt.error("too many redirects");
                }
                if let Err(err) = crate::validate_url_static(attempt.url().as_str(), &policy) {
                    return attempt.error(err);
                }
                attempt.follow()
            })
        } else {
            reqwest::redirect::Policy::none()
        }
    }

    fn build_standard_client(
        &self,
        apply_total_timeout: bool,
    ) -> Result<reqwest::Client, NetGuardError> {
        let mut builder = reqwest::Client::builder()
            .connect_timeout(self.policy.connect_timeout)
            .redirect(self.build_redirect_policy())
            .retry(reqwest::retry::never());
        if !self.policy.allow_system_proxy {
            builder = builder.no_proxy();
        }
        if apply_total_timeout {
            builder = builder.timeout(self.policy.timeout);
        }
        if let Some(ua) = &self.policy.user_agent {
            builder = builder.user_agent(ua.as_str());
        }
        builder
            .build()
            .map_err(|e| NetGuardError::ClientInit(e.to_string()))
    }

    fn build_pinned_client(
        &self,
        target: &ValidatedTarget,
        apply_total_timeout: bool,
    ) -> Result<reqwest::Client, NetGuardError> {
        let mut builder = reqwest::Client::builder()
            .connect_timeout(self.policy.connect_timeout)
            .redirect(self.build_redirect_policy())
            // The caller owns authorization, idempotency and billing. Even a
            // transport retry must obtain a new grant and repeat validation.
            .retry(reqwest::retry::never())
            .no_proxy();

        if self.policy.follow_redirects {
            let pinned = target
                .pin_host()
                .map(|domain| (domain.to_string(), target.addrs().to_vec()));
            builder = builder.dns_resolver(Arc::new(PolicyValidatingDnsResolver::new(
                self.policy.clone(),
                pinned,
            )));
        } else {
            builder = builder.dns_resolver(Arc::new(FailClosedDnsResolver));
            if let Some(domain) = target.pin_host() {
                builder = builder.resolve_to_addrs(domain, target.addrs());
            }
        }

        if apply_total_timeout {
            builder = builder.timeout(self.policy.timeout);
        }
        if let Some(ua) = &self.policy.user_agent {
            builder = builder.user_agent(ua.as_str());
        }

        builder
            .build()
            .map_err(|e| NetGuardError::ClientInit(e.to_string()))
    }
}

/// Stream an HTTP response body up to `max_bytes`, truncating cleanly without buffering
/// unbounded payloads.
pub async fn read_response_bytes_truncated(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<BoundedBody, NetGuardError> {
    let mut buf = Vec::with_capacity(max_bytes.min(64 * 1024));
    let mut truncated = false;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| NetGuardError::Transport(e.to_string()))?
    {
        let remaining = max_bytes.saturating_sub(buf.len());
        if chunk.len() > remaining {
            buf.extend_from_slice(&chunk[..remaining]);
            truncated = true;
            break;
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(BoundedBody {
        bytes: buf,
        truncated,
    })
}

/// Stream an HTTP response body strictly within `max_bytes`, failing immediately on either
/// an oversize `Content-Length` header or streaming overflow.
pub async fn read_response_bytes_strict(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, NetGuardError> {
    if resp
        .content_length()
        .is_some_and(|declared| declared > max_bytes as u64)
    {
        return Err(NetGuardError::ResponseTooLarge { limit: max_bytes });
    }
    let mut buf = Vec::with_capacity(max_bytes.min(64 * 1024));
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| NetGuardError::Transport(e.to_string()))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(NetGuardError::ResponseTooLarge { limit: max_bytes });
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Stream an HTTP response body strictly within `max_bytes` and decode as UTF-8.
pub async fn read_response_text_strict(
    resp: reqwest::Response,
    max_bytes: usize,
) -> Result<String, NetGuardError> {
    let bytes = read_response_bytes_strict(resp, max_bytes).await?;
    String::from_utf8(bytes).map_err(|e| NetGuardError::InvalidUtf8(e.to_string()))
}

/// Stream an HTTP response body strictly within `max_bytes` and deserialize as JSON.
pub async fn read_response_json_strict<T: DeserializeOwned>(
    resp: reqwest::Response,
    max_bytes: usize,
) -> Result<T, NetGuardError> {
    let bytes = read_response_bytes_strict(resp, max_bytes).await?;
    serde_json::from_slice(&bytes).map_err(|e| NetGuardError::InvalidJson(e.to_string()))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn redirects_are_never_followed_and_target_server_receives_zero_hits() {
        let target_hits = Arc::new(AtomicUsize::new(0));
        let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let hits_bg = Arc::clone(&target_hits);
        let target_task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = target_listener.accept().await {
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nsecret",
                    )
                    .await;
            }
        });

        let redir_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redir_addr = redir_listener.local_addr().unwrap();
        let redir_task = tokio::spawn(async move {
            if let Ok((mut sock, _)) = redir_listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let policy = NetGuardPolicy::strict()
            .with_allow_loopback(true)
            .with_timeout(Duration::from_secs(5));
        let guard = ValidatedHttpClient::new(policy);
        let (client, url) = guard
            .prepare_url(&format!("http://{redir_addr}/start"))
            .await
            .unwrap();
        let resp = client.get(url).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 302);
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(target_hits.load(Ordering::SeqCst), 0);

        redir_task.abort();
        target_task.abort();
    }

    #[tokio::test]
    async fn follow_redirects_true_allows_valid_redirect_targets() {
        let policy = NetGuardPolicy::strict()
            .with_allow_loopback(true)
            .with_follow_redirects(true);
        let guard = ValidatedHttpClient::new(policy);
        let (_client, url) = guard.prepare_url("http://127.0.0.1:1/").await.unwrap();
        assert_eq!(url.as_str(), "http://127.0.0.1:1/");
    }

    #[tokio::test]
    async fn bounded_readers_enforce_truncation_content_length_and_chunked_overflow() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("GET /chunked ") {
                    let resp = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n10\r\n0123456789abcdef\r\n10\r\n0123456789abcdef\r\n0\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else {
                    let body = "a".repeat(64);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let guard = ValidatedHttpClient::new(
            NetGuardPolicy::strict()
                .with_allow_loopback(true)
                .with_timeout(Duration::from_secs(5)),
        );

        // 1. Truncated reader caps cleanly.
        let (client, url) = guard
            .prepare_url(&format!("http://{addr}/fixed"))
            .await
            .unwrap();
        let resp = client.get(url).send().await.unwrap();
        let bounded = read_response_bytes_truncated(resp, 16).await.unwrap();
        assert!(bounded.truncated);
        assert_eq!(bounded.bytes.len(), 16);

        // 2. Strict reader rejects via Content-Length pre-check.
        let (client, url) = guard
            .prepare_url(&format!("http://{addr}/fixed"))
            .await
            .unwrap();
        let resp = client.get(url).send().await.unwrap();
        let err = read_response_bytes_strict(resp, 16).await.unwrap_err();
        assert!(matches!(err, NetGuardError::ResponseTooLarge { limit: 16 }));

        // 3. Strict reader rejects chunked body without Content-Length once limit exceeded.
        let (client, url) = guard
            .prepare_url(&format!("http://{addr}/chunked"))
            .await
            .unwrap();
        let resp = client.get(url).send().await.unwrap();
        let err = read_response_bytes_strict(resp, 20).await.unwrap_err();
        assert!(matches!(err, NetGuardError::ResponseTooLarge { limit: 20 }));

        server.abort();
    }

    #[tokio::test]
    async fn follow_redirects_pins_initial_target_and_blocks_ssrf_redirect_hops() {
        let target_hits = Arc::new(AtomicUsize::new(0));
        let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let hits_bg = Arc::clone(&target_hits);
        let target_task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = target_listener.accept().await {
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nsecret",
                    )
                    .await;
            }
        });

        let redir_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redir_addr = redir_listener.local_addr().unwrap();
        let locations = vec![
            format!("http://{target_addr}/secret"),
            format!("http://localhost:{}/secret", target_addr.port()),
            "http://10.0.0.1/internal".to_string(),
            "http://169.254.169.254/latest/meta-data/".to_string(),
            "http://sub.metadata.goog/computeMetadata/v1/".to_string(),
        ];
        let locations_bg = locations.clone();
        let redir_task = tokio::spawn(async move {
            for loc in locations_bg {
                let Ok((mut sock, _)) = redir_listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        // Strict policy with follow_redirects=true (loopback/private/metadata all blocked).
        // Pre-seed the initial validated target as if `start.example` resolved to `redir_addr`.
        let policy = NetGuardPolicy::strict()
            .with_follow_redirects(true)
            .with_timeout(Duration::from_secs(5));
        let guard = ValidatedHttpClient::new(policy);

        for (idx, loc) in locations.iter().enumerate() {
            let start_url = Url::parse(&format!(
                "http://start.example:{}/hop-{idx}",
                redir_addr.port()
            ))
            .unwrap();
            let target = ValidatedTarget {
                url: start_url.clone(),
                pin_host: Some("start.example".to_string()),
                addrs: vec![redir_addr],
            };
            let client = guard.build_pinned_client(&target, true).unwrap();
            let err = client.get(start_url).send().await.unwrap_err();
            let src_msg = std::error::Error::source(&err)
                .map(|s| s.to_string())
                .unwrap_or_default();
            assert!(
                err.is_redirect() && src_msg.starts_with("SSRF_DENIED: "),
                "expected SSRF_DENIED redirect denial for '{loc}', got err={err:?} source={src_msg}"
            );
        }

        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(target_hits.load(Ordering::SeqCst), 0);

        redir_task.abort();
        target_task.abort();
    }

    #[tokio::test]
    async fn allow_system_proxy_without_active_proxy_enforces_dns_resolution_and_redirect_validation(
    ) {
        // 1. With allow_system_proxy=true and no proxy configured for nonexistent.invalid,
        //    prepare_url MUST still run DNS resolution and fail closed with SSRF_DENIED.
        let strict_with_proxy = NetGuardPolicy::strict()
            .with_allow_system_proxy(true)
            .with_connect_timeout(Duration::from_secs(3));
        let guard = ValidatedHttpClient::new(strict_with_proxy);
        let err = guard
            .prepare_url("https://nonexistent.invalid/resource")
            .await
            .unwrap_err();
        assert!(
            err.to_string().starts_with("SSRF_DENIED: "),
            "expected SSRF_DENIED DNS failure when no system proxy applies, got: {err}"
        );

        // 2. With allow_system_proxy=true + follow_redirects=true + blocked_hosts=["localhost"],
        //    a 302 redirect to http://localhost must be blocked (never Policy::limited(10)).
        let target_hits = Arc::new(AtomicUsize::new(0));
        let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let hits_bg = Arc::clone(&target_hits);
        let target_task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = target_listener.accept().await {
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nsecret",
                    )
                    .await;
            }
        });

        let redir_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redir_addr = redir_listener.local_addr().unwrap();
        let target_port = target_addr.port();
        let redir_task = tokio::spawn(async move {
            if let Ok((mut sock, _)) = redir_listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://localhost:{target_port}/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let policy = NetGuardPolicy::strict()
            .with_allow_loopback(true)
            .with_allow_system_proxy(true)
            .with_follow_redirects(true)
            .with_blocked_hosts(vec!["localhost".into()])
            .with_timeout(Duration::from_secs(5));
        let guard = ValidatedHttpClient::new(policy);
        let (client, url) = guard
            .prepare_url(&format!("http://{redir_addr}/start"))
            .await
            .unwrap();
        let err = client.get(url).send().await.unwrap_err();
        let src_msg = std::error::Error::source(&err)
            .map(|s| s.to_string())
            .unwrap_or_default();
        assert!(
            err.is_redirect() && src_msg.starts_with("SSRF_DENIED: "),
            "expected SSRF_DENIED on redirect when allow_system_proxy=true, got err={err:?} source={src_msg}"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(target_hits.load(Ordering::SeqCst), 0);

        redir_task.abort();
        target_task.abort();
    }

    #[tokio::test]
    async fn policy_validating_dns_resolver_validates_ips_and_allows_permitted_redirect_hops() {
        let strict = NetGuardPolicy::strict();
        // Empty, loopback, private, metadata, and mixed DNS answers all fail closed.
        assert!(matches!(
            validate_resolved_addrs("example.test", &[], &strict),
            Err(NetGuardError::NoResolvedAddresses { .. })
        ));
        for blocked in ["127.0.0.1", "10.0.0.1", "169.254.169.254", "::1", "fe80::1"] {
            let addr = SocketAddr::new(blocked.parse().unwrap(), 80);
            assert!(
                validate_resolved_addrs("example.test", &[addr], &strict).is_err(),
                "expected {blocked} to fail strict DNS validation"
            );
        }
        let mixed = vec![
            SocketAddr::new("1.1.1.1".parse().unwrap(), 80),
            SocketAddr::new("10.0.0.1".parse().unwrap(), 80),
        ];
        assert!(matches!(
            validate_resolved_addrs("example.test", &mixed, &strict),
            Err(NetGuardError::MixedDns)
        ));

        // Direct PolicyValidatingDnsResolver::resolve fails closed on localhost under strict().
        let strict_resolver = PolicyValidatingDnsResolver::new(strict, None);
        let err = strict_resolver
            .resolve("localhost".parse().unwrap())
            .await
            .err()
            .expect("strict resolver must reject localhost");
        assert!(err.to_string().contains("SSRF_DENIED"));

        // With allow_loopback(true), resolving localhost succeeds with port 0 (preserving URL port).
        let loopback_policy = NetGuardPolicy::strict()
            .with_allow_loopback(true)
            .with_follow_redirects(true)
            .with_timeout(Duration::from_secs(5));
        let ok_resolver = PolicyValidatingDnsResolver::new(loopback_policy.clone(), None);
        let resolved: Vec<SocketAddr> = ok_resolver
            .resolve("localhost".parse().unwrap())
            .await
            .unwrap()
            .collect();
        assert!(!resolved.is_empty());
        assert!(resolved
            .iter()
            .all(|a| a.ip().is_loopback() && a.port() == 0));

        // End-to-end: valid 302 redirect across two different ephemeral ports succeeds via PolicyValidatingDnsResolver.
        let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_port = target_listener.local_addr().unwrap().port();
        let target_task = tokio::spawn(async move {
            if let Ok((mut sock, _)) = target_listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
            }
        });
        let redir_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redir_addr = redir_listener.local_addr().unwrap();
        let redir_task = tokio::spawn(async move {
            if let Ok((mut sock, _)) = redir_listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://localhost:{target_port}/ok\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let guard = ValidatedHttpClient::new(loopback_policy);
        let (client, url) = guard
            .prepare_url(&format!("http://{redir_addr}/start"))
            .await
            .unwrap();
        let resp = client.get(url).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        assert_eq!(read_response_text_strict(resp, 64).await.unwrap(), "ok");

        redir_task.abort();
        target_task.abort();
    }

    #[tokio::test]
    async fn standard_client_still_validates_redirects_statically() {
        let redir_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redir_addr = redir_listener.local_addr().unwrap();
        let redir_task = tokio::spawn(async move {
            if let Ok((mut sock, _)) = redir_listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await;
                let resp = "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let policy = NetGuardPolicy::strict()
            .with_allow_loopback(true)
            .with_allow_system_proxy(true)
            .with_follow_redirects(true)
            .with_timeout(Duration::from_secs(5));
        let guard = ValidatedHttpClient::new(policy);
        let client = guard.build_standard_client(true).unwrap();
        let err = client
            .get(format!("http://{redir_addr}/start"))
            .send()
            .await
            .unwrap_err();
        let src_msg = std::error::Error::source(&err)
            .map(|s| s.to_string())
            .unwrap_or_default();
        assert!(
            err.is_redirect() && src_msg.starts_with("SSRF_DENIED: "),
            "build_standard_client must validate redirects statically, got err={err:?} source={src_msg}"
        );
        redir_task.abort();
    }
}
