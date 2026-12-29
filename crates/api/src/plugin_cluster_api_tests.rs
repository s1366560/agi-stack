//! Offline API tests for Cloud multi-replica plugin sync (RFC 0001 Phase 3):
//! - Strict Fail-Closed U3 cold-start `GET /ready == 503` before `boot_synced`, flipping to `200`.
//! - Prometheus `GET /metrics` exposing `agistack_plugin_sync_degraded`,
//!   `agistack_plugin_sync_lag_revisions`, and `agistack_plugin_sync_catchup_total`.
//! - Single-flight bounded data-plane catch-up returning `503 PLUGIN_SYNCING` + `Retry-After: 2`
//!   when lagging/timed-out/degraded, and `200` after convergence.
//! - `DeclarativeOnly` mode rejecting plugin writes with `403 PLUGIN_MANAGEMENT_DECLARATIVE_ONLY`
//!   while allowing reads.
//! - `Idempotency-Key` header deduplication and `409` active-plugin task conflict.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agistack_plugins::agipkg;
use agistack_plugins::cluster_backend::*;
use agistack_plugins::PluginManager;
use agistack_runtime::{HostKernel, PluginManifestV2, PluginRuntimeKind};
use agistack_vault_auth::TenantUserStore;
use async_trait::async_trait;
use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::build_router;
use crate::metrics::build_metrics_router;
use crate::state::ApiState;
use crate::tests::NoopWasmJsExecutor;

struct MockStateInner {
    head: ClusterHeadRecord,
    artifacts: BTreeMap<String, ClusterArtifactRecord>,
    packages: BTreeMap<String, ClusterDesiredPackageRecord>,
    rows: BTreeMap<String, ClusterDesiredRowRecord>,
    publishers: BTreeMap<String, ClusterTrustedPublisherRecord>,
    tasks: Vec<ClusterTaskRecord>,
}

struct ApiMockState(Mutex<MockStateInner>);

impl ApiMockState {
    fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(MockStateInner {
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
        })))
    }

    fn seed_package(&self, p: SeedPackage<'_>) {
        let mut g = self.0.lock().unwrap();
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

struct SeedPackage<'a> {
    key_id: &'a str,
    pub_b64: &'a str,
    pkg_id: &'a str,
    version: &'a str,
    archive_sha: &'a str,
    dir_sha: &'a str,
    manifest: &'a PluginManifestV2,
    archive_bytes: usize,
}

#[async_trait]
impl PluginClusterStateStore for ApiMockState {
    async fn server_now_ms(&self) -> Result<i64, String> {
        Ok(10_000)
    }
    async fn ensure_head(&self) -> Result<ClusterHeadRecord, String> {
        Ok(self.0.lock().unwrap().head.clone())
    }
    async fn get_head(&self) -> Result<Option<ClusterHeadRecord>, String> {
        Ok(Some(self.0.lock().unwrap().head.clone()))
    }
    async fn get_desired_snapshot(&self) -> Result<Option<ClusterDesiredSnapshot>, String> {
        let g = self.0.lock().unwrap();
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
        let mut g = self.0.lock().unwrap();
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
        Ok(self.0.lock().unwrap().artifacts.get(sha).cloned())
    }
    async fn enqueue_task(
        &self,
        input: &ClusterEnqueueTaskInput,
    ) -> Result<ClusterEnqueueTaskOutcome, String> {
        let mut g = self.0.lock().unwrap();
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
            .0
            .lock()
            .unwrap()
            .tasks
            .iter()
            .find(|t| t.task_id == id)
            .cloned())
    }
    async fn list_tasks(&self, limit: i64) -> Result<Vec<ClusterTaskRecord>, String> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .tasks
            .iter()
            .take(limit as usize)
            .cloned()
            .collect())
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
        Ok(ClusterSyncSummary {
            desired_revision: 0,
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
}

#[derive(Default)]
struct ApiMockBlobs {
    objects: Mutex<BTreeMap<(String, i64), Vec<u8>>>,
    delay_ms: Mutex<u64>,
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

struct NoopBroker;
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

fn build_pkg(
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
    let sha = agipkg::sha256(&bytes);
    let extract = dir.join(format!("x-{id}-{version}"));
    agipkg::extract(&bytes, &extract, true).unwrap();
    let dir_sha = agistack_plugins::compute_dir_sha256(&extract).unwrap();
    (bytes, sha, dir_sha, m)
}

#[tokio::test]
async fn ready_metrics_503_syncing_declarative_only_and_idempotency_key_end_to_end() {
    let root = std::env::temp_dir().join(format!("agistack-api-cluster-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let key_path = root.join("pub.key");
    let key_id = agipkg::keygen(&key_path).unwrap();
    let pub_b64 = std::fs::read_to_string(root.join("pub.pub")).unwrap();
    let (bytes, sha, dir_sha, manifest) =
        build_pkg(&root, "test.ui", "1.0.0", "console.log('v1');", &key_path);

    let cluster_state = ApiMockState::new();
    cluster_state.seed_package(SeedPackage {
        key_id: &key_id,
        pub_b64: &pub_b64,
        pkg_id: "test.ui",
        version: "1.0.0",
        archive_sha: &sha,
        dir_sha: &dir_sha,
        manifest: &manifest,
        archive_bytes: bytes.len(),
    });
    let blobs = Arc::new(ApiMockBlobs::default());
    blobs.put_once_expected(&sha, 1, bytes).await.unwrap();

    let kernel = HostKernel::new("api-cluster-test");
    let pm = PluginManager::new(
        "cloud",
        &root.join("pod"),
        kernel.clone(),
        Arc::new(NoopWasmJsExecutor),
    );
    pm.attach_cluster_backend(ClusterPluginBackend {
        state: cluster_state,
        blobs: blobs.clone(),
        broker: Arc::new(NoopBroker),
        project_id: "proj-api".into(),
        replica_id: "pod-1".into(),
        boot_id: "boot-1".into(),
        s3_key_prefix: None,
        config: ClusterSyncConfig {
            data_plane_catchup_timeout: Duration::from_millis(25),
            ..Default::default()
        },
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
    let mut state =
        ApiState::new("cloud", kernel, pm.clone(), identity).with_jwt_secret(jwt_secret);
    state.require_auth = false;
    let app = build_router(state.clone(), None);
    let metrics_app = build_metrics_router(state.clone());

    // 1. Cold-start strict Fail-Closed U3: `/ready` MUST return 503 before `boot_synced == true`!
    let r0 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r0.status(), StatusCode::SERVICE_UNAVAILABLE);
    let r0_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(r0.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(r0_json["ready"], false);
    assert_eq!(r0_json["plugins"], "bootstrapping");

    // 2. Data-plane asset miss when blob fetch exceeds bounded catch-up -> 503 PLUGIN_SYNCING + Retry-After: 2!
    *blobs.delay_ms.lock().unwrap() = 80;
    let miss_503 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/plugins/test.ui/assets/ui/app.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(miss_503.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(miss_503.headers().get(header::RETRY_AFTER).unwrap(), "2");
    let miss_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(miss_503.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(miss_json["code"], "PLUGIN_SYNCING");

    // Wait for in-flight leader to finish, clear delay, and hit asset again -> 200 OK!
    tokio::time::sleep(Duration::from_millis(120)).await;
    *blobs.delay_ms.lock().unwrap() = 0;
    let hit_200 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/plugins/test.ui/assets/ui/app.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hit_200.status(), StatusCode::OK);
    let asset_body = axum::body::to_bytes(hit_200.into_body(), 64 * 1024)
        .await
        .unwrap();
    assert_eq!(asset_body.as_ref(), b"console.log('v1');");

    // 3. After convergence, `/ready` flips to 200 OK and `/metrics` renders all 3 sync metrics!
    let r1 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);

    let m = metrics_app
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(m.status(), StatusCode::OK);
    let m_text = String::from_utf8(
        axum::body::to_bytes(m.into_body(), 256 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(m_text.contains("agistack_plugin_sync_degraded 0"));
    assert!(m_text.contains("agistack_plugin_sync_lag_revisions 0"));
    assert!(m_text.contains("agistack_plugin_sync_catchup_total 1"));

    // 4. `Idempotency-Key` deduplication and `409` active plugin conflict on `/api/v1/plugins/install`.
    let auth_header = format!("Bearer {sa_token}");
    let make_install = |idem: Option<&str>| {
        let mut b = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/plugins/install")
            .header(header::AUTHORIZATION, &auth_header)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(k) = idem {
            b = b.header("Idempotency-Key", k);
        }
        b.body(Body::from(json!({"spec": "demo.new@1.0.0"}).to_string()))
            .unwrap()
    };
    let i1 = app
        .clone()
        .oneshot(make_install(Some("key-abc")))
        .await
        .unwrap();
    assert_eq!(i1.status(), StatusCode::OK);
    let t1: Value = serde_json::from_slice(
        &axum::body::to_bytes(i1.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let i2 = app
        .clone()
        .oneshot(make_install(Some("key-abc")))
        .await
        .unwrap();
    assert_eq!(i2.status(), StatusCode::OK);
    let t2: Value = serde_json::from_slice(
        &axum::body::to_bytes(i2.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(t1["id"], t2["id"]);

    let i3 = app.clone().oneshot(make_install(None)).await.unwrap();
    assert_eq!(i3.status(), StatusCode::CONFLICT);

    // 5. `DeclarativeOnly` rejects runtime writes with 403 PLUGIN_MANAGEMENT_DECLARATIVE_ONLY, allows reads.
    pm.set_management_mode(PluginManagementMode::DeclarativeOnly);
    let read_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/plugins")
                .header(header::AUTHORIZATION, &auth_header)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(read_ok.status(), StatusCode::OK);

    let write_403 = app.oneshot(make_install(Some("key-other"))).await.unwrap();
    assert_eq!(write_403.status(), StatusCode::FORBIDDEN);
    let w_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(write_403.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(w_json["code"], "PLUGIN_MANAGEMENT_DECLARATIVE_ONLY");

    let _ = std::fs::remove_dir_all(&root);
}
