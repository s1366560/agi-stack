use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;

const PROXY_ENV_KEYS: [&str; 8] = [
    "http_proxy",
    "HTTP_PROXY",
    "https_proxy",
    "HTTPS_PROXY",
    "all_proxy",
    "ALL_PROXY",
    "no_proxy",
    "NO_PROXY",
];

static PROXY_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct EnvProxyGuard {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    saved: Vec<(&'static str, Option<String>)>,
}

impl EnvProxyGuard {
    async fn with_vars(overrides: &[(&str, &str)]) -> Self {
        let lock = PROXY_ENV_LOCK.lock().await;
        let saved: Vec<(&'static str, Option<String>)> = PROXY_ENV_KEYS
            .iter()
            .map(|&k| (k, std::env::var(k).ok()))
            .collect();
        for key in PROXY_ENV_KEYS {
            std::env::remove_var(key);
        }
        for &(key, value) in overrides {
            std::env::set_var(key, value);
        }
        Self { _lock: lock, saved }
    }

    async fn cleared() -> Self {
        Self::with_vars(&[]).await
    }
}

impl Drop for EnvProxyGuard {
    fn drop(&mut self) {
        for (key, value) in &self.saved {
            match value {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }
}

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
async fn allow_system_proxy_without_active_proxy_enforces_dns_resolution_and_redirect_validation() {
    let _env = EnvProxyGuard::cleared().await;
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
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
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
    let _env = EnvProxyGuard::cleared().await;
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

#[tokio::test]
async fn proxied_redirect_to_no_proxy_host_is_blocked_fail_closed() {
    let target_hits = Arc::new(AtomicUsize::new(0));
    let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_port = target_listener.local_addr().unwrap().port();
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

    let proxy_hits = Arc::new(AtomicUsize::new(0));
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let proxy_hits_bg = Arc::clone(&proxy_hits);
    let proxy_task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = proxy_listener.accept().await {
            proxy_hits_bg.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 1024];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let location = if req.contains("/to-svc") {
                "http://api.internal.svc/secret".to_string()
            } else {
                format!("http://localhost:{target_port}/secret")
            };
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let proxy_url = format!("http://{proxy_addr}");
    let _env =
        EnvProxyGuard::with_vars(&[("HTTP_PROXY", &proxy_url), ("NO_PROXY", ".svc,localhost")])
            .await;

    // 1. Proxied http://public.example/to-svc -> 302 http://api.internal.svc/secret (matches NO_PROXY=.svc).
    let strict_policy = NetGuardPolicy::strict()
        .with_allow_system_proxy(true)
        .with_follow_redirects(true)
        .with_timeout(Duration::from_secs(5));
    let guard = ValidatedHttpClient::new(strict_policy);
    let (client, url) = guard
        .prepare_url("http://public.example/to-svc")
        .await
        .unwrap();
    let err = client.get(url).send().await.unwrap_err();
    assert!(
        proxy_hits.load(Ordering::SeqCst) >= 1,
        "initial request must have traversed configured HTTP_PROXY, got err={err:?}"
    );
    let src_msg = std::error::Error::source(&err)
        .map(|s| s.to_string())
        .unwrap_or_default();
    assert!(
        err.is_redirect()
            && src_msg.starts_with("SSRF_DENIED: ")
            && src_msg.contains("redirect escapes configured system proxy"),
        "redirect to NO_PROXY '.svc' host must fail closed before direct DNS, got err={err:?} source={src_msg}"
    );

    // 2. Real zero-hit proof: even if allow_loopback=true permits static localhost validation,
    //    redirecting to NO_PROXY 'localhost' MUST be blocked so the proxy cannot be bypassed.
    let loopback_policy = NetGuardPolicy::strict()
        .with_allow_loopback(true)
        .with_allow_system_proxy(true)
        .with_follow_redirects(true)
        .with_timeout(Duration::from_secs(5));
    let guard2 = ValidatedHttpClient::new(loopback_policy);
    let (client2, url2) = guard2
        .prepare_url("http://public.example/to-localhost")
        .await
        .unwrap();
    let err2 = client2.get(url2).send().await.unwrap_err();
    assert!(
        proxy_hits.load(Ordering::SeqCst) >= 2,
        "second request must have traversed configured HTTP_PROXY"
    );
    let src_msg2 = std::error::Error::source(&err2)
        .map(|s| s.to_string())
        .unwrap_or_default();
    assert!(
        err2.is_redirect()
            && src_msg2.starts_with("SSRF_DENIED: ")
            && src_msg2.contains("redirect escapes configured system proxy"),
        "redirect to NO_PROXY 'localhost' must fail closed, got err={err2:?} source={src_msg2}"
    );
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(
        target_hits.load(Ordering::SeqCst),
        0,
        "target listener must receive zero hits when redirect escapes proxy via NO_PROXY"
    );

    proxy_task.abort();
    target_task.abort();
}

#[tokio::test]
async fn proxied_http_redirect_to_unproxied_https_is_blocked_while_proxied_hop_succeeds() {
    let proxy_hits = Arc::new(AtomicUsize::new(0));
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let proxy_hits_bg = Arc::clone(&proxy_hits);
    let proxy_task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = proxy_listener.accept().await {
            proxy_hits_bg.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 1024];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let resp = if req.contains("/escape-https") {
                "HTTP/1.1 302 Found\r\nLocation: https://internal.example/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            } else if req.contains("/stay-proxied") {
                "HTTP/1.1 302 Found\r\nLocation: http://other.public.example/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            } else {
                "HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nvia-proxy"
            };
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    // Only HTTP_PROXY is configured; HTTPS_PROXY and ALL_PROXY are unset.
    let proxy_url = format!("http://{proxy_addr}");
    let _env = EnvProxyGuard::with_vars(&[("HTTP_PROXY", &proxy_url)]).await;

    let policy = NetGuardPolicy::strict()
        .with_allow_system_proxy(true)
        .with_follow_redirects(true)
        .with_timeout(Duration::from_secs(5));
    let guard = ValidatedHttpClient::new(policy);

    // 1. Redirect from proxied http:// to unproxied https:// MUST fail closed.
    let (client, url) = guard
        .prepare_url("http://public.example/escape-https")
        .await
        .unwrap();
    let err = client.get(url).send().await.unwrap_err();
    assert!(
        proxy_hits.load(Ordering::SeqCst) >= 1,
        "initial http request must have traversed configured HTTP_PROXY, got err={err:?}"
    );
    let src_msg = std::error::Error::source(&err)
        .map(|s| s.to_string())
        .unwrap_or_default();
    assert!(
        err.is_redirect()
            && src_msg.starts_with("SSRF_DENIED: ")
            && src_msg.contains("redirect escapes configured system proxy"),
        "http->https redirect when only HTTP_PROXY is set must fail closed, got err={err:?} source={src_msg}"
    );

    // 2. Redirect staying on http:// (covered by HTTP_PROXY) continues to succeed via proxy.
    let (client2, url2) = guard
        .prepare_url("http://public.example/stay-proxied")
        .await
        .unwrap();
    let resp = client2.get(url2).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(
        read_response_text_strict(resp, 64).await.unwrap(),
        "via-proxy"
    );
    assert!(proxy_hits.load(Ordering::SeqCst) >= 3);

    proxy_task.abort();
}
