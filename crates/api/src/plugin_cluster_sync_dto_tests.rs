//! Wire-contract tests for `PluginClusterSyncDto`, `PluginReplicaSyncDto`,
//! `PluginOverviewDto.cluster_sync`, and `PluginTaskDto.{target_desired_revision,cluster_sync}`
//! (RFC 0001 Phase 4).

use std::sync::Arc;

use agistack_plugins::cluster_backend::*;
use agistack_plugins::PluginManager;
use agistack_runtime::HostKernel;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use super::mocks::{setup_identity_and_superadmin, ApiMockBlobs, ApiMockState, NoopBroker};
use crate::build_router;
use crate::state::ApiState;
use crate::tests::NoopWasmJsExecutor;

fn make_replica(
    id: &str,
    applied_revision: i64,
    phase: ClusterSyncPhase,
    last_error: Option<&str>,
) -> ClusterReplicaStateRecord {
    ClusterReplicaStateRecord {
        project_id: "proj-api".into(),
        profile_name: "cloud".into(),
        replica_id: id.into(),
        boot_id: format!("boot-{id}"),
        host_version: "0.2.0".into(),
        applied_revision,
        applied_trust_generation: 1,
        sync_phase: phase,
        plugins_json: json!([]),
        last_error: last_error.map(str::to_owned),
        last_sync_ms: 1_700_000_000_000,
        heartbeat_at_ms: 1_700_000_000_000,
        lease_expires_at_ms: 1_700_000_030_000,
    }
}

fn make_task(id: &str, target_rev: Option<i64>) -> ClusterTaskRecord {
    ClusterTaskRecord {
        task_id: id.into(),
        project_id: "proj-api".into(),
        profile_name: "cloud".into(),
        batch_id: None,
        plugin_id: "demo.sync".into(),
        operation: ClusterTaskOperation::Install,
        idempotency_key: None,
        expected_patch_revision: Some(4),
        request_json: json!({ "spec": "demo.sync@1.0.0" }),
        status: ClusterTaskStatus::Succeeded,
        claimed_by_replica: Some("pod-a".into()),
        lease_epoch: 1,
        lease_expires_at_ms: None,
        attempt_count: 1,
        target_desired_revision: target_rev,
        result_json: Some(json!({ "needs_reload": true, "needs_restart": false })),
        error_message: None,
        log_lines_json: json!(["committed desired_revision=5"]),
        created_at_ms: 1_700_000_000_000,
        started_at_ms: Some(1_700_000_000_100),
        finished_at_ms: Some(1_700_000_000_500),
    }
}

async fn get_json(app: &axum::Router, uri: &str, token: &str) -> Value {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(uri)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "GET {uri} should succeed");
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn single_node_omits_cluster_sync_from_overview_and_tasks() {
    let root = std::env::temp_dir().join(format!("agistack-single-sync-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("desktop");
    let pm = PluginManager::new(
        "desktop",
        &root,
        kernel.clone(),
        Arc::new(NoopWasmJsExecutor),
    );
    let (identity, jwt_secret, sa_token, _) = setup_identity_and_superadmin();
    let state = ApiState::new("desktop", kernel, pm, identity)
        .with_jwt_secret(jwt_secret)
        .with_require_auth(true);
    let app = build_router(state, None);

    let overview = get_json(&app, "/api/v1/plugins", &sa_token).await;
    assert!(
        overview.get("cluster_sync").is_none(),
        "single-node overview must omit cluster_sync, got: {overview}"
    );

    let tasks = get_json(&app, "/api/v1/plugins/tasks", &sa_token).await;
    assert!(tasks.is_array());
    for item in tasks.as_array().unwrap() {
        assert!(item.get("cluster_sync").is_none());
        assert!(item.get("target_desired_revision").is_none());
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn cluster_mode_populates_all_sync_states_management_mode_and_target_revision() {
    let root = std::env::temp_dir().join(format!("agistack-cluster-dto-{}", uuid::Uuid::new_v4()));
    let kernel = HostKernel::new("cloud");
    let pm = PluginManager::new("cloud", &root, kernel.clone(), Arc::new(NoopWasmJsExecutor));
    let cluster_state = ApiMockState::new();
    {
        let mut g = cluster_state.inner.lock().unwrap();
        g.head.desired_revision = 5;
        g.tasks.push(make_task("ptask-done-5", Some(5)));
        g.tasks.push(make_task("ptask-done-4", Some(4)));
    }
    pm.attach_cluster_backend(ClusterPluginBackend {
        state: cluster_state.clone(),
        blobs: Arc::new(ApiMockBlobs::default()),
        broker: Arc::new(NoopBroker),
        project_id: "proj-api".into(),
        replica_id: "pod-a".into(),
        boot_id: "boot-a".into(),
        s3_key_prefix: None,
        config: ClusterSyncConfig::default(),
        on_network_policy_hint: None,
    });

    let (identity, jwt_secret, sa_token, _) = setup_identity_and_superadmin();
    let state = ApiState::new("cloud", kernel, pm.clone(), identity)
        .with_jwt_secret(jwt_secret)
        .with_require_auth(true);
    let app = build_router(state, None);

    // 1. Synced + dynamic mode on overview, task list, and single task (1 aggregate call per handler).
    cluster_state.set_cluster_sync_result(Ok(ClusterSyncSummary {
        desired_revision: 5,
        active_replicas: 2,
        synced_replicas: 2,
        syncing_replicas: 0,
        degraded_replicas: 0,
        status: ClusterSyncStatus::Synced,
        replicas: vec![
            make_replica("pod-a", 5, ClusterSyncPhase::Synced, None),
            make_replica("pod-b", 5, ClusterSyncPhase::Synced, None),
        ],
    }));

    let calls_before = cluster_state.aggregate_call_count();
    let overview = get_json(&app, "/api/v1/plugins", &sa_token).await;
    assert_eq!(cluster_state.aggregate_call_count(), calls_before + 1);
    assert_eq!(overview["cluster_sync"]["status"], "synced");
    assert_eq!(overview["cluster_sync"]["desired_revision"], 5);
    assert_eq!(overview["cluster_sync"]["active_replicas"], 2);
    assert_eq!(overview["cluster_sync"]["synced_replicas"], 2);
    assert_eq!(overview["cluster_sync"]["management_mode"], "dynamic");
    assert_eq!(
        overview["cluster_sync"]["replicas"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(overview["tasks"][0]["target_desired_revision"], 5);
    assert_eq!(overview["tasks"][0]["cluster_sync"]["status"], "synced");

    let calls_before = cluster_state.aggregate_call_count();
    let tasks = get_json(&app, "/api/v1/plugins/tasks", &sa_token).await;
    assert_eq!(
        cluster_state.aggregate_call_count(),
        calls_before + 1,
        "list_plugin_tasks must query aggregate_cluster_sync once per request"
    );
    assert_eq!(tasks[0]["target_desired_revision"], 5);
    assert_eq!(tasks[0]["cluster_sync"]["status"], "synced");
    assert_eq!(tasks[1]["target_desired_revision"], 4);
    assert_eq!(tasks[1]["cluster_sync"]["status"], "synced");

    let calls_before = cluster_state.aggregate_call_count();
    let single_task = get_json(&app, "/api/v1/plugins/tasks/ptask-done-5", &sa_token).await;
    assert_eq!(cluster_state.aggregate_call_count(), calls_before + 1);
    assert_eq!(single_task["target_desired_revision"], 5);
    assert_eq!(single_task["cluster_sync"]["status"], "synced");

    // 2. Syncing, PartiallyReady, and Degraded states + DeclarativeOnly management_mode.
    pm.set_management_mode(PluginManagementMode::DeclarativeOnly);
    for (status, expected_str, syncing, degraded, err) in [
        (ClusterSyncStatus::Syncing, "syncing", 1, 0, None),
        (
            ClusterSyncStatus::PartiallyReady,
            "partially_ready",
            1,
            0,
            None,
        ),
        (
            ClusterSyncStatus::Degraded,
            "degraded",
            0,
            1,
            Some("signature check failed"),
        ),
    ] {
        cluster_state.set_cluster_sync_result(Ok(ClusterSyncSummary {
            desired_revision: 5,
            active_replicas: 2,
            synced_replicas: 1,
            syncing_replicas: syncing,
            degraded_replicas: degraded,
            status,
            replicas: vec![
                make_replica("pod-a", 5, ClusterSyncPhase::Synced, None),
                make_replica(
                    "pod-b",
                    4,
                    if degraded > 0 {
                        ClusterSyncPhase::Degraded
                    } else {
                        ClusterSyncPhase::Syncing
                    },
                    err,
                ),
            ],
        }));
        let ov = get_json(&app, "/api/v1/plugins", &sa_token).await;
        assert_eq!(ov["cluster_sync"]["status"], expected_str);
        assert_eq!(ov["cluster_sync"]["management_mode"], "declarative_only");
        assert_eq!(ov["cluster_sync"]["syncing_replicas"], syncing);
        assert_eq!(ov["cluster_sync"]["degraded_replicas"], degraded);
        if let Some(expected_err) = err {
            assert_eq!(
                ov["cluster_sync"]["replicas"][1]["last_error"],
                expected_err
            );
        }
    }

    // 3. PG aggregation error degrades safely to status="unknown" instead of failing the read.
    cluster_state.set_cluster_sync_result(Err("pg connection lost".into()));
    let unknown_ov = get_json(&app, "/api/v1/plugins", &sa_token).await;
    assert_eq!(unknown_ov["cluster_sync"]["status"], "unknown");
    assert_eq!(unknown_ov["cluster_sync"]["active_replicas"], 0);
    assert_eq!(unknown_ov["cluster_sync"]["synced_replicas"], 0);
    assert_eq!(
        unknown_ov["cluster_sync"]["management_mode"],
        "declarative_only"
    );
    assert!(unknown_ov["cluster_sync"]["replicas"]
        .as_array()
        .unwrap()
        .is_empty());

    // 4. Full PG outage (both aggregate_cluster_sync AND list_tasks fail) MUST still return
    //    HTTP 200 with cluster_sync.status="unknown" and tasks=[] so UI pauses writes fail-closed.
    cluster_state.set_list_tasks_error(Some("pg pool exhausted".into()));
    let outage_ov = get_json(&app, "/api/v1/plugins", &sa_token).await;
    assert_eq!(outage_ov["cluster_sync"]["status"], "unknown");
    assert_eq!(outage_ov["cluster_sync"]["active_replicas"], 0);
    assert_eq!(
        outage_ov["cluster_sync"]["management_mode"],
        "declarative_only"
    );
    assert!(outage_ov["tasks"].as_array().unwrap().is_empty());

    let _ = std::fs::remove_dir_all(&root);
}
