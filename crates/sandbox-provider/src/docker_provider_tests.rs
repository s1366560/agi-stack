use agistack_sandbox_docker::{
    build_container_config_with_policy, DockerHardeningPolicy, DEFAULT_EPHEMERAL_MEMORY_BYTES,
    DEFAULT_EPHEMERAL_NANO_CPUS,
};

use super::*;

#[test]
fn docker_container_spec_enforces_hardening_and_quotes_workdir() {
    let provider = DockerCloudSandboxProvider::new(DockerCloudSandboxConfig::default());
    assert!(provider.capabilities().supports_egress_policy);

    // 1. Default isolated network + hardened memory/CPU/readonly_rootfs + private workspace volume.
    let (spec, vol) = provider
        .build_container_spec(
            &SandboxCreateSpec {
                tenant_id: "t1".into(),
                session_id: "s1".into(),
                allow_internet_access: false,
                workdir: Some("/workspace; touch /pwned".into()),
                ..Default::default()
            },
            "abcdef123456",
        )
        .unwrap();

    assert_eq!(spec.network_mode.as_deref(), Some("none"));
    assert_eq!(spec.memory_bytes, Some(DEFAULT_EPHEMERAL_MEMORY_BYTES));
    assert_eq!(spec.nano_cpus, Some(DEFAULT_EPHEMERAL_NANO_CPUS));
    assert!(spec.readonly_rootfs);
    let vol = vol.expect("readonly_rootfs must attach writable workspace volume");
    assert_eq!(vol.name, "agistack-sbx-ws-abcdef123456");
    assert_eq!(vol.container_path, "/workspace; touch /pwned");
    assert!(!vol.read_only);

    // Verify workdir is strictly passed as positional $1, NEVER interpolated into the shell command.
    let cmd = spec.cmd.as_ref().expect("cmd");
    assert_eq!(cmd[0], "sh");
    assert_eq!(cmd[1], "-c");
    assert_eq!(cmd[2], "mkdir -p -- \"$1\" && exec sleep infinity");
    assert_eq!(cmd[3], "_");
    assert_eq!(cmd[4], "/workspace; touch /pwned");
    assert!(!cmd[2].contains("pwned"));

    // Verify Docker HostConfig applies all hardening fields.
    let docker_cfg =
        build_container_config_with_policy(&spec, &DockerHardeningPolicy::default()).unwrap();
    assert_eq!(docker_cfg.network_disabled, Some(true));
    let hc = docker_cfg.host_config.expect("host_config");
    assert_eq!(hc.cap_drop, Some(vec!["ALL".to_string()]));
    assert!(hc
        .security_opt
        .expect("security_opt")
        .contains(&"no-new-privileges:true".to_string()));
    assert_eq!(hc.pids_limit, Some(512));
    assert_eq!(hc.memory, Some(DEFAULT_EPHEMERAL_MEMORY_BYTES));
    assert_eq!(hc.memory_swap, Some(DEFAULT_EPHEMERAL_MEMORY_BYTES));
    assert_eq!(hc.nano_cpus, Some(DEFAULT_EPHEMERAL_NANO_CPUS));
    assert_eq!(hc.readonly_rootfs, Some(true));
    assert!(hc.tmpfs.expect("tmpfs").contains_key("/tmp"));

    // 2. When allow_internet_access is true, network_mode switches to "bridge".
    let (net_spec, _) = provider
        .build_container_spec(
            &SandboxCreateSpec {
                tenant_id: "t1".into(),
                session_id: "s2".into(),
                allow_internet_access: true,
                ..Default::default()
            },
            "123456abcdef",
        )
        .unwrap();
    assert_eq!(net_spec.network_mode.as_deref(), Some("bridge"));

    // 3. Rejects traversal / control-char / relative workdir.
    for bad in ["relative/path", "/workspace/../etc", "/bad\0dir", "/bad\n"] {
        assert!(
            provider
                .build_container_spec(
                    &SandboxCreateSpec {
                        workdir: Some(bad.into()),
                        ..Default::default()
                    },
                    "bad000",
                )
                .is_err(),
            "expected invalid workdir '{bad}' to be rejected"
        );
    }
}

#[cfg(unix)]
mod unix_volume_remediation_tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    #[derive(Default)]
    struct MockDaemonState {
        created_volumes: Vec<(String, serde_json::Value)>,
        deleted_volumes: Vec<String>,
        container_inspect_json: Option<String>,
        ping_count: usize,
        fail_ping: bool,
        hang_ping: bool,
    }

    async fn read_req(stream: &mut tokio::net::UnixStream) -> (String, String) {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut tmp).await.unwrap_or(0);
            if n == 0 {
                return (String::new(), String::new());
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let header = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let cl = header
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while buf.len() < header_end + cl {
            let n = stream.read(&mut tmp).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let body = String::from_utf8_lossy(&buf[header_end..header_end + cl]).into_owned();
        (header.lines().next().unwrap_or("").to_string(), body)
    }

    async fn spawn_mock_daemon(
        inspect_json: Option<String>,
    ) -> (
        std::path::PathBuf,
        Arc<Mutex<MockDaemonState>>,
        tokio::task::JoinHandle<()>,
    ) {
        // macOS TMPDIR plus a unique socket name can exceed sockaddr_un.sun_path.
        let socket_dir = tempfile::tempdir_in("/tmp").unwrap();
        let sock = socket_dir.path().join("docker.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let state = Arc::new(Mutex::new(MockDaemonState {
            container_inspect_json: inspect_json,
            ..Default::default()
        }));
        let st_clone = Arc::clone(&state);
        let handle = tokio::spawn(async move {
            let _socket_dir = socket_dir;
            while let Ok((mut stream, _)) = listener.accept().await {
                let st = Arc::clone(&st_clone);
                tokio::spawn(async move {
                    loop {
                        let (req_line, body) = read_req(&mut stream).await;
                        if req_line.is_empty() {
                            break;
                        }
                        let path = req_line.split_whitespace().nth(1).unwrap_or("");
                        let method = req_line.split_whitespace().next().unwrap_or("");
                        if path.ends_with("/_ping") {
                            let (fail_ping, hang_ping) = {
                                let mut g = st.lock().unwrap();
                                g.ping_count += 1;
                                (g.fail_ping, g.hang_ping)
                            };
                            if hang_ping {
                                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                                break;
                            }
                            if fail_ping {
                                let _ = stream
                                    .write_all(
                                        b"HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: 26\r\n\r\n{\"message\":\"daemon error\"}",
                                    )
                                    .await;
                                break;
                            }
                            let _ = stream
                                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK")
                                .await;
                        } else if method == "POST" && path.contains("/volumes/create") {
                            let val: serde_json::Value =
                                serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
                            let name = val["Name"].as_str().unwrap_or("").to_string();
                            let labels = val["Labels"].clone();
                            st.lock()
                                .unwrap()
                                .created_volumes
                                .push((name.clone(), labels.clone()));
                            let resp_body = serde_json::json!({
                                "Name": name,
                                "Driver": "local",
                                "Mountpoint": "/var/lib/docker/volumes/x",
                                "Labels": labels,
                                "Scope": "local",
                                "Options": {}
                            })
                            .to_string();
                            let resp = format!(
                                "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                resp_body.len(),
                                resp_body
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                        } else if method == "GET" && path.contains("/volumes/") {
                            let vol_name = path.rsplit('/').next().unwrap_or("");
                            let found = st
                                .lock()
                                .unwrap()
                                .created_volumes
                                .iter()
                                .find(|(n, _)| n == vol_name)
                                .cloned();
                            if let Some((name, labels)) = found {
                                let resp_body = serde_json::json!({
                                    "Name": name,
                                    "Driver": "local",
                                    "Mountpoint": "/var/lib/docker/volumes/x",
                                    "Labels": labels,
                                    "Scope": "local",
                                    "Options": {}
                                })
                                .to_string();
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                    resp_body.len(),
                                    resp_body
                                );
                                let _ = stream.write_all(resp.as_bytes()).await;
                            } else {
                                let _ = stream
                                    .write_all(
                                        b"HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: 23\r\n\r\n{\"message\":\"not found\"}",
                                    )
                                    .await;
                            }
                        } else if method == "DELETE" && path.contains("/volumes/") {
                            let vol_name = path
                                .rsplit('/')
                                .next()
                                .unwrap_or("")
                                .split('?')
                                .next()
                                .unwrap_or("")
                                .to_string();
                            st.lock().unwrap().deleted_volumes.push(vol_name);
                            let _ = stream
                                .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
                                .await;
                        } else if method == "POST" && path.contains("/containers/create") {
                            let resp_body = r#"{"Id":"ctr-live-1","Warnings":[]}"#;
                            let resp = format!(
                                "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                resp_body.len(),
                                resp_body
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                        } else if (method == "POST"
                            && (path.contains("/start") || path.contains("/stop")))
                            || (method == "DELETE" && path.contains("/containers/"))
                        {
                            let _ = stream
                                .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
                                .await;
                        } else if method == "GET"
                            && path.contains("/containers/")
                            && path.contains("/json")
                        {
                            let body_opt = st.lock().unwrap().container_inspect_json.clone();
                            if let Some(resp_body) = body_opt {
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                    resp_body.len(),
                                    resp_body
                                );
                                let _ = stream.write_all(resp.as_bytes()).await;
                            } else {
                                let _ = stream
                                    .write_all(
                                        b"HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: 23\r\n\r\n{\"message\":\"not found\"}",
                                    )
                                    .await;
                            }
                        } else {
                            let _ = stream
                                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                                .await;
                        }
                    }
                });
            }
        });
        (sock, state, handle)
    }

    #[tokio::test]
    async fn docker_provider_reconfigure_preserves_volumes_and_destroys_cleanly() {
        let (sock, state, server) = spawn_mock_daemon(None).await;
        let provider = DockerCloudSandboxProvider::new(DockerCloudSandboxConfig::default())
            .with_socket_path(sock.to_str().unwrap());

        let inst = provider
            .create_sandbox(SandboxCreateSpec {
                tenant_id: "t1".into(),
                session_id: "s-vol".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let created_vol = state.lock().unwrap().created_volumes[0].0.clone();
        assert!(created_vol.starts_with("agistack-sbx-ws-"));

        // In-place reconfigure updates image while preserving tracked instances & volumes.
        provider
            .reconfigure(DockerCloudSandboxConfig {
                image: "custom/img:v2".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(provider.config().image, "custom/img:v2");
        assert!(provider
            .get_sandbox(&inst.sandbox_id)
            .await
            .unwrap()
            .is_some());

        provider.destroy_sandbox(&inst.sandbox_id).await.unwrap();
        assert_eq!(
            state.lock().unwrap().deleted_volumes,
            vec![created_vol],
            "reconfigure must preserve volume tracking so destroy_sandbox removes workspace volume"
        );

        server.abort();
    }

    #[tokio::test]
    async fn docker_provider_destroy_recovers_untracked_volume_via_container_inspect() {
        let orphan_vol = "agistack-sbx-ws-orphan123456";
        let inspect_json = serde_json::json!({
            "Id": "ctr-orphan",
            "Config": {
                "Labels": {
                    "agistack.managed": "true",
                    "agistack.sandbox_name": "agistack-sbx-orphan123456"
                }
            },
            "Mounts": [
                {
                    "Type": "volume",
                    "Name": orphan_vol,
                    "Destination": "/workspace"
                }
            ]
        })
        .to_string();

        let (sock, state, server) = spawn_mock_daemon(Some(inspect_json)).await;
        state.lock().unwrap().created_volumes.push((
            orphan_vol.to_string(),
            serde_json::json!({
                "agistack.managed": "true",
                "agistack.sandbox_name": "agistack-sbx-orphan123456"
            }),
        ));

        // Fresh provider with empty in-memory volumes map still cleans up the managed volume.
        let provider = DockerCloudSandboxProvider::new(DockerCloudSandboxConfig::default())
            .with_socket_path(sock.to_str().unwrap());
        provider.destroy_sandbox("ctr-orphan").await.unwrap();

        assert_eq!(
            state.lock().unwrap().deleted_volumes,
            vec![orphan_vol.to_string()],
            "destroy_sandbox must inspect container mounts to recover untracked managed volumes"
        );

        server.abort();
    }

    #[tokio::test]
    async fn docker_provider_health_check_pings_cached_runtime_evicts_on_failure_and_bounds_hang() {
        let (sock, state, server) = spawn_mock_daemon(None).await;
        let provider = DockerCloudSandboxProvider::new(DockerCloudSandboxConfig::default())
            .with_socket_path(sock.to_str().unwrap());

        // 1. Initial call connects, pings, and populates cache.
        let h1 = provider.health_check().await.unwrap();
        assert!(
            h1.healthy,
            "initial health_check must succeed: {}",
            h1.message
        );
        assert!(provider.has_cached_docker_runtime().await);
        assert_eq!(state.lock().unwrap().ping_count, 1);

        // 2. Second call must actively ping the cached runtime rather than blindly succeeding.
        let h2 = provider.health_check().await.unwrap();
        assert!(
            h2.healthy,
            "second health_check must succeed: {}",
            h2.message
        );
        assert!(provider.has_cached_docker_runtime().await);
        assert_eq!(
            state.lock().unwrap().ping_count,
            2,
            "health_check must ping cached Docker runtime on every probe"
        );

        // 3. When /_ping fails, health_check must report unhealthy and evict the cached client.
        state.lock().unwrap().fail_ping = true;
        let h3 = provider.health_check().await.unwrap();
        assert!(!h3.healthy, "failed /_ping must report healthy=false");
        assert!(
            !provider.has_cached_docker_runtime().await,
            "failed /_ping must evict cached Docker runtime"
        );
        assert_eq!(state.lock().unwrap().ping_count, 3);

        // 4. Recovery: once /_ping succeeds again, next health_check reconnects cleanly.
        state.lock().unwrap().fail_ping = false;
        let h4 = provider.health_check().await.unwrap();
        assert!(h4.healthy, "recovered daemon must report healthy=true");
        assert!(provider.has_cached_docker_runtime().await);

        // 5. Hung /_ping on cached runtime must time out within ~1s and evict cache.
        state.lock().unwrap().hang_ping = true;
        let started_cached_hang = std::time::Instant::now();
        let h5 = provider.health_check().await.unwrap();
        let elapsed_cached_hang = started_cached_hang.elapsed();
        assert!(!h5.healthy, "hung cached /_ping must report healthy=false");
        assert!(
            elapsed_cached_hang < std::time::Duration::from_millis(2500),
            "cached health_check ping timeout must be bounded near 1s, took {elapsed_cached_hang:?}"
        );
        assert!(
            !provider.has_cached_docker_runtime().await,
            "timed-out cached /_ping must evict cached Docker runtime"
        );

        // 6. Hung /_ping on uncached provider must also be bounded to ~1s.
        let started_uncached_hang = std::time::Instant::now();
        let h6 = provider.health_check().await.unwrap();
        let elapsed_uncached_hang = started_uncached_hang.elapsed();
        assert!(
            !h6.healthy,
            "hung uncached connect+ping must report healthy=false"
        );
        assert!(
            elapsed_uncached_hang < std::time::Duration::from_millis(2500),
            "uncached health_check connect+ping timeout must be bounded near 1s, took {elapsed_uncached_hang:?}"
        );
        assert!(!provider.has_cached_docker_runtime().await);

        server.abort();
    }
}
