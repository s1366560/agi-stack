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

    /// Build a reusable pooled `reqwest::Client` whose DNS lookups always run through
    /// [`PolicyValidatingDnsResolver`] under `self.policy` (disabling system proxies and
    /// enforcing redirect policy). Callers MUST still statically validate every request URL
    /// via [`crate::validate_url_static`] before dispatching on the returned client.
    pub fn build_pooled_client(
        &self,
        apply_total_timeout: bool,
    ) -> Result<reqwest::Client, NetGuardError> {
        if self.policy.is_unrestricted() {
            return self.build_standard_client(apply_total_timeout);
        }
        let mut builder = reqwest::Client::builder()
            .connect_timeout(self.policy.connect_timeout)
            .redirect(self.build_redirect_policy(false))
            .retry(reqwest::retry::never())
            .no_proxy()
            .dns_resolver(Arc::new(PolicyValidatingDnsResolver::new(
                self.policy.clone(),
                None,
            )));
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

    fn build_redirect_policy(&self, require_active_proxy: bool) -> reqwest::redirect::Policy {
        if self.policy.follow_redirects {
            let policy = self.policy.clone();
            reqwest::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() >= 10 {
                    return attempt.error("too many redirects");
                }
                if let Err(err) = crate::validate_url_static(attempt.url().as_str(), &policy) {
                    return attempt.error(err);
                }
                if require_active_proxy && !crate::proxy::system_proxy_applies(attempt.url()) {
                    let host = attempt
                        .url()
                        .host_str()
                        .unwrap_or("<missing-host>")
                        .to_string();
                    return attempt.error(NetGuardError::BlockedHost {
                        host,
                        reason: "redirect escapes configured system proxy",
                    });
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
        let require_active_proxy = !self.policy.is_unrestricted() && self.policy.allow_system_proxy;
        let mut builder = reqwest::Client::builder()
            .connect_timeout(self.policy.connect_timeout)
            .redirect(self.build_redirect_policy(require_active_proxy))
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
            .redirect(self.build_redirect_policy(false))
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
#[path = "http_tests.rs"]
mod tests;
