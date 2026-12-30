//! Router integration tests for Decision D-1 CubeSandbox compute rejection,
//! Decision D-2 RFC 0001/0002 read aggregation & PlatformSuperadmin-only Host forwarding,
//! and external provider template sync, sandbox reconciliation, terminate, & HMAC webhooks.

use agistack_admin_api::cluster_telemetry::HostMetricsSnapshot;
use agistack_admin_api::cubesandbox_client::{RemoteSandboxInfo, RemoteTemplateInfo};
use agistack_admin_api::seed::{
    FIXTURE_AUDITOR_EMAIL, FIXTURE_OPERATOR_EMAIL, FIXTURE_SUPERADMIN_EMAIL, FIXTURE_TENANT_ALPHA,
    FIXTURE_TENANT_BETA,
};
use agistack_admin_contracts::{
    ClusterPluginPackageSummaryDto, ClusterPluginReplicaSummaryDto, ClusterPluginSyncOverviewDto,
    ClusterWorkspaceSummaryDto, ClusterWorkspacesOverviewDto, FreshnessState,
    SandboxAttributionStatus,
};
use agistack_saas_governance::{now_ms, UpsertSandboxInstanceInput};
use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;
use tower::ServiceExt;

use super::common::{issue_confirm, login_token, make_harness, send_json};

#[tokio::test]
async fn decision_d1_rejects_operator_managed_compute_before_touching_k8s() {
    let h = make_harness(None).await;
    let (sa_tok, _, _) = login_token(&h.api, FIXTURE_SUPERADMIN_EMAIL).await;

    let (st, _, body) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/cubesandbox-deployments",
        Some(&sa_tok),
        Some(json!({
            "namespace": "agistack-alpha",
            "name": "cube-bad",
            "mode": "operator_managed",
            "domain": "cube.internal",
            "api_replicas": 2,
            "compute_enabled": true,
            "idempotency_key": "cs-bad-1"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "got {body}");
    assert_eq!(h.fake_op.mutation_calls(), 0, "must reject D-1 before K8s");

    let (st, _, body) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/cubesandbox-deployments",
        Some(&sa_tok),
        Some(json!({
            "namespace": "agistack-alpha",
            "name": "cube-missing-imgs",
            "mode": "operator_managed",
            "domain": "cube.internal",
            "api_replicas": 2,
            "compute_enabled": false,
            "idempotency_key": "cs-missing-imgs"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "got {body}");
    assert_eq!(
        h.fake_op.mutation_calls(),
        0,
        "must reject missing control_plane_images before K8s"
    );

    let (st, _, body) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/cubesandbox-deployments",
        Some(&sa_tok),
        Some(json!({
            "namespace": "agistack-alpha",
            "name": "cube-ctrl",
            "mode": "operator_managed",
            "domain": "cube.internal",
            "api_replicas": 2,
            "compute_enabled": false,
            "control_plane_images": {
                "api": "ghcr.io/agistack/cube-api:0.2.0",
                "master": "ghcr.io/agistack/cube-master:0.2.0",
                "proxy": "ghcr.io/agistack/cube-proxy:0.2.0"
            },
            "idempotency_key": "cs-ok-1"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "got {body}");
    assert_eq!(h.fake_op.mutation_calls(), 1);

    let (st, _, body) = send_json(
        &h.api,
        Method::PATCH,
        "/admin/api/v1/cubesandbox-deployments/agistack-alpha/cube-ctrl",
        Some(&sa_tok),
        Some(json!({
            "compute_enabled": true,
            "idempotency_key": "cs-patch-bad"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "got {body}");
    assert_eq!(
        h.fake_op.mutation_calls(),
        1,
        "must reject D-1 PATCH before touching K8s"
    );

    let challenge = issue_confirm(
        &h.api,
        &sa_tok,
        "cubesandbox.delete",
        "agistack-alpha/cube-ctrl",
        json!({ "namespace": "agistack-alpha", "name": "cube-ctrl" }),
    )
    .await;
    let (st, _, body) = send_json(
        &h.api,
        Method::DELETE,
        "/admin/api/v1/cubesandbox-deployments/agistack-alpha/cube-ctrl",
        Some(&sa_tok),
        Some(json!({
            "confirm_token": challenge.confirm_token,
            "confirm_phrase": challenge.required_phrase,
            "idempotency_key": "cs-del-1"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "got {body}");
    assert_eq!(h.fake_op.mutation_calls(), 2);
}

#[tokio::test]
async fn decision_d2_observability_and_superadmin_only_host_forwarding() {
    let h = make_harness(None).await;
    let now = now_ms();

    h.metrics_scraper.set_snapshot(
        "agistack-alpha",
        "cluster-alpha",
        HostMetricsSnapshot {
            freshness: FreshnessState::Fresh,
            active_ws_connections: Some(14),
            active_sse_connections: Some(3),
            active_plugins: Some(7),
            error: None,
        },
    );
    h.obs_reader.set_plugin_overview(
        "agistack-alpha",
        "cluster-alpha",
        ClusterPluginSyncOverviewDto {
            cluster_namespace: "agistack-alpha".into(),
            cluster_name: "cluster-alpha".into(),
            project_id: "default".into(),
            profile_name: "cloud".into(),
            freshness: FreshnessState::Fresh,
            sync_status: "synced".into(),
            bootstrap_status: "completed".into(),
            desired_revision: 5,
            active_replicas: 2,
            synced_replicas: 2,
            syncing_replicas: 0,
            degraded_replicas: 0,
            packages: vec![ClusterPluginPackageSummaryDto {
                plugin_id: "agistack.cloud-sandbox".into(),
                installation_id: "inst-1".into(),
                current_version: "0.2.0".into(),
                previous_version: None,
                source: "market".into(),
                enabled: true,
                parallel_revision: 1,
                updated_at_ms: now,
            }],
            replicas: vec![ClusterPluginReplicaSummaryDto {
                replica_id: "pod-0".into(),
                host_version: "0.2.0".into(),
                applied_revision: 5,
                sync_phase: "synced".into(),
                last_error: None,
                last_sync_ms: now,
                heartbeat_at_ms: now,
            }],
            tasks: vec![],
            artifact_pins: vec![],
            observed_at_ms: now,
            error_detail: None,
        },
    );
    h.obs_reader.set_workspaces_overview(
        "agistack-alpha",
        "cluster-alpha",
        ClusterWorkspacesOverviewDto {
            cluster_namespace: "agistack-alpha".into(),
            cluster_name: "cluster-alpha".into(),
            project_id: "default".into(),
            freshness: FreshnessState::Fresh,
            total_workspaces: 1,
            reconciling_count: 1,
            pending_gc_count: 0,
            workspaces: vec![ClusterWorkspaceSummaryDto {
                tenant_id: FIXTURE_TENANT_ALPHA.into(),
                project_id: "default".into(),
                workspace_id: "ws-rec-1".into(),
                owner_user_id: "u1".into(),
                name: "Alpha WS".into(),
                visibility: "private".into(),
                provider_id: "cubesandbox".into(),
                persistence_mode: "durable_volume".into(),
                cube_volume_id: Some("ws-vol-1".into()),
                volume_driver: Some("juicefs".into()),
                lifecycle_state: "reconciling".into(),
                persistence_status: "interrupted".into(),
                active_sandbox_id: None,
                active_sandbox_state: None,
                lease_owner: None,
                lease_epoch: 2,
                lease_expires_at_ms: None,
                dirty_exec_in_flight: false,
                updated_at_ms: now,
            }],
            volume_gc_queue: vec![],
            observed_at_ms: now,
            error_detail: None,
        },
    );

    let (sa_tok, _, _) = login_token(&h.api, FIXTURE_SUPERADMIN_EMAIL).await;
    let (op_tok, _, _) = login_token(&h.api, FIXTURE_OPERATOR_EMAIL).await;
    let (aud_tok, _, _) = login_token(&h.api, FIXTURE_AUDITOR_EMAIL).await;

    let (st, _, detail_a) = send_json(
        &h.api,
        Method::GET,
        "/admin/api/v1/clusters/agistack-alpha/cluster-alpha",
        Some(&sa_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(detail_a["host_metrics_freshness"], "fresh");
    assert_eq!(detail_a["active_ws_connections"], 14);
    assert_eq!(detail_a["active_plugins"], 7);

    let (st, _, detail_b) = send_json(
        &h.api,
        Method::GET,
        "/admin/api/v1/clusters/agistack-beta/cluster-beta",
        Some(&sa_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(detail_b["host_metrics_freshness"], "unknown");

    let (st, _, plugins) = send_json(
        &h.api,
        Method::GET,
        "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/plugins",
        Some(&op_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(plugins["desired_revision"], 5);

    let (st, _, ws) = send_json(
        &h.api,
        Method::GET,
        "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/workspaces",
        Some(&aud_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ws["reconciling_count"], 1);
    let serialized = ws.to_string();
    assert!(!serialized.contains("envdAccessToken"));
    assert!(!serialized.contains("CUBE_API_KEY"));

    for forbidden_tok in [&op_tok, &aud_tok] {
        let (st, _, _) = send_json(
            &h.api,
            Method::POST,
            "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/plugins/forward",
            Some(forbidden_tok),
            Some(json!({
                "method": "POST",
                "path": "/api/v1/plugins/agistack.cloud-sandbox/toggle",
                "body": { "enabled": true }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        let (st, _, _) = send_json(
            &h.api,
            Method::POST,
            "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/workspaces/ws-rec-1/recover",
            Some(forbidden_tok),
            Some(json!({
                "tenant_id": FIXTURE_TENANT_ALPHA,
                "reason": "verified",
                "confirm_cube_master_checked": true
            })),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
    }
    assert!(h.forward_client.recorded_calls().is_empty());

    let (st, _, body) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/plugins/forward",
        Some(&sa_tok),
        Some(json!({
            "method": "POST",
            "path": "/api/v1/plugins/agistack.cloud-sandbox/toggle",
            "body": { "enabled": true }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "got {body}");

    let (st, _, body) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/workspaces/ws-rec-1/recover",
        Some(&sa_tok),
        Some(json!({
            "tenant_id": FIXTURE_TENANT_ALPHA,
            "reason": "verified cubemaster empty",
            "confirm_cube_master_checked": true
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "got {body}");

    let calls = h.forward_client.recorded_calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].bearer_token, sa_tok);
    assert_eq!(calls[1].bearer_token, sa_tok);
    assert_eq!(
        calls[1].path,
        "/api/v1/p/agistack.cloud-sandbox/workspaces/ws-rec-1/recover"
    );

    let (st, _, _) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/plugins/forward",
        Some(&sa_tok),
        Some(json!({
            "method": "DELETE",
            "path": "/api/v1/tenants/tenant-alpha"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn external_providers_reconcile_terminate_and_hmac_webhook_idempotency() {
    let wh_secret = "webhook-hmac-secret-test-value-32b";
    let h = make_harness(Some(wh_secret)).await;
    let (sa_tok, _, _) = login_token(&h.api, FIXTURE_SUPERADMIN_EMAIL).await;
    let (op_tok, _, _) = login_token(&h.api, FIXTURE_OPERATOR_EMAIL).await;

    let (st, _, prov) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/providers",
        Some(&sa_tok),
        Some(json!({
            "provider_id": "cube-prod",
            "kind": "cube_sandbox",
            "display_name": "CubeSandbox Prod",
            "endpoint_url": "https://cube-api.internal",
            "domain": "cube.internal",
            "api_key": "super-secret-cube-api-key-123"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "got {prov}");
    assert_eq!(prov["has_credentials"], true);
    assert!(!prov.to_string().contains("super-secret-cube-api-key-123"));

    h.mock_cube.set_templates(
        "cube-prod",
        vec![RemoteTemplateInfo {
            template_id: "tpl-python".into(),
            alias: Some("python-3.12".into()),
            status: "ready".into(),
            vcpu_millis: Some(2000),
            memory_mb: Some(2048),
            disk_mb: Some(10240),
        }],
    );
    let (st, _, tpls) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/providers/cube-prod/sync-templates",
        Some(&op_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(tpls.as_array().unwrap().len(), 1);

    let _ = h
        .state
        .external_store
        .upsert_instance(UpsertSandboxInstanceInput {
            provider_id: "cube-prod".into(),
            external_sandbox_id: "sb-attr".into(),
            tenant_id: Some(FIXTURE_TENANT_ALPHA.into()),
            user_id: Some("u1".into()),
            session_id: None,
            template_id: "tpl-python".into(),
            state: "running".into(),
            attribution: SandboxAttributionStatus::Attributed,
            vcpu_millis: Some(2000),
            memory_mb: Some(2048),
            encrypted_envd_token: None,
            expires_at_ms: None,
        })
        .await
        .unwrap();
    let _ = h
        .state
        .external_store
        .upsert_instance(UpsertSandboxInstanceInput {
            provider_id: "cube-prod".into(),
            external_sandbox_id: "sb-gone".into(),
            tenant_id: Some(FIXTURE_TENANT_BETA.into()),
            user_id: Some("u2".into()),
            session_id: None,
            template_id: "tpl-python".into(),
            state: "running".into(),
            attribution: SandboxAttributionStatus::Attributed,
            vcpu_millis: Some(2000),
            memory_mb: Some(2048),
            encrypted_envd_token: None,
            expires_at_ms: None,
        })
        .await
        .unwrap();
    h.mock_cube.set_sandboxes(
        "cube-prod",
        vec![
            RemoteSandboxInfo {
                external_sandbox_id: "sb-attr".into(),
                template_id: "tpl-python".into(),
                state: "running".into(),
                vcpu_millis: Some(2000),
                memory_mb: Some(2048),
                expires_at_ms: None,
            },
            RemoteSandboxInfo {
                external_sandbox_id: "sb-orphan".into(),
                template_id: "tpl-python".into(),
                state: "running".into(),
                vcpu_millis: Some(1000),
                memory_mb: Some(1024),
                expires_at_ms: None,
            },
        ],
    );

    let (st, _, rec) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/providers/cube-prod/reconcile",
        Some(&op_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "got {rec}");
    assert_eq!(rec["remote_count"], 2);
    assert_eq!(rec["attributed_count"], 1);
    assert_eq!(rec["orphan_count"], 1);
    assert_eq!(rec["drift_marked_count"], 1);

    let ch = issue_confirm(
        &h.api,
        &op_tok,
        "sandbox.terminate",
        "cube-prod/sb-orphan",
        json!({ "provider_id": "cube-prod", "sandbox_id": "sb-orphan" }),
    )
    .await;
    let term_body = json!({
        "confirm_token": ch.confirm_token,
        "confirm_phrase": ch.required_phrase,
        "idempotency_key": "idem-term-1"
    });
    let (st, _, _) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/sandboxes/cube-prod/sb-orphan/terminate",
        Some(&op_tok),
        Some(term_body.clone()),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        h.mock_cube.terminated_calls(),
        vec![("cube-prod".into(), "sb-orphan".into())]
    );
    let (st, _, _) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/sandboxes/cube-prod/sb-orphan/terminate",
        Some(&op_tok),
        Some(term_body),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);

    let wh_body = json!({
        "delivery_id": "deliv-100",
        "provider_id": "cube-prod",
        "event_type": "sandbox.terminated",
        "external_resource_id": "sb-attr",
        "tenant_id": FIXTURE_TENANT_ALPHA
    })
    .to_string();

    let req_unsigned = Request::builder()
        .method(Method::POST)
        .uri("/admin/api/v1/webhooks/cubesandbox")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(wh_body.clone()))
        .unwrap();
    let resp_unsigned = h.api.clone().oneshot(req_unsigned).await.unwrap();
    assert_eq!(resp_unsigned.status(), StatusCode::UNAUTHORIZED);

    let mut mac = Hmac::<Sha256>::new_from_slice(wh_secret.as_bytes()).unwrap();
    mac.update(wh_body.as_bytes());
    let sig_hex: String = mac
        .finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    for expected_dup in [false, true] {
        let req_signed = Request::builder()
            .method(Method::POST)
            .uri("/admin/api/v1/webhooks/cubesandbox")
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-cubesandbox-signature", format!("sha256={sig_hex}"))
            .body(Body::from(wh_body.clone()))
            .unwrap();
        let resp = h.api.clone().oneshot(req_signed).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let val: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(val["duplicate"], expected_dup);
    }
}
