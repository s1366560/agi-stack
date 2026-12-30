//! Resilience and security tests for [`CubeSandboxProvider`]:
//! - Pooled `reqwest::Client` reuse + invalidation on scope or global network policy revision change
//! - Bounded retries strictly on idempotent requests (`GET`/`DELETE`/health), NEVER on `POST /sandboxes` or `exec`
//! - Configurable `wait_envd_ready` timeout with best-effort `DELETE /sandboxes/{id}` orphan cleanup
//! - Honest `envd_fs_op` error propagation (only 404 maps to `exists: false`; 401/403/500/503 propagate errors)
//! - Strict `[A-Za-z0-9._-]` ID path-segment validation rejecting traversal/query/fragment before HTTP I/O

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use agistack_net_guard::{set_global_policy, with_global_policy_async, GlobalNetworkPolicyConfig};
use agistack_runtime::{SandboxExecRequest, SandboxFsOp, SandboxFsRequest};
use axum::extract::Path;
use axum::http::StatusCode;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde_json::json;

use super::*;
use crate::provider::SandboxCreateSpec;

#[tokio::test]
async fn cubesandbox_reuses_pooled_client_and_invalidates_on_scope_and_policy_change() {
    with_global_policy_async(GlobalNetworkPolicyConfig::unrestricted(), || async {
        let app = Router::new().route("/sandboxes", get(|| async { Json(json!([])) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base_cfg = CubeSandboxConfig {
            api_url: format!("http://127.0.0.1:{port}"),
            ..Default::default()
        };
        let provider = CubeSandboxProvider::new(base_cfg.clone()).unwrap();

        for _ in 0..3 {
            let health = provider.health_check().await.unwrap();
            assert!(health.healthy);
        }
        assert_eq!(
            provider.pooled_client_build_count(),
            1,
            "repeated requests with identical scope/policy/timeout must reuse the pooled reqwest::Client"
        );

        // Changing global network policy bumps global_policy_revision() and must rebuild the pooled client.
        set_global_policy(GlobalNetworkPolicyConfig {
            allow_loopback: true,
            ..GlobalNetworkPolicyConfig::unrestricted()
        });
        let health = provider.health_check().await.unwrap();
        assert!(health.healthy);
        assert_eq!(
            provider.pooled_client_build_count(),
            2,
            "global_policy_revision change must invalidate and rebuild pooled client"
        );

        // Reconfiguring with a different proxy_node_ip changes CubeEndpointScope and invalidates pool.
        provider
            .reconfigure(CubeSandboxConfig {
                proxy_node_ip: Some("127.0.0.1".into()),
                proxy_port: port,
                ..base_cfg
            })
            .unwrap();
        let health = provider.health_check().await.unwrap();
        assert!(health.healthy);
        assert_eq!(
            provider.pooled_client_build_count(),
            3,
            "CubeEndpointScope change via reconfigure must invalidate pooled client"
        );
    })
    .await;
}

#[tokio::test]
async fn cubesandbox_retries_idempotent_get_delete_health_but_never_post_create_or_exec() {
    with_global_policy_async(GlobalNetworkPolicyConfig::unrestricted(), || async {
        let get_hits = Arc::new(AtomicUsize::new(0));
        let delete_hits = Arc::new(AtomicUsize::new(0));
        let health_hits = Arc::new(AtomicUsize::new(0));
        let create_hits = Arc::new(AtomicUsize::new(0));
        let exec_hits = Arc::new(AtomicUsize::new(0));

        let g = Arc::clone(&get_hits);
        let d = Arc::clone(&delete_hits);
        let h = Arc::clone(&health_hits);
        let c = Arc::clone(&create_hits);
        let e = Arc::clone(&exec_hits);

        let app = Router::new()
            .route(
                "/sandboxes",
                get(move || {
                    let h = Arc::clone(&h);
                    async move {
                        let n = h.fetch_add(1, Ordering::SeqCst) + 1;
                        if n < 3 {
                            (
                                StatusCode::SERVICE_UNAVAILABLE,
                                Json(json!({"error": "busy"})),
                            )
                        } else {
                            (StatusCode::OK, Json(json!([])))
                        }
                    }
                })
                .post(move || {
                    let c = Arc::clone(&c);
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({"error": "transient-create"})),
                        )
                    }
                }),
            )
            .route(
                "/sandboxes/{id}",
                get(move |Path(id): Path<String>| {
                    let g = Arc::clone(&g);
                    async move {
                        let n = g.fetch_add(1, Ordering::SeqCst) + 1;
                        if n < 3 {
                            (StatusCode::BAD_GATEWAY, Json(json!({"error": "retry"})))
                        } else {
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "sandboxID": id,
                                    "templateID": "base",
                                    "state": "running",
                                    "metadata": {
                                        "agistack_tenant": "t1",
                                        "agistack_session": "s1"
                                    }
                                })),
                            )
                        }
                    }
                })
                .delete(move || {
                    let d = Arc::clone(&d);
                    async move {
                        let n = d.fetch_add(1, Ordering::SeqCst) + 1;
                        if n < 3 {
                            StatusCode::SERVICE_UNAVAILABLE
                        } else {
                            StatusCode::NO_CONTENT
                        }
                    }
                }),
            )
            .route(
                "/process.Process/Start",
                post(move || {
                    let e = Arc::clone(&e);
                    async move {
                        e.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::SERVICE_UNAVAILABLE, "transient-exec")
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let provider = CubeSandboxProvider::new(CubeSandboxConfig {
            api_url: format!("http://127.0.0.1:{port}"),
            proxy_node_ip: Some("127.0.0.1".into()),
            proxy_port: port,
            ..Default::default()
        })
        .unwrap();

        // 1. Health check (idempotent GET) retries 503 and succeeds on 3rd attempt.
        let health = provider.health_check().await.unwrap();
        assert!(health.healthy);
        assert_eq!(health_hits.load(Ordering::SeqCst), 3);

        // 2. GET /sandboxes/{id} retries 502 and succeeds on 3rd attempt.
        let fetched = provider.get_sandbox("sbx-retry-1").await.unwrap().unwrap();
        assert_eq!(fetched.sandbox_id, "sbx-retry-1");
        assert_eq!(get_hits.load(Ordering::SeqCst), 3);

        // 3. Non-idempotent exec MUST NOT retry on 503.
        let exec_err = provider
            .exec(
                "sbx-retry-1",
                SandboxExecRequest {
                    command: "echo".into(),
                    args: vec!["hi".into()],
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(exec_err, SandboxProviderError::Unavailable(_, _)));
        assert_eq!(
            exec_hits.load(Ordering::SeqCst),
            1,
            "non-idempotent exec must never be retried"
        );

        // 4. DELETE /sandboxes/{id} retries 503 and succeeds on 3rd attempt.
        provider.destroy_sandbox("sbx-retry-1").await.unwrap();
        assert_eq!(delete_hits.load(Ordering::SeqCst), 3);

        // 5. Non-idempotent POST /sandboxes MUST NOT retry on 503.
        let create_err = provider
            .create_sandbox(SandboxCreateSpec {
                tenant_id: "t1".into(),
                session_id: "s1".into(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(matches!(
            create_err,
            SandboxProviderError::Unavailable(_, _)
        ));
        assert_eq!(
            create_hits.load(Ordering::SeqCst),
            1,
            "non-idempotent POST /sandboxes must never be retried"
        );
    })
    .await;
}

#[tokio::test]
async fn cubesandbox_cleans_up_orphan_sandbox_when_wait_envd_ready_times_out() {
    with_global_policy_async(GlobalNetworkPolicyConfig::unrestricted(), || async {
        let deleted_id = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
        let del = Arc::clone(&deleted_id);

        let app = Router::new()
            .route(
                "/sandboxes",
                post(|| async {
                    (
                        StatusCode::CREATED,
                        Json(json!({
                            "sandboxID": "sbx-orphan-42",
                            "templateID": "base",
                            "envdAccessToken": "tok-1"
                        })),
                    )
                }),
            )
            .route("/health", get(|| async { StatusCode::SERVICE_UNAVAILABLE }))
            .route(
                "/sandboxes/{id}",
                delete(move |Path(id): Path<String>| {
                    let del = Arc::clone(&del);
                    async move {
                        del.lock().await.push(id);
                        StatusCode::NO_CONTENT
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let provider = CubeSandboxProvider::new(CubeSandboxConfig {
            api_url: format!("http://127.0.0.1:{port}"),
            proxy_node_ip: Some("127.0.0.1".into()),
            proxy_port: port,
            envd_ready_timeout_ms: 150,
            ..Default::default()
        })
        .unwrap();

        let err = provider
            .create_sandbox(SandboxCreateSpec {
                tenant_id: "t1".into(),
                session_id: "s1".into(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(
            matches!(err, SandboxProviderError::Unavailable(_, ref msg) if msg.contains("envd /health probe timed out")),
            "expected wait_envd_ready timeout Unavailable error, got: {err:?}"
        );
        assert_eq!(
            *deleted_id.lock().await,
            vec!["sbx-orphan-42".to_string()],
            "orphan sandbox must be cleaned up via best-effort DELETE /sandboxes/{{id}}"
        );
        assert!(
            provider.list_sandboxes(None).await.unwrap().is_empty(),
            "failed sandbox creation must not leave an entry in local cache"
        );
    })
    .await;
}

#[tokio::test]
async fn cubesandbox_envd_fs_op_propagates_auth_and_server_errors_and_only_maps_404_to_not_exists()
{
    with_global_policy_async(GlobalNetworkPolicyConfig::unrestricted(), || async {
        let stat_status = Arc::new(AtomicUsize::new(404));
        let st = Arc::clone(&stat_status);

        let app = Router::new().route(
            "/filesystem.Filesystem/Stat",
            post(move || {
                let st = Arc::clone(&st);
                async move {
                    let code = st.load(Ordering::SeqCst) as u16;
                    (
                        StatusCode::from_u16(code).unwrap(),
                        format!("status-{code}"),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let provider = CubeSandboxProvider::new(CubeSandboxConfig {
            api_url: format!("http://127.0.0.1:{port}"),
            proxy_node_ip: Some("127.0.0.1".into()),
            proxy_port: port,
            ..Default::default()
        })
        .unwrap();
        provider
            .register_external_instance(SandboxInstance {
                sandbox_id: "sbx-fs-1".into(),
                provider_id: "cubesandbox".into(),
                tenant_id: "t1".into(),
                session_id: "s1".into(),
                template_id: "base".into(),
                state: SandboxState::Running,
                workdir: "/workspace".into(),
                access_token: Some("tok".into()),
                endpoint: None,
                created_at_ms: 1,
                last_used_at_ms: 1,
                volume_mounts: Vec::new(),
                backend: None,
                pause_snapshot_id: None,
                pause_remote_status: None,
                metadata: BTreeMap::new(),
            })
            .unwrap();

        // 404 -> Ok(exists: false)
        let missing = provider
            .fs_op(
                "sbx-fs-1",
                SandboxFsRequest {
                    op: SandboxFsOp::Exists,
                    path: "/workspace/missing.txt".into(),
                    session_id: None,
                    sandbox_id: None,
                    provider: None,
                    content_base64: None,
                    recursive: false,
                    no_auto_provision: false,
                    max_bytes: None,
                },
            )
            .await
            .unwrap();
        assert!(missing.ok);
        assert!(!missing.exists);

        // 401, 403, 500, 503 MUST propagate errors — never masquerade as exists: false!
        for code in [401usize, 403, 500, 503] {
            stat_status.store(code, Ordering::SeqCst);
            let err = provider
                .fs_op(
                    "sbx-fs-1",
                    SandboxFsRequest {
                        op: SandboxFsOp::Stat,
                        path: "/workspace/file.txt".into(),
                        session_id: None,
                        sandbox_id: None,
                        provider: None,
                        content_base64: None,
                        recursive: false,
                        no_auto_provision: false,
                        max_bytes: None,
                    },
                )
                .await
                .unwrap_err();
            if code == 503 {
                assert!(
                    matches!(err, SandboxProviderError::Unavailable(_, ref msg) if msg.contains(&code.to_string())),
                    "expected Unavailable gateway error for HTTP {code}, got: {err:?}"
                );
            } else {
                assert!(
                    matches!(err, SandboxProviderError::Execution(ref msg) if msg.contains(&code.to_string())),
                    "expected Execution error for HTTP {code}, got: {err:?}"
                );
            }
        }
    })
    .await;
}

#[tokio::test]
async fn cubesandbox_rejects_malformed_ids_before_issuing_any_http_request() {
    with_global_policy_async(GlobalNetworkPolicyConfig::unrestricted(), || async {
        let hits = Arc::new(AtomicUsize::new(0));
        let h = Arc::clone(&hits);
        let app = Router::new().fallback(move || {
            let h = Arc::clone(&h);
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                StatusCode::OK
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let provider = CubeSandboxProvider::new(CubeSandboxConfig {
            api_url: format!("http://127.0.0.1:{port}"),
            proxy_node_ip: Some("127.0.0.1".into()),
            proxy_port: port,
            ..Default::default()
        })
        .unwrap();

        let overlong = "a".repeat(129);
        let bad_ids = [
            "",
            ".",
            "..",
            "../other",
            "a/b",
            "a?b=1",
            "a#frag",
            "a b",
            "a\nb",
            overlong.as_str(),
        ];

        for bad in bad_ids {
            assert!(
                matches!(
                    provider.get_sandbox(bad).await,
                    Err(SandboxProviderError::InvalidConfig(_))
                ),
                "get_sandbox should reject {bad:?}"
            );
            assert!(
                matches!(
                    provider.destroy_sandbox(bad).await,
                    Err(SandboxProviderError::InvalidConfig(_))
                ),
                "destroy_sandbox should reject {bad:?}"
            );
            assert!(
                matches!(
                    provider.delete_vm_snapshot(bad).await,
                    Err(SandboxProviderError::InvalidConfig(_))
                ),
                "delete_vm_snapshot should reject {bad:?}"
            );
            assert!(
                matches!(
                    provider.delete_volume(bad).await,
                    Err(SandboxProviderError::InvalidConfig(_))
                ),
                "delete_volume should reject {bad:?}"
            );
        }

        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "malformed IDs must be rejected before issuing any HTTP request"
        );
    })
    .await;
}

#[tokio::test]
async fn cubesandbox_read_file_enforces_streaming_max_bytes_cap() {
    let app = Router::new().route(
        "/files",
        axum::routing::get(|| async move { (StatusCode::OK, vec![b'A'; 4096]) }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    with_global_policy_async(GlobalNetworkPolicyConfig::unrestricted(), || async move {
        let provider = CubeSandboxProvider::new(CubeSandboxConfig {
            api_url: format!("http://127.0.0.1:{port}"),
            proxy_node_ip: Some("127.0.0.1".into()),
            proxy_port: port,
            proxy_scheme: Some("http".into()),
            ..Default::default()
        })
        .unwrap();
        provider
            .register_external_instance(SandboxInstance {
                sandbox_id: "sbx-stream-cap".into(),
                provider_id: "cubesandbox".into(),
                tenant_id: "t1".into(),
                session_id: "s1".into(),
                template_id: "t".into(),
                state: SandboxState::Running,
                workdir: "/workspace".into(),
                access_token: Some("tok".into()),
                endpoint: None,
                created_at_ms: 0,
                last_used_at_ms: 0,
                volume_mounts: Vec::new(),
                backend: None,
                pause_snapshot_id: None,
                pause_remote_status: None,
                metadata: BTreeMap::new(),
            })
            .unwrap();

        let err = provider
            .fs_op(
                "sbx-stream-cap",
                SandboxFsRequest {
                    op: SandboxFsOp::ReadFile,
                    path: "huge.bin".into(),
                    session_id: Some("s1".into()),
                    sandbox_id: None,
                    provider: None,
                    content_base64: None,
                    recursive: false,
                    no_auto_provision: true,
                    max_bytes: Some(128),
                },
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("128") || err.to_string().to_lowercase().contains("large"),
            "expected streaming size cap rejection, got {err}"
        );
    })
    .await;
}
