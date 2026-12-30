//! SSRF-safe outbound HTTP client helpers backed strictly by `agistack-net-guard`.
//!
//! Permits configured in-cluster Kubernetes Service DNS (`*.svc.cluster.local`) and explicitly
//! allowlisted configured endpoint hosts while unconditionally blocking cloud metadata / link-local
//! / special IPs (`169.254.169.254`, `fd00:ec2::254`, `metadata.google.internal`), HTTP redirects,
//! and system proxy escapes.

use std::net::IpAddr;
use std::time::Duration;

use agistack_net_guard::reqwest;
use agistack_net_guard::url::Url;
use agistack_net_guard::{NetGuardError, NetGuardPolicy, ValidatedHttpClient};

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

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

fn is_in_cluster_service_host(host: &str) -> bool {
    host.ends_with(".svc.cluster.local") || host.ends_with(".svc")
}

/// Extract normalized host from an HTTP(S) URL for explicit internal allowlisting.
pub fn extract_url_host(raw_url: &str) -> Option<String> {
    Url::parse(raw_url.trim())
        .ok()
        .and_then(|u| u.host_str().and_then(normalize_host))
}

/// Build a per-request [`NetGuardPolicy`] tailored to `target_url` and `allowed_internal_hosts`.
pub fn build_policy_for_target(
    target_url: &str,
    allowed_internal_hosts: &[String],
    timeout: Duration,
    max_response_bytes: usize,
) -> NetGuardPolicy {
    let target_host = extract_url_host(target_url);
    let mut policy = NetGuardPolicy::strict()
        .with_allow_special_ips(false)
        .with_follow_redirects(false)
        .with_allow_system_proxy(false)
        .with_connect_timeout(DEFAULT_CONNECT_TIMEOUT.min(timeout))
        .with_timeout(timeout)
        .with_max_response_bytes(max_response_bytes);

    if let Some(ref host) = target_host {
        let explicitly_allowed = allowed_internal_hosts
            .iter()
            .filter_map(|h| normalize_host(h))
            .any(|allowed| allowed == *host);
        if is_in_cluster_service_host(host) {
            policy = policy.with_allow_private_ips(true);
        } else if explicitly_allowed {
            policy = policy
                .with_allow_private_ips(true)
                .with_allow_loopback(is_loopback_host(host));
        }
    }
    policy
}

/// Validate, resolve, and DNS-pin `target_url` via `agistack-net-guard` returning a hardened
/// `reqwest::Client` and validated `Url`.
pub async fn build_ssrf_safe_http_client(
    target_url: &str,
    allowed_internal_hosts: &[String],
    timeout: Duration,
    max_response_bytes: usize,
) -> Result<(reqwest::Client, Url), NetGuardError> {
    if target_url.chars().any(char::is_control) {
        return Err(NetGuardError::InvalidUrl(
            "URL must not contain control characters".into(),
        ));
    }
    let parsed =
        Url::parse(target_url.trim()).map_err(|e| NetGuardError::InvalidUrl(e.to_string()))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(NetGuardError::InvalidUrl(
            "embedded URL credentials are disallowed".into(),
        ));
    }
    let policy = build_policy_for_target(
        target_url,
        allowed_internal_hosts,
        timeout,
        max_response_bytes,
    );
    ValidatedHttpClient::new(policy)
        .prepare_url(target_url)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn blocks_imds_even_if_allowlisted() {
        let allowed = vec!["169.254.169.254".to_string()];
        let err = build_ssrf_safe_http_client(
            "http://169.254.169.254/latest/meta-data/",
            &allowed,
            Duration::from_secs(2),
            65536,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().starts_with("SSRF_DENIED:"), "got {err}");
    }

    #[tokio::test]
    async fn blocks_arbitrary_loopback_unless_explicitly_configured() {
        let err = build_ssrf_safe_http_client(
            "http://127.0.0.1:9090/metrics",
            &[],
            Duration::from_secs(2),
            65536,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().starts_with("SSRF_DENIED:"), "got {err}");

        let ok = build_ssrf_safe_http_client(
            "http://127.0.0.1:9090/metrics",
            &["127.0.0.1".to_string()],
            Duration::from_secs(2),
            65536,
        )
        .await;
        assert!(ok.is_ok(), "explicitly configured loopback must succeed");
    }

    #[test]
    fn allows_private_ips_for_in_cluster_service_dns_only() {
        let svc = build_policy_for_target(
            "http://cluster-a.agistack.svc.cluster.local:9090/metrics",
            &[],
            Duration::from_secs(3),
            65536,
        );
        assert!(svc.allow_private_ips);
        assert!(!svc.allow_loopback);
        assert!(!svc.allow_special_ips);

        let ext = build_policy_for_target(
            "https://example.com/api",
            &[],
            Duration::from_secs(3),
            65536,
        );
        assert!(!ext.allow_private_ips);
        assert!(!ext.allow_loopback);
        assert!(!ext.allow_special_ips);
    }

    #[tokio::test]
    async fn rejects_embedded_credentials_and_control_characters() {
        let cred_err = build_ssrf_safe_http_client(
            "http://admin:secret@127.0.0.1:8080/api",
            &["127.0.0.1".to_string()],
            Duration::from_secs(2),
            65536,
        )
        .await
        .unwrap_err();
        assert!(
            cred_err.to_string().contains("credentials"),
            "expected credential rejection, got {cred_err}"
        );

        let crlf_err = build_ssrf_safe_http_client(
            "http://127.0.0.1:8080/api\r\nX-Injected: 1",
            &["127.0.0.1".to_string()],
            Duration::from_secs(2),
            65536,
        )
        .await
        .unwrap_err();
        assert!(
            crlf_err.to_string().contains("control"),
            "expected control char rejection, got {crlf_err}"
        );
    }
}
