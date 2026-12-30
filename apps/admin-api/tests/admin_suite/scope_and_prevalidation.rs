//! Regression integration tests for Fix Round 1/5 Minor #9, #10, #12, and #13:
//! - Minor #9: Inline `cluster_binding` namespace scope check on `POST /tenants`.
//! - Minor #10: `GET /overview` reports `FreshnessState::Unknown` when operator is disabled/unreachable.
//! - Minor #12: `GET /clusters/{ns}/{name}/workspaces?tenant_id=` intersects cluster bindings.
//! - Minor #13: Pre-redemption validation avoids burning single-use confirm tokens on 400/404,
//!   and user deactivation audit summary reports accurate atomic session revocation.

use std::sync::Arc;

use agistack_admin_api::cluster_telemetry::{
    InMemoryClusterObservabilityReader, MockHostForwardClient, MockHostMetricsScraper,
};
use agistack_admin_api::cubesandbox_client::MockCubeSandboxClient;
use agistack_admin_api::operator_port::DisabledOperatorPort;
use agistack_admin_api::seed::{
    seed_dual_tenant_fixture, FIXTURE_AUDITOR_EMAIL, FIXTURE_SUPERADMIN_EMAIL,
    FIXTURE_TENANT_ALPHA, FIXTURE_TENANT_BETA,
};
use agistack_admin_api::{build_api_router, AppState};
use agistack_admin_contracts::{
    ClusterWorkspaceSummaryDto, ClusterWorkspacesOverviewDto, FreshnessState,
};
use agistack_saas_governance::now_ms;
use axum::http::{Method, StatusCode};
use serde_json::{json, Value};

use super::common::{issue_confirm, login_token, make_harness, send_json, TEST_SECRET};

#[tokio::test]
async fn minor_9_10_12_13_scope_freshness_workspace_intersection_and_confirm_prevalidation() {
    // Minor #9 & #10: watch_namespace enforced on POST /tenants inline cluster_binding AND
    // overview returns FreshnessState::Unknown when operator control is disabled.
    let disabled_op = Arc::new(DisabledOperatorPort {
        watch_namespace: Some("agistack-alpha".into()),
    });
    let mut watched_state = AppState::in_memory_with_doubles(
        TEST_SECRET.to_vec(),
        disabled_op,
        Arc::new(MockCubeSandboxClient::new()),
        Arc::new(InMemoryClusterObservabilityReader::new()),
        Arc::new(MockHostMetricsScraper::new()),
        Arc::new(MockHostForwardClient::new()),
    )
    .unwrap();
    watched_state.watch_namespace = Some("agistack-alpha".into());
    seed_dual_tenant_fixture(&watched_state).await.unwrap();
    let watched_api = build_api_router(watched_state.clone());
    let (sa_w, _, _) = login_token(&watched_api, FIXTURE_SUPERADMIN_EMAIL).await;

    let (st, _, ov) = send_json(
        &watched_api,
        Method::GET,
        "/admin/api/v1/overview",
        Some(&sa_w),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ov["freshness"], "unknown");

    let (st, _, _) = send_json(
        &watched_api,
        Method::POST,
        "/admin/api/v1/tenants",
        Some(&sa_w),
        Some(json!({
            "id": "tenant-out-of-scope",
            "name": "Out Of Scope",
            "cluster_binding": {
                "cluster_namespace": "agistack-beta",
                "cluster_name": "cluster-beta",
                "isolation_mode": "shared"
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert!(watched_state
        .auth_store
        .get_tenant("tenant-out-of-scope")
        .await
        .unwrap()
        .is_none());

    // Minor #12: ?tenant_id= intersected with cluster bindings so cross-cluster tenant query returns 0.
    let h = make_harness(None).await;
    let now = now_ms();
    h.obs_reader.set_workspaces_overview(
        "agistack-alpha",
        "cluster-alpha",
        ClusterWorkspacesOverviewDto {
            cluster_namespace: "agistack-alpha".into(),
            cluster_name: "cluster-alpha".into(),
            project_id: "default".into(),
            freshness: FreshnessState::Fresh,
            total_workspaces: 2,
            reconciling_count: 0,
            pending_gc_count: 0,
            workspaces: vec![
                ClusterWorkspaceSummaryDto {
                    tenant_id: FIXTURE_TENANT_ALPHA.into(),
                    project_id: "default".into(),
                    workspace_id: "ws-alpha".into(),
                    owner_user_id: "u1".into(),
                    name: "Alpha".into(),
                    visibility: "private".into(),
                    provider_id: "cubesandbox".into(),
                    persistence_mode: "durable_volume".into(),
                    cube_volume_id: None,
                    volume_driver: None,
                    lifecycle_state: "running".into(),
                    persistence_status: "synced".into(),
                    active_sandbox_id: None,
                    active_sandbox_state: None,
                    lease_owner: None,
                    lease_epoch: 1,
                    lease_expires_at_ms: None,
                    dirty_exec_in_flight: false,
                    updated_at_ms: now,
                },
                ClusterWorkspaceSummaryDto {
                    tenant_id: FIXTURE_TENANT_BETA.into(),
                    project_id: "default".into(),
                    workspace_id: "ws-beta".into(),
                    owner_user_id: "u2".into(),
                    name: "Beta".into(),
                    visibility: "private".into(),
                    provider_id: "cubesandbox".into(),
                    persistence_mode: "durable_volume".into(),
                    cube_volume_id: None,
                    volume_driver: None,
                    lifecycle_state: "running".into(),
                    persistence_status: "synced".into(),
                    active_sandbox_id: None,
                    active_sandbox_state: None,
                    lease_owner: None,
                    lease_epoch: 1,
                    lease_expires_at_ms: None,
                    dirty_exec_in_flight: false,
                    updated_at_ms: now,
                },
            ],
            volume_gc_queue: vec![],
            observed_at_ms: now,
            error_detail: None,
        },
    );
    let (sa_tok, _, _) = login_token(&h.api, FIXTURE_SUPERADMIN_EMAIL).await;

    let (st, _, ws_cross) = send_json(
        &h.api,
        Method::GET,
        &format!(
            "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/workspaces?tenant_id={FIXTURE_TENANT_BETA}"
        ),
        Some(&sa_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        ws_cross["total_workspaces"], 0,
        "cluster-alpha must not return tenant-beta workspaces even when ?tenant_id=tenant-beta"
    );

    let (st, _, ws_ok) = send_json(
        &h.api,
        Method::GET,
        &format!(
            "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/workspaces?tenant_id={FIXTURE_TENANT_ALPHA}"
        ),
        Some(&sa_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ws_ok["total_workspaces"], 1);

    // Minor #13a: invalid restore CR name returns 400 WITHOUT burning single-use confirm token.
    let restore_payload = json!({
        "backup_ref": "backup-20261230",
        "restore_s3_artifacts": true,
        "suspend_cluster_during_restore": true,
        "run_post_restore_migration": true
    });
    let ch = issue_confirm(
        &h.api,
        &sa_tok,
        "cluster.restore",
        "agistack-alpha/cluster-alpha",
        restore_payload,
    )
    .await;
    let (st, _, _) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/restores",
        Some(&sa_tok),
        Some(json!({
            "name": "INVALID_UPPER",
            "backup_ref": "backup-20261230",
            "restore_s3_artifacts": true,
            "suspend_cluster_during_restore": true,
            "run_post_restore_migration": true,
            "confirm": {
                "confirm_token": ch.confirm_token,
                "confirm_phrase": ch.required_phrase,
                "idempotency_key": "idem-restore-retry-1"
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Same confirm token must STILL succeed with a valid restore name.
    let (st, _, ok_restore) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/restores",
        Some(&sa_tok),
        Some(json!({
            "name": "restore-valid-1",
            "backup_ref": "backup-20261230",
            "restore_s3_artifacts": true,
            "suspend_cluster_during_restore": true,
            "run_post_restore_migration": true,
            "confirm": {
                "confirm_token": ch.confirm_token,
                "confirm_phrase": ch.required_phrase,
                "idempotency_key": "idem-restore-retry-1"
            }
        })),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::OK,
        "confirm token was burned early: {ok_restore}"
    );

    // Minor #13b: missing provider on sandbox.terminate returns 404 WITHOUT burning confirm token.
    let term_ch = issue_confirm(
        &h.api,
        &sa_tok,
        "sandbox.terminate",
        "prov-late/sb-1",
        json!({ "provider_id": "prov-late", "sandbox_id": "sb-1" }),
    )
    .await;
    let term_body = json!({
        "confirm_token": term_ch.confirm_token,
        "confirm_phrase": term_ch.required_phrase,
        "idempotency_key": "idem-term-late"
    });
    let (st, _, _) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/sandboxes/prov-late/sb-1/terminate",
        Some(&sa_tok),
        Some(term_body.clone()),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Register provider and retry with the SAME confirm token -> succeeds.
    let (st, _, _) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/providers",
        Some(&sa_tok),
        Some(json!({
            "provider_id": "prov-late",
            "kind": "cube_sandbox",
            "display_name": "Late Provider",
            "endpoint_url": "https://cube-late.internal",
            "domain": "cube-late.internal"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _, ok_term) = send_json(
        &h.api,
        Method::POST,
        "/admin/api/v1/sandboxes/prov-late/sb-1/terminate",
        Some(&sa_tok),
        Some(term_body),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::OK,
        "confirm token was burned on 404: {ok_term}"
    );

    // Minor #13c: deactivating a user with an active session records accurate audit summary.
    let (_, _, aud_uid) = login_token(&h.api, FIXTURE_AUDITOR_EMAIL).await;
    let (st, _, _) = send_json(
        &h.api,
        Method::PATCH,
        &format!("/admin/api/v1/users/{aud_uid}"),
        Some(&sa_tok),
        Some(json!({ "is_active": false })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _, audit_page) = send_json(
        &h.api,
        Method::GET,
        "/admin/api/v1/audit?action=admin.users.update&limit=5",
        Some(&sa_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let entry: &Value = audit_page["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["resource_id"] == aud_uid)
        .expect("audit entry for user deactivation");
    assert_eq!(entry["summary"]["sessions_revoked_atomically"], true);
    assert!(
        entry["summary"]["revoked_sessions"].as_u64().unwrap_or(0) >= 1,
        "expected >= 1 revoked sessions, got {}",
        entry["summary"]
    );
}
