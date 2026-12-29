//! System proxy environment (`HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY`/`NO_PROXY`) matching.
//!
//! Used by `ValidatedHttpClient` and `evaluate_url_policy` to determine whether an
//! outbound URL would actually traverse an explicit system proxy rather than connecting
//! directly. When no proxy applies, full DNS resolution and IP pinning MUST run even if
//! `NetGuardPolicy::allow_system_proxy` is enabled.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use url::{Host, Url};

/// Returns `true` when an explicit system proxy environment variable applies to `url`
/// and `url`'s host is not excluded by `NO_PROXY` / `no_proxy`.
pub(crate) fn system_proxy_applies(url: &Url) -> bool {
    system_proxy_applies_with_env(url, |key| std::env::var(key).ok())
}

pub(crate) fn system_proxy_applies_with_env(
    url: &Url,
    get_env: impl Fn(&str) -> Option<String>,
) -> bool {
    let proxy_vars: &[&str] = match url.scheme() {
        "http" | "ws" => &["http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY"],
        "https" | "wss" => &["https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"],
        _ => return false,
    };

    let has_proxy = proxy_vars
        .iter()
        .any(|var| get_env(var).map(|v| !v.trim().is_empty()).unwrap_or(false));
    if !has_proxy {
        return false;
    }

    let no_proxy = get_env("no_proxy")
        .filter(|v| !v.trim().is_empty())
        .or_else(|| get_env("NO_PROXY").filter(|v| !v.trim().is_empty()));
    if let Some(raw_no_proxy) = no_proxy {
        if matches_no_proxy(url, &raw_no_proxy) {
            return false;
        }
    }

    true
}

fn matches_no_proxy(url: &Url, raw_no_proxy: &str) -> bool {
    let Some(url_host) = url.host() else {
        return false;
    };
    let url_port = url.port_or_known_default();

    for raw_entry in raw_no_proxy.split(',') {
        let entry = raw_entry.trim();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            return true;
        }
        if entry_matches_url(entry, &url_host, url_port) {
            return true;
        }
    }
    false
}

fn entry_matches_url(entry: &str, url_host: &Host<&str>, url_port: Option<u16>) -> bool {
    // 1. Optional CIDR notation (`10.0.0.0/8`, `fe80::/10`, etc.).
    if let Some((net_str, prefix_str)) = entry.split_once('/') {
        let clean_net = net_str.trim().trim_start_matches('[').trim_end_matches(']');
        let Ok(prefix) = prefix_str.trim().parse::<u8>() else {
            return false;
        };
        let Ok(net_ip) = clean_net.parse::<IpAddr>() else {
            return false;
        };
        let url_ip = match url_host {
            Host::Ipv4(v4) => IpAddr::V4(*v4),
            Host::Ipv6(v6) => IpAddr::V6(*v6),
            Host::Domain(_) => return false,
        };
        return ip_in_cidr(url_ip, net_ip, prefix);
    }

    // 2. Split optional `:port`, handling bracketed IPv6 literals `[::1]:8080` and bare `::1`.
    let (host_part, entry_port) = split_host_port(entry);
    if let Some(required_port) = entry_port {
        if url_port != Some(required_port) {
            return false;
        }
    }

    let clean_entry = host_part
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if clean_entry.is_empty() {
        return false;
    }

    if let Ok(entry_ip) = clean_entry.parse::<IpAddr>() {
        return match url_host {
            Host::Ipv4(v4) => IpAddr::V4(*v4) == entry_ip,
            Host::Ipv6(v6) => IpAddr::V6(*v6) == entry_ip,
            Host::Domain(_) => false,
        };
    }

    let Host::Domain(domain) = url_host else {
        return false;
    };
    let normalized_domain = domain.trim_end_matches('.').to_ascii_lowercase();
    let suffix = clean_entry.trim_start_matches('.');
    if suffix.is_empty() {
        return false;
    }
    normalized_domain == suffix || normalized_domain.ends_with(&format!(".{suffix}"))
}

fn split_host_port(entry: &str) -> (&str, Option<u16>) {
    if let Some(rest) = entry.strip_prefix('[') {
        if let Some((host, after)) = rest.split_once(']') {
            let port = after.strip_prefix(':').and_then(|p| p.parse::<u16>().ok());
            return (host, port);
        }
    }
    // Only treat `:` as host:port if there is exactly one colon (not an unbracketed IPv6).
    if entry.matches(':').count() == 1 {
        if let Some((host, port_str)) = entry.split_once(':') {
            if let Ok(port) = port_str.parse::<u16>() {
                return (host, Some(port));
            }
        }
    }
    (entry, None)
}

fn ip_in_cidr(ip: IpAddr, net: IpAddr, prefix: u8) -> bool {
    match (ip, net) {
        (IpAddr::V4(ip), IpAddr::V4(net)) => ipv4_in_cidr(ip, net, prefix),
        (IpAddr::V6(ip), IpAddr::V6(net)) => ipv6_in_cidr(ip, net, prefix),
        _ => false,
    }
}

fn ipv4_in_cidr(ip: Ipv4Addr, net: Ipv4Addr, prefix: u8) -> bool {
    if prefix > 32 {
        return false;
    }
    if prefix == 0 {
        return true;
    }
    let mask = !0u32 << (32 - prefix);
    (u32::from(ip) & mask) == (u32::from(net) & mask)
}

fn ipv6_in_cidr(ip: Ipv6Addr, net: Ipv6Addr, prefix: u8) -> bool {
    if prefix > 128 {
        return false;
    }
    if prefix == 0 {
        return true;
    }
    let mask = !0u128 << (128 - prefix);
    (u128::from(ip) & mask) == (u128::from(net) & mask)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_from<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            pairs
                .iter()
                .find(|(ek, _)| *ek == k)
                .map(|(_, v)| (*v).to_string())
        }
    }

    #[test]
    fn proxy_applies_only_when_matching_scheme_var_is_non_empty_and_not_excluded() {
        let http = Url::parse("http://api.example.com/v1").unwrap();
        let https = Url::parse("https://api.example.com/v1").unwrap();
        let local = Url::parse("http://127.0.0.1:8080/health").unwrap();
        let vpc = Url::parse("http://10.20.30.40:3000/sandboxes").unwrap();

        assert!(!system_proxy_applies_with_env(&http, env_from(&[])));
        assert!(!system_proxy_applies_with_env(
            &http,
            env_from(&[("HTTP_PROXY", "   ")])
        ));
        assert!(system_proxy_applies_with_env(
            &http,
            env_from(&[("HTTP_PROXY", "http://proxy.corp:8080")])
        ));
        assert!(!system_proxy_applies_with_env(
            &https,
            env_from(&[("HTTP_PROXY", "http://proxy.corp:8080")])
        ));
        assert!(system_proxy_applies_with_env(
            &https,
            env_from(&[("HTTPS_PROXY", "http://proxy.corp:8080")])
        ));
        assert!(system_proxy_applies_with_env(
            &https,
            env_from(&[("ALL_PROXY", "http://proxy.corp:8080")])
        ));

        // NO_PROXY exclusions: wildcard, domain suffix, port-specific, exact IP, CIDR.
        assert!(!system_proxy_applies_with_env(
            &https,
            env_from(&[("HTTPS_PROXY", "http://proxy:8080"), ("NO_PROXY", "*")])
        ));
        assert!(!system_proxy_applies_with_env(
            &https,
            env_from(&[
                ("HTTPS_PROXY", "http://proxy:8080"),
                ("NO_PROXY", ".example.com")
            ])
        ));
        assert!(!system_proxy_applies_with_env(
            &local,
            env_from(&[
                ("HTTP_PROXY", "http://proxy:8080"),
                ("no_proxy", "127.0.0.1:8080")
            ])
        ));
        assert!(system_proxy_applies_with_env(
            &local,
            env_from(&[
                ("HTTP_PROXY", "http://proxy:8080"),
                ("no_proxy", "127.0.0.1:9999")
            ])
        ));
        assert!(!system_proxy_applies_with_env(
            &vpc,
            env_from(&[
                ("HTTP_PROXY", "http://proxy:8080"),
                ("NO_PROXY", "10.0.0.0/8,localhost")
            ])
        ));
    }
}
