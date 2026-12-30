//! Shared loopback HTTP S3 wire server, synthetic signed `.agipkg` fixture builder,
//! droppable `NOTIFY` broker wrapper, and multi-Pod test harness for `plugin_cluster_tests.rs`.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use agistack_api::metrics::build_metrics_router;
use agistack_api::{build_router, ApiState};
use agistack_plugins::agipkg;
use agistack_plugins::cluster_backend::{
    ClusterPluginBackend, ClusterSyncConfig, ClusterSyncHintKind, PluginSyncHintBroker,
    SyncBrokerEvent, SyncHintStream,
};
use agistack_plugins::PluginManager;
use agistack_ptc_wasm::WasmtimePtcRuntime;
use agistack_runtime::{
    HostKernel, PluginManifestV2, PluginRouteSpec, PluginRuntimeKind, RouteAuthMode,
    RouteResponseMode, WasmJsExecutorPort,
};
use agistack_storage_pg::PgStore;
use agistack_storage_s3::{S3Config, S3PluginArtifactStore};
use agistack_vault_auth::{sign_session_token, AuthClaims, TenantRole, TenantUserStore};
use async_trait::async_trait;
use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::super::{
    PgPluginClusterStateAdapter, PgPluginSyncBrokerAdapter, S3PluginArtifactBlobAdapter,
};

#[derive(Clone, Default)]
pub(super) struct LoopbackS3Server {
    objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
}

impl LoopbackS3Server {
    pub(super) async fn start() -> (Self, String, tokio::task::JoinHandle<()>) {
        let srv = Self::default();
        let state = srv.clone();
        let app = Router::new().fallback(move |req: Request<Body>| {
            let st = state.clone();
            async move { st.handle(req).await }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (srv, format!("http://{addr}"), handle)
    }

    pub(super) fn tamper_matching(&self, needle: &str, bad_bytes: Vec<u8>) -> bool {
        let mut guard = self.objects.lock().unwrap();
        let key = guard.keys().find(|k| k.contains(needle)).cloned();
        if let Some(k) = key {
            guard.insert(k, bad_bytes);
            true
        } else {
            false
        }
    }

    async fn handle(self, req: Request<Body>) -> Response {
        let method = req.method().clone();
        let path = req.uri().path().to_string();
        let if_none_match = req
            .headers()
            .get(header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let body = to_bytes(req.into_body(), 16 * 1024 * 1024)
            .await
            .unwrap_or_default()
            .to_vec();

        match method {
            Method::PUT => {
                let mut guard = self.objects.lock().unwrap();
                if if_none_match.as_deref() == Some("*") && guard.contains_key(&path) {
                    return Response::builder()
                        .status(StatusCode::PRECONDITION_FAILED)
                        .header(header::CONTENT_TYPE, "application/xml")
                        .body(Body::from(
                            "<Error><Code>PreconditionFailed</Code><Message>exists</Message></Error>",
                        ))
                        .unwrap();
                }
                guard.insert(path, body);
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::ETAG, "\"etag-ok\"")
                    .body(Body::empty())
                    .unwrap()
            }
            Method::GET => {
                let found = self.objects.lock().unwrap().get(&path).cloned();
                match found {
                    Some(bytes) => Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/octet-stream")
                        .header(header::CONTENT_LENGTH, bytes.len().to_string())
                        .body(Body::from(bytes))
                        .unwrap(),
                    None => Response::builder()
                        .status(StatusCode::NOT_FOUND)
                        .header(header::CONTENT_TYPE, "application/xml")
                        .body(Body::from(
                            "<Error><Code>NoSuchKey</Code><Message>missing</Message></Error>",
                        ))
                        .unwrap(),
                }
            }
            Method::HEAD => {
                if !path.trim_matches('/').contains('/') {
                    return StatusCode::OK.into_response();
                }
                let found = self.objects.lock().unwrap().get(&path).map(Vec::len);
                match found {
                    Some(len) => Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_LENGTH, len.to_string())
                        .body(Body::empty())
                        .unwrap(),
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            }
            Method::DELETE => {
                self.objects.lock().unwrap().remove(&path);
                StatusCode::NO_CONTENT.into_response()
            }
            _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        }
    }
}

pub(super) fn s3_test_config(endpoint: String) -> S3Config {
    S3Config {
        endpoint: Some(endpoint),
        region: "us-east-1".into(),
        bucket: "agistack-test-bucket".into(),
        access_key: "test-access".into(),
        secret_key: "test-secret".into(),
        session_token: None,
        key_prefix: Some("pr4a-cluster".into()),
        force_path_style: true,
        ensure_bucket: false,
        connect_timeout_ms: 2_000,
        operation_timeout_ms: 5_000,
        operation_attempt_timeout_ms: Some(2_000),
        max_retry_attempts: Some(2),
        stream_idle_timeout_ms: None,
    }
}

/// Wrapper broker that drops all incoming `NOTIFY` hints when `drop_incoming == true`
/// so tests can prove periodic PG catch-up converges with zero `NOTIFY` delivery.
pub(super) struct ToggleableNotifyBroker {
    pub(super) inner: PgPluginSyncBrokerAdapter,
    pub(super) drop_incoming: Arc<AtomicBool>,
}

struct ToggleableNotifyStream {
    inner: Box<dyn SyncHintStream>,
    drop_incoming: Arc<AtomicBool>,
}

#[async_trait]
impl SyncHintStream for ToggleableNotifyStream {
    async fn next_event(&mut self) -> SyncBrokerEvent {
        loop {
            let ev = self.inner.next_event().await;
            match ev {
                SyncBrokerEvent::Hint(_) if self.drop_incoming.load(Ordering::SeqCst) => continue,
                other => return other,
            }
        }
    }
}

#[async_trait]
impl PluginSyncHintBroker for ToggleableNotifyBroker {
    async fn notify(
        &self,
        project_id: &str,
        profile_name: &str,
        desired_revision: i64,
        trust_generation: i64,
        kind: ClusterSyncHintKind,
    ) -> Result<(), String> {
        self.inner
            .notify(
                project_id,
                profile_name,
                desired_revision,
                trust_generation,
                kind,
            )
            .await
    }

    async fn subscribe(&self) -> Result<Box<dyn SyncHintStream>, String> {
        let stream = self.inner.subscribe().await?;
        Ok(Box::new(ToggleableNotifyStream {
            inner: stream,
            drop_incoming: Arc::clone(&self.drop_incoming),
        }))
    }
}

pub(super) async fn http_get(addr: SocketAddr, path: &str, bearer: Option<&str>) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).await.expect("connect http");
    let mut req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    if let Some(tok) = bearer {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let raw = String::from_utf8_lossy(&buf).into_owned();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    (status, body.to_string())
}

pub(super) fn build_signed_echo_pkg(
    market_dir: &Path,
    version: &str,
    asset_body: &str,
    key_path: &Path,
) -> (PathBuf, String, String) {
    let stage = market_dir.join(format!("stage-test.echo-{version}"));
    std::fs::create_dir_all(stage.join("backend")).unwrap();
    std::fs::create_dir_all(stage.join("ui")).unwrap();
    let mut manifest = PluginManifestV2::new(
        "test.echo",
        "Echo Plugin",
        version,
        PluginRuntimeKind::WasmJs,
    );
    manifest.runtime.entry = Some("backend/index.js".into());
    manifest.assets.ui_dir = Some("ui".into());
    manifest.permissions.required = vec!["route:register:/version".into()];
    manifest.routes = vec![PluginRouteSpec {
        method: "GET".into(),
        path: "/version".into(),
        auth: RouteAuthMode::Optional,
        permission: None,
        response_mode: RouteResponseMode::Unary,
        description: "echo version and live config".into(),
        request_schema: None,
        response_schema: None,
    }];
    manifest.settings.defaults = json!({ "greeting": "hello" });
    std::fs::write(
        stage.join("agistack-plugin.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let js = format!(
        "async function handleRoute(req, config) {{ return {{ status: 200, body: {{ version: \"{version}\", greeting: (config && config.greeting) || \"hello\" }} }}; }}\n"
    );
    std::fs::write(stage.join("backend/index.js"), js).unwrap();
    std::fs::write(stage.join("ui/app.js"), asset_body).unwrap();

    let archive = market_dir.join(format!("test.echo-{version}.agipkg"));
    agipkg::pack(&stage, &archive).unwrap();
    agipkg::sign(&archive, key_path).unwrap();
    let bytes = std::fs::read(&archive).unwrap();
    let archive_sha = agistack_plugins::cluster_sync::package_sha256(&bytes);
    let extract = market_dir.join(format!("extract-test.echo-{version}"));
    agistack_plugins::cluster_sync::extract_package(&bytes, &extract, true).unwrap();
    let dir_sha = agistack_plugins::compute_dir_sha256(&extract).unwrap();
    let _ = std::fs::remove_dir_all(&stage);
    let _ = std::fs::remove_dir_all(&extract);
    (archive, archive_sha, dir_sha)
}

fn mint_superadmin_jwt(secret: &[u8], user_id: &str) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    sign_session_token(
        &AuthClaims {
            user_id: user_id.into(),
            tenant_id: "acme".into(),
            email: "sa@acme.test".into(),
            role: TenantRole::Superadmin,
            issued_at_secs: now,
            expires_at_secs: now + 3600,
            session_id: format!("sess-{user_id}"),
        },
        secret,
    )
    .unwrap()
}

pub(super) struct TestPod {
    pub(super) pm: Arc<PluginManager>,
    pub(super) api_addr: SocketAddr,
    pub(super) metrics_addr: SocketAddr,
    pub(super) sa_token: String,
    api_task: tokio::task::JoinHandle<()>,
    metrics_task: tokio::task::JoinHandle<()>,
}

pub(super) struct SpawnPodParams<'a> {
    pub(super) root: &'a Path,
    pub(super) replica_id: &'a str,
    pub(super) project_id: &'a str,
    pub(super) profile_name: &'a str,
    pub(super) pg: &'a PgStore,
    pub(super) s3_artifacts: S3PluginArtifactStore,
    pub(super) market_dir: &'a Path,
    pub(super) drop_notify: Option<Arc<AtomicBool>>,
    pub(super) fast_sync: ClusterSyncConfig,
}

impl TestPod {
    pub(super) async fn spawn(p: SpawnPodParams<'_>) -> Self {
        let kernel = HostKernel::new(p.profile_name);
        kernel.attach_storage_port(Arc::new(p.pg.scoped_storage()));
        let ptc: Arc<dyn WasmJsExecutorPort> = Arc::new(WasmtimePtcRuntime::new());
        let pm = PluginManager::new(
            p.profile_name,
            &p.root.join(p.replica_id),
            kernel.clone(),
            ptc,
        );
        pm.market().enable_local_dir(p.market_dir).unwrap();

        let pg_reg =
            p.pg.plugin_registry(p.project_id, p.profile_name, Some("pr4a-cluster"))
                .unwrap();
        let raw_broker = PgPluginSyncBrokerAdapter::new(p.pg.plugin_sync_broker(p.replica_id));
        let broker: Arc<dyn PluginSyncHintBroker> = match p.drop_notify {
            Some(flag) => Arc::new(ToggleableNotifyBroker {
                inner: raw_broker,
                drop_incoming: flag,
            }),
            None => Arc::new(raw_broker),
        };
        pm.attach_cluster_backend(ClusterPluginBackend {
            state: Arc::new(PgPluginClusterStateAdapter::new(pg_reg)),
            blobs: Arc::new(S3PluginArtifactBlobAdapter::new(p.s3_artifacts)),
            broker,
            project_id: p.project_id.to_string(),
            replica_id: p.replica_id.to_string(),
            boot_id: format!("boot-{}", p.replica_id),
            s3_key_prefix: Some("pr4a-cluster".into()),
            config: p.fast_sync,
            on_network_policy_hint: None,
        });

        let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());
        identity.ensure_tenant("acme", "Acme").unwrap();
        let (sa, _) = identity
            .create_user(
                "sa@acme.test",
                "sa",
                "StrongPass123!",
                "acme",
                TenantRole::Superadmin,
            )
            .unwrap();
        let secret = b"pr4a-host-cluster-e2e-jwt-secret-32b!".to_vec();
        let sa_token = mint_superadmin_jwt(&secret, &sa.id);
        let state = ApiState::new("cloud", kernel, Arc::clone(&pm), identity)
            .with_jwt_secret(secret)
            .with_require_auth(false);

        let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_addr = api_listener.local_addr().unwrap();
        let api_app = build_router(state.clone(), None);
        let api_task = tokio::spawn(async move {
            let _ = axum::serve(api_listener, api_app).await;
        });

        let metrics_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let metrics_addr = metrics_listener.local_addr().unwrap();
        let metrics_app = build_metrics_router(state);
        let metrics_task = tokio::spawn(async move {
            let _ = axum::serve(metrics_listener, metrics_app).await;
        });

        Self {
            pm,
            api_addr,
            metrics_addr,
            sa_token,
            api_task,
            metrics_task,
        }
    }

    pub(super) fn abort_servers(&self) {
        self.api_task.abort();
        self.metrics_task.abort();
    }
}
