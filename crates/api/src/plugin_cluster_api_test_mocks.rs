//! Shared in-memory cluster backend mocks and package builders for `plugin_cluster_api_tests`.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agistack_plugins::agipkg;
use agistack_plugins::cluster_backend::*;
use agistack_runtime::{
    route_handler, PluginFactory, PluginHttpResponse, PluginManifestV2, PluginRouteSpec,
    PluginRuntimeKind, PrincipalContext, RouteAuthMode, RouteResponseMode, RuntimeResult,
    ScopedHostApi, WsFrame, ZeroPrivilegePlugin,
};
use agistack_vault_auth::TenantUserStore;
use async_trait::async_trait;
use serde_json::{json, Value};

pub(super) struct MockStateInner {
    pub(super) head: ClusterHeadRecord,
    pub(super) artifacts: BTreeMap<String, ClusterArtifactRecord>,
    pub(super) packages: BTreeMap<String, ClusterDesiredPackageRecord>,
    pub(super) rows: BTreeMap<String, ClusterDesiredRowRecord>,
    pub(super) publishers: BTreeMap<String, ClusterTrustedPublisherRecord>,
    pub(super) tasks: Vec<ClusterTaskRecord>,
    pub(super) cluster_sync_result: Option<Result<ClusterSyncSummary, String>>,
    pub(super) list_tasks_error: Option<String>,
}

pub(super) struct ApiMockState {
    pub(super) inner: Mutex<MockStateInner>,
    pub(super) get_head_calls: AtomicUsize,
    pub(super) aggregate_calls: AtomicUsize,
}

impl ApiMockState {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(MockStateInner {
                head: ClusterHeadRecord {
                    project_id: "proj-api".into(),
                    profile_name: "cloud".into(),
                    desired_revision: 0,
                    patch_schema_version: 2,
                    bundles_json: json!([]),
                    cascade_disabled_json: json!({}),
                    bootstrap_status: ClusterBootstrapStatus::Completed,
                    bootstrap_meta_json: json!({}),
                    trust_generation: 1,
                    updated_at_ms: 1_000,
                    updated_by: None,
                },
                artifacts: BTreeMap::new(),
                packages: BTreeMap::new(),
                rows: BTreeMap::new(),
                publishers: BTreeMap::new(),
                tasks: Vec::new(),
                cluster_sync_result: None,
                list_tasks_error: None,
            }),
            get_head_calls: AtomicUsize::new(0),
            aggregate_calls: AtomicUsize::new(0),
        })
    }

    pub(super) fn get_head_call_count(&self) -> usize {
        self.get_head_calls.load(Ordering::SeqCst)
    }

    pub(super) fn aggregate_call_count(&self) -> usize {
        self.aggregate_calls.load(Ordering::SeqCst)
    }

    pub(super) fn set_cluster_sync_result(&self, res: Result<ClusterSyncSummary, String>) {
        self.inner.lock().unwrap().cluster_sync_result = Some(res);
    }

    pub(super) fn set_list_tasks_error(&self, err: Option<String>) {
        self.inner.lock().unwrap().list_tasks_error = err;
    }

    pub(super) fn seed_package(&self, p: SeedPackage<'_>) {
        let mut g = self.inner.lock().unwrap();
        g.publishers.insert(
            p.key_id.into(),
            ClusterTrustedPublisherRecord {
                key_id: p.key_id.into(),
                public_key_ed25519: p.pub_b64.trim().into(),
                label: "API Test".into(),
                created_at_ms: 1_000,
            },
        );
        g.artifacts.insert(
            p.archive_sha.into(),
            ClusterArtifactRecord {
                project_id: "proj-api".into(),
                archive_sha256: p.archive_sha.into(),
                storage_generation: 1,
                gc_state: ClusterArtifactGcState::Active,
                dir_sha256: p.dir_sha.into(),
                plugin_id: p.pkg_id.into(),
                version: p.version.into(),
                schema_version: p.manifest.schema_version.clone(),
                runtime_kind: "declarative".into(),
                parallel: false,
                signer_key_id: Some(p.key_id.into()),
                package_trust_json: json!({}),
                manifest_json: serde_json::to_value(p.manifest).unwrap(),
                s3_object_key: format!("k/{}.g1.agipkg", p.archive_sha),
                archive_bytes: p.archive_bytes as i64,
                created_at_ms: 1_000,
                gc_after_ms: None,
            },
        );
        g.packages.insert(
            p.pkg_id.into(),
            ClusterDesiredPackageRecord {
                plugin_id: p.pkg_id.into(),
                installation_id: "inst-1".into(),
                parallel_revision: 1,
                current_archive_sha256: p.archive_sha.into(),
                current_dir_sha256: p.dir_sha.into(),
                current_version: p.version.into(),
                previous_archive_sha256: None,
                previous_dir_sha256: None,
                previous_version: None,
                source: "test".into(),
                unavailable_optional_json: json!([]),
                updated_at_ms: 1_000,
            },
        );
        g.rows.insert(
            p.pkg_id.into(),
            ClusterDesiredRowRecord {
                row_id: p.pkg_id.into(),
                plugin_id: p.pkg_id.into(),
                instance_key: None,
                source: ClusterRowSource::Installed,
                enabled: true,
                config_json: json!({}),
                config_revision: 1,
                granted_permissions_json: None,
                updated_at_ms: 1_000,
            },
        );
        g.head.desired_revision += 1;
        g.head.trust_generation += 1;
    }
}

pub(super) struct SeedPackage<'a> {
    pub(super) key_id: &'a str,
    pub(super) pub_b64: &'a str,
    pub(super) pkg_id: &'a str,
    pub(super) version: &'a str,
    pub(super) archive_sha: &'a str,
    pub(super) dir_sha: &'a str,
    pub(super) manifest: &'a PluginManifestV2,
    pub(super) archive_bytes: usize,
}

#[async_trait]
impl PluginClusterStateStore for ApiMockState {
    async fn server_now_ms(&self) -> Result<i64, String> {
        Ok(10_000)
    }
    async fn ensure_head(&self) -> Result<ClusterHeadRecord, String> {
        Ok(self.inner.lock().unwrap().head.clone())
    }
    async fn get_head(&self) -> Result<Option<ClusterHeadRecord>, String> {
        self.get_head_calls.fetch_add(1, Ordering::SeqCst);
        Ok(Some(self.inner.lock().unwrap().head.clone()))
    }
    async fn get_desired_snapshot(&self) -> Result<Option<ClusterDesiredSnapshot>, String> {
        let g = self.inner.lock().unwrap();
        Ok(Some(ClusterDesiredSnapshot {
            head: g.head.clone(),
            packages: g.packages.values().cloned().collect(),
            rows: g.rows.values().cloned().collect(),
            trusted_publishers: g.publishers.values().cloned().collect(),
            market_indexes: Vec::new(),
            compat_exemptions: Vec::new(),
        }))
    }
    async fn commit_desired_mutation(
        &self,
        m: &ClusterDesiredMutation,
    ) -> Result<ClusterCommitOutcome, String> {
        let mut g = self.inner.lock().unwrap();
        if g.head.desired_revision != m.expected_desired_revision {
            return Ok(ClusterCommitOutcome::RevisionConflict {
                current_revision: g.head.desired_revision,
            });
        }
        g.head.desired_revision += 1;
        Ok(ClusterCommitOutcome::Committed(g.head.clone()))
    }
    async fn reserve_artifact_generation(
        &self,
        _input: &ClusterReserveArtifactInput,
    ) -> Result<ClusterReserveArtifactOutcome, String> {
        Err("unused".into())
    }
    async fn get_artifact(&self, sha: &str) -> Result<Option<ClusterArtifactRecord>, String> {
        Ok(self.inner.lock().unwrap().artifacts.get(sha).cloned())
    }
    async fn enqueue_task(
        &self,
        input: &ClusterEnqueueTaskInput,
    ) -> Result<ClusterEnqueueTaskOutcome, String> {
        let mut g = self.inner.lock().unwrap();
        if let Some(key) = &input.idempotency_key {
            if let Some(existing) = g
                .tasks
                .iter()
                .find(|t| t.idempotency_key.as_deref() == Some(key.as_str()))
            {
                return Ok(ClusterEnqueueTaskOutcome::Deduplicated(existing.clone()));
            }
        }
        if g.tasks.iter().any(|t| {
            t.plugin_id == input.plugin_id
                && matches!(
                    t.status,
                    ClusterTaskStatus::Pending | ClusterTaskStatus::Running
                )
        }) {
            return Ok(ClusterEnqueueTaskOutcome::ActivePluginConflict);
        }
        let rec = ClusterTaskRecord {
            task_id: input.task_id.clone(),
            project_id: "proj-api".into(),
            profile_name: "cloud".into(),
            batch_id: input.batch_id.clone(),
            plugin_id: input.plugin_id.clone(),
            operation: input.operation,
            status: ClusterTaskStatus::Pending,
            idempotency_key: input.idempotency_key.clone(),
            expected_patch_revision: input.expected_patch_revision,
            request_json: input.request_json.clone(),
            result_json: None,
            target_desired_revision: None,
            error_message: None,
            log_lines_json: json!([]),
            attempt_count: 0,
            lease_epoch: 0,
            claimed_by_replica: None,
            lease_expires_at_ms: None,
            created_at_ms: 10_000,
            started_at_ms: None,
            finished_at_ms: None,
        };
        g.tasks.push(rec.clone());
        Ok(ClusterEnqueueTaskOutcome::Enqueued(rec))
    }
    async fn claim_next_task(
        &self,
        _: &str,
        _: i64,
        _: i32,
    ) -> Result<Option<ClusterTaskRecord>, String> {
        Ok(None)
    }
    async fn renew_task_lease(&self, _: &str, _: &str, _: i64, _: i64) -> Result<bool, String> {
        Ok(true)
    }
    async fn append_task_log(&self, _: &str, _: &str, _: i64, _: &str) -> Result<bool, String> {
        Ok(true)
    }
    async fn finish_task(
        &self,
        _: &ClusterFinishTaskInput,
    ) -> Result<Option<ClusterTaskRecord>, String> {
        Ok(None)
    }
    async fn cancel_task(&self, _: &str, _: &str) -> Result<Option<ClusterTaskRecord>, String> {
        Ok(None)
    }
    async fn fail_exhausted_expired_tasks(&self, _: i32, _: &str) -> Result<u64, String> {
        Ok(0)
    }
    async fn get_task(&self, id: &str) -> Result<Option<ClusterTaskRecord>, String> {
        Ok(self
            .inner
            .lock()
            .unwrap()
            .tasks
            .iter()
            .find(|t| t.task_id == id)
            .cloned())
    }
    async fn list_tasks(&self, limit: i64) -> Result<Vec<ClusterTaskRecord>, String> {
        let g = self.inner.lock().unwrap();
        if let Some(err) = g.list_tasks_error.as_ref() {
            return Err(err.clone());
        }
        Ok(g.tasks.iter().take(limit as usize).cloned().collect())
    }
    async fn append_hub_log(&self, e: &ClusterNewHubLog) -> Result<ClusterHubLogRecord, String> {
        Ok(ClusterHubLogRecord {
            seq: 1,
            project_id: "proj-api".into(),
            profile_name: "cloud".into(),
            replica_id: e.replica_id.clone(),
            plugin_id: e.plugin_id.clone(),
            action: e.action.clone(),
            level: e.level.clone(),
            message: e.message.clone(),
            created_at_ms: 10_000,
        })
    }
    async fn list_hub_logs(&self, _: i64) -> Result<Vec<ClusterHubLogRecord>, String> {
        Ok(Vec::new())
    }
    async fn upsert_replica_state(
        &self,
        i: &ClusterUpsertReplicaStateInput,
    ) -> Result<ClusterReplicaStateRecord, String> {
        Ok(ClusterReplicaStateRecord {
            project_id: "proj-api".into(),
            profile_name: "cloud".into(),
            replica_id: i.replica_id.clone(),
            boot_id: i.boot_id.clone(),
            host_version: i.host_version.clone(),
            applied_revision: i.applied_revision,
            applied_trust_generation: i.applied_trust_generation,
            sync_phase: i.sync_phase,
            plugins_json: i.plugins_json.clone(),
            last_error: i.last_error.clone(),
            last_sync_ms: i.last_sync_ms,
            heartbeat_at_ms: 10_000,
            lease_expires_at_ms: 40_000,
        })
    }
    async fn mark_replica_draining(&self, _: &str, _: &str) -> Result<bool, String> {
        Ok(true)
    }
    async fn list_live_replicas(&self) -> Result<Vec<ClusterReplicaStateRecord>, String> {
        Ok(Vec::new())
    }
    async fn aggregate_cluster_sync(&self) -> Result<ClusterSyncSummary, String> {
        self.aggregate_calls.fetch_add(1, Ordering::SeqCst);
        let g = self.inner.lock().unwrap();
        if let Some(ref res) = g.cluster_sync_result {
            return res.clone();
        }
        Ok(ClusterSyncSummary {
            desired_revision: g.head.desired_revision,
            active_replicas: 1,
            synced_replicas: 1,
            syncing_replicas: 0,
            degraded_replicas: 0,
            status: ClusterSyncStatus::Synced,
            replicas: Vec::new(),
        })
    }
    async fn stage_unreferenced_for_gc(
        &self,
        _: ClusterStageGcOptions,
    ) -> Result<Vec<ClusterS3GcQueueEntry>, String> {
        Ok(Vec::new())
    }
    async fn claim_gc_queue_batch(
        &self,
        _: &str,
        _: i64,
        _: i64,
    ) -> Result<Vec<ClusterS3GcQueueEntry>, String> {
        Ok(Vec::new())
    }
    async fn release_gc_lease(&self, _: &str, _: i64, _: &str) -> Result<bool, String> {
        Ok(true)
    }
    async fn confirm_s3_deleted(&self, _: &str, _: i64) -> Result<bool, String> {
        Ok(true)
    }
    async fn count_other_profile_references(&self, _: &str) -> Result<i64, String> {
        Ok(0)
    }
    async fn set_bootstrap_status(
        &self,
        status: ClusterBootstrapStatus,
        meta_json: Value,
    ) -> Result<Option<ClusterHeadRecord>, String> {
        let mut g = self.inner.lock().unwrap();
        if g.head.desired_revision != 0 {
            return Ok(None);
        }
        g.head.bootstrap_status = status;
        g.head.bootstrap_meta_json = meta_json;
        Ok(Some(g.head.clone()))
    }
}

#[derive(Default)]
pub(super) struct ApiMockBlobs {
    pub(super) objects: Mutex<BTreeMap<(String, i64), Vec<u8>>>,
    pub(super) delay_ms: Mutex<u64>,
}

#[async_trait]
impl PluginArtifactBlobStore for ApiMockBlobs {
    async fn put_once_expected(&self, sha: &str, gen: i64, bytes: Vec<u8>) -> Result<(), String> {
        self.objects
            .lock()
            .unwrap()
            .insert((sha.into(), gen), bytes);
        Ok(())
    }
    async fn get_verified(&self, sha: &str, gen: i64) -> Result<Vec<u8>, String> {
        let d = *self.delay_ms.lock().unwrap();
        if d > 0 {
            tokio::time::sleep(Duration::from_millis(d)).await;
        }
        self.objects
            .lock()
            .unwrap()
            .get(&(sha.into(), gen))
            .cloned()
            .ok_or_else(|| "missing blob".into())
    }
    async fn delete_unreferenced(&self, _: &str, _: i64) -> Result<(), String> {
        Ok(())
    }
}

pub(super) struct NoopBroker;
struct PendingStream;

#[async_trait]
impl SyncHintStream for PendingStream {
    async fn next_event(&mut self) -> SyncBrokerEvent {
        std::future::pending().await
    }
}

#[async_trait]
impl PluginSyncHintBroker for NoopBroker {
    async fn notify(
        &self,
        _: &str,
        _: &str,
        _: i64,
        _: i64,
        _: ClusterSyncHintKind,
    ) -> Result<(), String> {
        Ok(())
    }
    async fn subscribe(&self) -> Result<Box<dyn SyncHintStream>, String> {
        Ok(Box::new(PendingStream))
    }
}

pub(super) fn build_pkg(
    dir: &Path,
    id: &str,
    version: &str,
    body: &str,
    key: &Path,
) -> (Vec<u8>, String, String, PluginManifestV2) {
    let stage = dir.join(format!("s-{id}-{version}"));
    std::fs::create_dir_all(stage.join("ui")).unwrap();
    let mut m = PluginManifestV2::new(id, id, version, PluginRuntimeKind::Declarative);
    m.assets.ui_dir = Some("ui".into());
    std::fs::write(
        stage.join("agistack-plugin.json"),
        serde_json::to_vec(&m).unwrap(),
    )
    .unwrap();
    std::fs::write(stage.join("ui/app.js"), body).unwrap();
    let archive = dir.join(format!("{id}-{version}.agipkg"));
    agipkg::pack(&stage, &archive).unwrap();
    agipkg::sign(&archive, key).unwrap();
    let bytes = std::fs::read(&archive).unwrap();
    let sha = agistack_plugins::cluster_sync::package_sha256(&bytes);
    let extract = dir.join(format!("x-{id}-{version}"));
    agistack_plugins::cluster_sync::extract_package(&bytes, &extract, true).unwrap();
    let dir_sha = agistack_plugins::compute_dir_sha256(&extract).unwrap();
    (bytes, sha, dir_sha, m)
}

/// Native plugin registering HTTP `GET /ping` and WS `/stream` (`RouteAuthMode::Required`)
/// for C1/I6 route-miss and stale-generation catch-up verification.
struct DynEchoPlugin;

impl DynEchoPlugin {
    fn build_manifest() -> PluginManifestV2 {
        let mut m = PluginManifestV2::new(
            "dyn.echo",
            "Dyn Echo",
            "1.0.0",
            PluginRuntimeKind::NativeModule,
        );
        m.permissions.required = vec![
            "route:register:/ping".into(),
            "route:register:/stream".into(),
        ];
        m.permissions.optional = vec!["event:publish:dyn.opt".into()];
        m.routes.push(PluginRouteSpec {
            response_mode: RouteResponseMode::Unary,
            method: "GET".into(),
            path: "/ping".into(),
            auth: RouteAuthMode::Required,
            permission: None,
            description: "Health ping".into(),
            request_schema: None,
            response_schema: None,
        });
        m.routes.push(PluginRouteSpec {
            response_mode: RouteResponseMode::DuplexWs,
            method: "WS".into(),
            path: "/stream".into(),
            auth: RouteAuthMode::Required,
            permission: None,
            description: "Echo WS stream".into(),
            request_schema: None,
            response_schema: None,
        });
        m
    }
}

#[async_trait]
impl ZeroPrivilegePlugin for DynEchoPlugin {
    fn manifest(&self) -> PluginManifestV2 {
        Self::build_manifest()
    }

    async fn activate(&self, api: &ScopedHostApi) -> RuntimeResult<()> {
        api.routes_register(
            "GET",
            "/ping",
            route_handler(|_req| async {
                PluginHttpResponse::ok_json(&json!({ "ok": true, "plugin": "dyn.echo" }))
            }),
        )?;
        api.ws_register(
            "/stream",
            RouteAuthMode::Required,
            None,
            Arc::new(|mut session| {
                Box::pin(async move {
                    if let Some(WsFrame::Text(txt)) = session.stream.next_frame().await {
                        let _ = session
                            .sink
                            .send_frame(WsFrame::Text(format!("echo:{txt}")))
                            .await;
                    }
                    let _ = session.sink.close().await;
                })
            }),
        )?;
        Ok(())
    }
}

pub(super) struct DynEchoFactory;

impl PluginFactory for DynEchoFactory {
    fn manifest(&self) -> PluginManifestV2 {
        DynEchoPlugin::build_manifest()
    }

    fn build(&self) -> Arc<dyn ZeroPrivilegePlugin> {
        Arc::new(DynEchoPlugin)
    }
}

pub(super) fn setup_identity_and_superadmin(
) -> (Arc<TenantUserStore>, Vec<u8>, String, PrincipalContext) {
    let identity = Arc::new(TenantUserStore::open_in_memory().unwrap());
    identity.ensure_tenant("acme", "Acme").unwrap();
    let (sa, _) = identity
        .create_user(
            "sa@acme.test",
            "sa",
            "StrongPass123!",
            "acme",
            agistack_vault_auth::TenantRole::Superadmin,
        )
        .unwrap();
    let jwt_secret = b"pr4a-api-cluster-test-jwt-secret-32b!".to_vec();
    let sa_token = crate::security_pr1b_tests::mint_jwt(
        &jwt_secret,
        "acme",
        &sa.id,
        agistack_vault_auth::TenantRole::Superadmin,
    );
    let principal = PrincipalContext {
        tenant_id: "acme".into(),
        user_id: sa.id,
        role: "superadmin".into(),
        auth_method: "jwt".into(),
        permissions: agistack_runtime::HostKernel::new("perm-ref")
            .permissions()
            .effective_permissions_for_role("superadmin"),
        ..PrincipalContext::anonymous("acme")
    };
    (identity, jwt_secret, sa_token, principal)
}

/// Native plugin whose HTTP `GET /open` and WS `/open` routes start as `RouteAuthMode::Public`
/// (`permission: None`) in v1 and tighten to `RouteAuthMode::Required` (`permission: None`) in v2.
struct PublicToRequiredPlugin {
    require_auth_now: Arc<std::sync::atomic::AtomicBool>,
}

impl PublicToRequiredPlugin {
    fn build_manifest(require_auth_now: bool) -> PluginManifestV2 {
        let auth = if require_auth_now {
            RouteAuthMode::Required
        } else {
            RouteAuthMode::Public
        };
        let mut m = PluginManifestV2::new(
            "pub.upgrade",
            "Pub Upgrade",
            if require_auth_now { "2.0.0" } else { "1.0.0" },
            PluginRuntimeKind::NativeModule,
        );
        m.permissions.required = vec!["route:register:/open".into()];
        m.permissions.optional = vec!["event:publish:pub.opt".into()];
        m.routes.push(PluginRouteSpec {
            response_mode: RouteResponseMode::Unary,
            method: "GET".into(),
            path: "/open".into(),
            auth,
            permission: None,
            description: "Route upgrading from Public to Required".into(),
            request_schema: None,
            response_schema: None,
        });
        m.routes.push(PluginRouteSpec {
            response_mode: RouteResponseMode::DuplexWs,
            method: "WS".into(),
            path: "/open".into(),
            auth,
            permission: None,
            description: "WS route upgrading from Public to Required".into(),
            request_schema: None,
            response_schema: None,
        });
        m
    }
}

#[async_trait]
impl ZeroPrivilegePlugin for PublicToRequiredPlugin {
    fn manifest(&self) -> PluginManifestV2 {
        Self::build_manifest(self.require_auth_now.load(Ordering::SeqCst))
    }

    async fn activate(&self, api: &ScopedHostApi) -> RuntimeResult<()> {
        let require_now = self.require_auth_now.load(Ordering::SeqCst);
        let auth = if require_now {
            RouteAuthMode::Required
        } else {
            RouteAuthMode::Public
        };
        api.routes_register(
            "GET",
            "/open",
            route_handler(move |_req| async move {
                PluginHttpResponse::ok_json(&json!({ "ok": true, "v2": require_now }))
            }),
        )?;
        api.ws_register(
            "/open",
            auth,
            None,
            Arc::new(|mut session| {
                Box::pin(async move {
                    let _ = session
                        .sink
                        .send_frame(WsFrame::Text("ws-open-ok".into()))
                        .await;
                    let _ = session.sink.close().await;
                })
            }),
        )?;
        Ok(())
    }
}

pub(super) struct PublicToRequiredFactory {
    pub(super) require_auth_now: Arc<std::sync::atomic::AtomicBool>,
}

impl PluginFactory for PublicToRequiredFactory {
    fn manifest(&self) -> PluginManifestV2 {
        PublicToRequiredPlugin::build_manifest(self.require_auth_now.load(Ordering::SeqCst))
    }

    fn build(&self) -> Arc<dyn ZeroPrivilegePlugin> {
        Arc::new(PublicToRequiredPlugin {
            require_auth_now: Arc::clone(&self.require_auth_now),
        })
    }
}
