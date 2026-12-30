#[path = "workspaces_test_stubs.rs"]
mod stubs;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use agistack_plugin_sdk::native::{
    PluginFactory, PluginHttpBody, PluginHttpRequest, PrincipalContext,
};
use agistack_runtime::HostKernel;
use agistack_sandbox_docker::DockerHardeningPolicy;
use agistack_sandbox_provider::{
    CloudSandboxProvider, RemotePersistenceStatus, SandboxInstance, SandboxState,
    WorkspaceCoordinationPort, WorkspaceRecord, META_CREATE_INTENT_ID, META_VOLUME_ID,
};
use serde_json::{json, Value};

use crate::{CloudSandboxFactory, CLOUD_SANDBOX_PLUGIN_ID};
use stubs::{FakeCubeProvider, FakeCubeState, MemCoordinator};

fn principal(tenant: &str, user: &str, role: &str, auth_method: &str) -> PrincipalContext {
    let mut permissions = BTreeSet::new();
    permissions.insert("agistack.cloud-sandbox:read".into());
    permissions.insert("agistack.cloud-sandbox:configure".into());
    PrincipalContext {
        tenant_id: tenant.into(),
        user_id: user.into(),
        email: format!("{user}@{tenant}.test"),
        role: role.into(),
        permissions,
        auth_method: auth_method.into(),
    }
}

async fn call_route(
    kernel: &HostKernel,
    method: &str,
    path: &str,
    p: PrincipalContext,
    body: Option<Value>,
) -> (u16, Value) {
    let matched = kernel
        .routes()
        .match_route(CLOUD_SANDBOX_PLUGIN_ID, method, path)
        .unwrap_or_else(|| panic!("route {method} {path} must exist"));
    let bytes = body
        .map(|v| serde_json::to_vec(&v).unwrap())
        .unwrap_or_default();
    let req = PluginHttpRequest {
        method: method.into(),
        plugin_id: CLOUD_SANDBOX_PLUGIN_ID.into(),
        relative_path: path.into(),
        full_path: format!("/api/v1/p/{CLOUD_SANDBOX_PLUGIN_ID}{path}"),
        path_params: matched.path_params,
        query: BTreeMap::new(),
        headers: BTreeMap::new(),
        body: bytes,
        principal: p,
        trace_id: "trace-test".into(),
    };
    let resp = (matched.handler)(req).await;
    let PluginHttpBody::Bytes(raw) = resp.body else {
        panic!("expected JSON body");
    };
    let val: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    (resp.status, val)
}

fn make_ws(id: &str, tenant: &str, owner: &str, vis: &str, state: &str) -> WorkspaceRecord {
    WorkspaceRecord {
        tenant_id: tenant.into(),
        project_id: "default".into(),
        workspace_id: id.into(),
        owner_user_id: owner.into(),
        name: format!("Workspace {id}"),
        visibility: vis.into(),
        provider_id: "cubesandbox".into(),
        persistence_mode: "durable_volume".into(),
        cube_volume_id: Some(format!("ws-000000000001-{id}")),
        volume_driver: Some("juicefs".into()),
        mount_path: "/workspace".into(),
        writeback_mode: "sync_on_close".into(),
        active_sandbox_id: Some(format!("sbx-{id}")),
        active_sandbox_state: Some("running".into()),
        active_sandbox_backend: Some("cubestor".into()),
        active_pause_snapshot_id: None,
        active_pause_remote_status: None,
        pending_create_intent_id: (state == "reconciling").then(|| "intent-pending".into()),
        pending_create_lease_epoch: (state == "reconciling").then_some(2),
        pending_create_started_at_ms: (state == "reconciling").then_some(50),
        lifecycle_state: state.into(),
        persistence_status: "durable_confirmed".into(),
        quota_max_bytes: Some(1_073_741_824),
        created_at_ms: 10,
        updated_at_ms: 20,
    }
}

#[tokio::test]
async fn uncoordinated_local_mode_returns_empty_list_and_clean_404_501() {
    let kernel = HostKernel::new("desktop");
    let factory =
        CloudSandboxFactory::new("agistack/execd:latest", DockerHardeningPolicy::default());
    kernel
        .mount_plugin(factory.build(), None, None)
        .await
        .unwrap();

    let owner = principal("default", "local-owner", "owner", "local_ipc");
    let (code, body) = call_route(&kernel, "GET", "/workspaces", owner.clone(), None).await;
    assert_eq!(code, 200);
    assert_eq!(body["coordinated"], false);
    assert_eq!(body["workspaces"], json!([]));

    let (code, _) = call_route(&kernel, "GET", "/workspaces/ws-1", owner.clone(), None).await;
    assert_eq!(code, 404);

    let (code, _) = call_route(&kernel, "DELETE", "/workspaces/ws-1", owner, None).await;
    assert_eq!(code, 501);
}

#[tokio::test]
async fn workspace_routes_enforce_acl_snapshot_separation_recover_and_3phase_delete() {
    let coord = MemCoordinator::new(vec![
        make_ws("ws-priv", "tenant-a", "alice", "private", "attached"),
        make_ws(
            "ws-shared",
            "tenant-a",
            "alice",
            "project_shared",
            "attached",
        ),
        make_ws("ws-rec", "tenant-a", "alice", "private", "reconciling"),
    ]);
    let mut orphan_meta = BTreeMap::new();
    orphan_meta.insert(META_CREATE_INTENT_ID.into(), "intent-pending".into());
    orphan_meta.insert(META_VOLUME_ID.into(), "ws-000000000001-ws-rec".into());
    let fake_cube = FakeCubeProvider::new(FakeCubeState {
        remote_sandboxes: vec![SandboxInstance {
            sandbox_id: "sbx-delayed".into(),
            provider_id: "cubesandbox".into(),
            tenant_id: "tenant-a".into(),
            session_id: "s-rec".into(),
            template_id: "base".into(),
            state: SandboxState::Unknown,
            workdir: "/workspace".into(),
            endpoint: None,
            access_token: None,
            backend: None,
            pause_snapshot_id: None,
            pause_remote_status: None,
            volume_mounts: Vec::new(),
            metadata: orphan_meta,
            created_at_ms: 1,
            last_used_at_ms: 1,
        }],
        delete_volume_in_use: true,
        snap_backend: Some("xfs".into()),
        snap_remote: RemotePersistenceStatus::LocalOnly,
    });

    let kernel = HostKernel::new("cloud");
    let factory =
        CloudSandboxFactory::new("agistack/execd:latest", DockerHardeningPolicy::default())
            .with_extra_provider(Arc::clone(&fake_cube) as Arc<dyn CloudSandboxProvider>)
            .with_workspace_coordinator(Arc::clone(&coord) as Arc<dyn WorkspaceCoordinationPort>);
    kernel
        .mount_plugin(factory.build(), None, None)
        .await
        .unwrap();

    let alice = principal("tenant-a", "alice", "member", "bearer");
    let bob_member = principal("tenant-a", "bob", "member", "bearer");
    let tenant_b_admin = principal("tenant-b", "mallory", "owner", "bearer");
    let tenant_a_admin = principal("tenant-a", "admin", "admin", "bearer");
    let superadmin = principal("tenant-a", "root", "superadmin", "bearer");

    // 1. Multi-tenant & private ACL isolation: Tenant B sees nothing; Bob sees only project_shared.
    let (code, b_list) =
        call_route(&kernel, "GET", "/workspaces", tenant_b_admin.clone(), None).await;
    assert_eq!(code, 200);
    assert_eq!(b_list["coordinated"], true);
    assert_eq!(b_list["workspaces"].as_array().unwrap().len(), 0);
    let (code, _) = call_route(
        &kernel,
        "GET",
        "/workspaces/ws-priv",
        tenant_b_admin.clone(),
        None,
    )
    .await;
    assert_eq!(code, 404);

    let (code, bob_list) =
        call_route(&kernel, "GET", "/workspaces", bob_member.clone(), None).await;
    assert_eq!(code, 200);
    let bob_ids: Vec<&str> = bob_list["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["workspace_id"].as_str().unwrap())
        .collect();
    assert_eq!(bob_ids, vec!["ws-shared"]);
    let (code, _) = call_route(
        &kernel,
        "GET",
        "/workspaces/ws-priv",
        bob_member.clone(),
        None,
    )
    .await;
    assert_eq!(code, 404);
    let (code, _) = call_route(
        &kernel,
        "DELETE",
        "/workspaces/ws-shared",
        bob_member.clone(),
        None,
    )
    .await;
    assert_eq!(code, 403);

    // 2. VM snapshots strictly separate from external volume versions: fs-only -> 409; xfs -> local_only; covers_external_volume=false.
    let (code, _) = call_route(
        &kernel,
        "POST",
        "/workspaces/ws-priv/snapshots",
        alice.clone(),
        Some(json!({ "name": "bad-fs-only", "mode": "fs-only" })),
    )
    .await;
    assert_eq!(code, 409);

    let (code, snap) = call_route(
        &kernel,
        "POST",
        "/workspaces/ws-priv/snapshots",
        alice.clone(),
        Some(json!({ "name": "vm-cp-1", "mode": "full" })),
    )
    .await;
    assert_eq!(code, 201);
    assert_eq!(snap["covers_external_volume"], false);
    assert_eq!(snap["remote_status"], "local_only");
    assert_eq!(snap["cross_node_ready"], false);

    // 3. Record external volume logical version independently.
    let (code, ver) = call_route(
        &kernel,
        "POST",
        "/workspaces/ws-priv/versions",
        alice.clone(),
        Some(json!({ "version_kind": "git_commit", "ref_value": "abc1234", "verified_durable": true })),
    ).await;
    assert_eq!(code, 201);
    assert_eq!(ver["version_kind"], "git_commit");
    assert_eq!(ver["verified_durable"], true);

    let (code, detail) =
        call_route(&kernel, "GET", "/workspaces/ws-priv", alice.clone(), None).await;
    assert_eq!(code, 200);
    assert_eq!(detail["vm_snapshots"].as_array().unwrap().len(), 1);
    assert_eq!(detail["volume_versions"].as_array().unwrap().len(), 1);
    assert_eq!(detail["vm_snapshots"][0]["covers_external_volume"], false);
    assert_eq!(detail["volume_versions"][0]["ref_value"], "abc1234");

    // 4. Reconciling recovery: tenant admin -> 403; superadmin with live remote sandbox -> 409; after clear -> 200.
    let (code, _) = call_route(
        &kernel,
        "POST",
        "/workspaces/ws-rec/recover",
        tenant_a_admin,
        Some(json!({ "reason": "trying as tenant admin", "confirm_cube_master_checked": true })),
    )
    .await;
    assert_eq!(code, 403);

    let (code, _) = call_route(
        &kernel,
        "POST",
        "/workspaces/ws-rec/recover",
        superadmin.clone(),
        Some(json!({ "reason": "checked", "confirm_cube_master_checked": true })),
    )
    .await;
    assert_eq!(code, 409);

    fake_cube.state.lock().unwrap().remote_sandboxes.clear();
    let (code, rec) = call_route(
        &kernel,
        "POST",
        "/workspaces/ws-rec/recover",
        superadmin,
        Some(json!({ "reason": "verified CubeMaster empty", "confirm_cube_master_checked": true })),
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(rec["recovered"], true);
    assert_eq!(rec["lifecycle_state"], "ready");

    // 5. 3-phase safe delete: 409 VolumeInUse -> 202 Accepted (gc_pending=true); retry after clear -> 200 OK (deleted).
    let (code, del_202) = call_route(
        &kernel,
        "DELETE",
        "/workspaces/ws-priv",
        alice.clone(),
        None,
    )
    .await;
    assert_eq!(code, 202);
    assert_eq!(del_202["lifecycle_state"], "deleting");
    assert_eq!(del_202["gc_pending"], true);

    fake_cube.state.lock().unwrap().delete_volume_in_use = false;
    let (code, del_200) = call_route(&kernel, "DELETE", "/workspaces/ws-priv", alice, None).await;
    assert_eq!(code, 200);
    assert_eq!(del_200["lifecycle_state"], "deleted");
    assert_eq!(del_200["gc_pending"], false);
}
