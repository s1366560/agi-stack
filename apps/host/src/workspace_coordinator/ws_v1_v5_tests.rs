//! Stage 5 RFC 0002 §8 (`WS-V1`..`WS-V5`) end-to-end verification tests for
//! `PgWorkspaceCoordinator`, encrypted AES-256-GCM Vault token isolation, scoped
//! `agistack.cloud-sandbox` HTTP workspace routes, and Desktop/PC Connector isolation.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use agistack_guest_adapters::cloud_sandbox::{CloudSandboxFactory, CLOUD_SANDBOX_PLUGIN_ID};
use agistack_net_guard::{with_global_policy_async, GlobalNetworkPolicyConfig};
use agistack_runtime::{
    HostKernel, PluginFactory, PluginHttpBody, PluginHttpRequest, PrincipalContext, SandboxFsOp,
    SandboxFsRequest, ScopedSandboxPort, ScopedSecretPort,
};
use agistack_sandbox_docker::DockerHardeningPolicy;
use agistack_sandbox_provider::{
    BoundCloudSandboxHandle, CloudSandboxProvider, CubeSandboxConfig, CubeSandboxProvider,
    MarkReconcilingSpec, WorkspaceCoordinationPort, WorkspacePersistenceMode,
};
use axum::extract::{Path as AxumPath, Query, State as AxumState};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use serde_json::{json, Value};

use super::*;
use crate::adapters::{HostSandboxConfig, HostScopedSandboxAdapter, PgScopedSecretAdapter};

#[test]
fn volume_driver_validator_accepts_canonical_drivers_and_rejects_invalid_values() {
    assert_eq!(
        validate_cubesandbox_volume_driver("juicefs").unwrap(),
        "juicefs"
    );
    assert_eq!(
        validate_cubesandbox_volume_driver("s3_custom-1").unwrap(),
        "s3_custom-1"
    );
    assert!(validate_cubesandbox_volume_driver("").is_err());
    assert!(validate_cubesandbox_volume_driver("JuiceFS").is_err());
    assert!(validate_cubesandbox_volume_driver("../escape").is_err());
    assert!(validate_cubesandbox_volume_driver(&"a".repeat(65)).is_err());
}

#[derive(Default)]
struct Stage5CubeState {
    volumes: HashMap<String, Value>,
    sandboxes: HashMap<String, Value>,
    files: HashMap<String, Vec<u8>>,
    snapshots: HashMap<String, Value>,
    stuck_sandbox_ids: BTreeSet<String>,
    volume_create_calls: usize,
    sandbox_create_calls: usize,
    next_seq: u64,
}

async fn spawn_stage5_cube_server() -> (u16, Arc<Mutex<Stage5CubeState>>) {
    let state = Arc::new(Mutex::new(Stage5CubeState::default()));
    let app = Router::new()
        .route("/health", get(|| async { StatusCode::NO_CONTENT }))
        .route(
            "/volumes",
            post(
                |AxumState(st): AxumState<Arc<Mutex<Stage5CubeState>>>,
                 Json(body): Json<Value>| async move {
                    let mut g = st.lock().unwrap();
                    g.volume_create_calls += 1;
                    let name = body["name"].as_str().unwrap_or("").to_string();
                    let driver = body["driver"].as_str().unwrap_or("juicefs").to_string();
                    let vol = json!({ "volumeID": name, "name": name, "driver": driver });
                    g.volumes.insert(name, vol.clone());
                    (StatusCode::CREATED, Json(vol))
                },
            ),
        )
        .route(
            "/volumes/{id}",
            get(
                |AxumState(st): AxumState<Arc<Mutex<Stage5CubeState>>>,
                 AxumPath(id): AxumPath<String>| async move {
                    match st.lock().unwrap().volumes.get(&id).cloned() {
                        Some(v) => (StatusCode::OK, Json(v)),
                        None => (StatusCode::NOT_FOUND, Json(json!({ "message": "not found" }))),
                    }
                },
            )
            .delete(
                |AxumState(st): AxumState<Arc<Mutex<Stage5CubeState>>>,
                 AxumPath(id): AxumPath<String>| async move {
                    let mut g = st.lock().unwrap();
                    let in_use = g.sandboxes.values().any(|s| {
                        s["volumeMounts"].as_array().is_some_and(|arr| {
                            arr.iter().any(|m| {
                                m["name"].as_str() == Some(&id)
                                    || m["volumeID"].as_str() == Some(&id)
                            })
                        })
                    });
                    if in_use {
                        return (
                            StatusCode::CONFLICT,
                            Json(json!({ "code": "volume_in_use", "message": "volume in use" })),
                        );
                    }
                    if g.volumes.remove(&id).is_some() {
                        (StatusCode::NO_CONTENT, Json(json!({})))
                    } else {
                        (StatusCode::NOT_FOUND, Json(json!({ "message": "not found" })))
                    }
                },
            ),
        )
        .route(
            "/sandboxes",
            post(
                |AxumState(st): AxumState<Arc<Mutex<Stage5CubeState>>>,
                 Json(body): Json<Value>| async move {
                    let mut g = st.lock().unwrap();
                    g.sandbox_create_calls += 1;
                    g.next_seq += 1;
                    let sbx_id = format!("sbx-s5-{}", g.next_seq);
                    let token = format!("envd-secret-s5-{}", g.next_seq);
                    let sbx = json!({
                        "sandboxID": sbx_id,
                        "templateID": body["templateID"].as_str().unwrap_or("base"),
                        "state": "running",
                        "envdAccessToken": token,
                        "domain": "cube.local",
                        "workdir": "/workspace",
                        "backend": "cubestor",
                        "volumeMounts": body.get("volumeMounts").cloned().unwrap_or_else(|| json!([])),
                        "metadata": body.get("metadata").cloned().unwrap_or_else(|| json!({})),
                    });
                    g.sandboxes.insert(sbx_id, sbx.clone());
                    (StatusCode::CREATED, Json(sbx))
                },
            )
            .get(
                |AxumState(st): AxumState<Arc<Mutex<Stage5CubeState>>>| async move {
                    let list: Vec<Value> = st.lock().unwrap().sandboxes.values().cloned().collect();
                    (StatusCode::OK, Json(Value::Array(list)))
                },
            ),
        )
        .route(
            "/sandboxes/{id}",
            get(
                |AxumState(st): AxumState<Arc<Mutex<Stage5CubeState>>>,
                 AxumPath(id): AxumPath<String>| async move {
                    match st.lock().unwrap().sandboxes.get(&id).cloned() {
                        Some(v) => (StatusCode::OK, Json(v)),
                        None => (StatusCode::NOT_FOUND, Json(json!({ "message": "not found" }))),
                    }
                },
            )
            .delete(
                |AxumState(st): AxumState<Arc<Mutex<Stage5CubeState>>>,
                 AxumPath(id): AxumPath<String>| async move {
                    let mut g = st.lock().unwrap();
                    if g.stuck_sandbox_ids.contains(&id) {
                        return StatusCode::NO_CONTENT;
                    }
                    g.sandboxes.remove(&id);
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .route(
            "/sandboxes/{id}/snapshots",
            post(
                |AxumState(st): AxumState<Arc<Mutex<Stage5CubeState>>>,
                 AxumPath(id): AxumPath<String>,
                 Json(body): Json<Value>| async move {
                    let mut g = st.lock().unwrap();
                    let Some(sbx) = g.sandboxes.get(&id).cloned() else {
                        return (StatusCode::NOT_FOUND, Json(json!({ "message": "not found" })));
                    };
                    let mode = body["mode"].as_str().unwrap_or("full");
                    let has_rw = sbx["volumeMounts"].as_array().is_some_and(|arr| {
                        arr.iter().any(|m| !m["readOnly"].as_bool().unwrap_or(false))
                    });
                    if mode == "fs-only" && has_rw {
                        return (
                            StatusCode::CONFLICT,
                            Json(json!({
                                "code": "snapshot_filesystem_only_shared_volume_unsupported",
                                "message": "fs-only snapshot unsupported with writable external volume",
                            })),
                        );
                    }
                    g.next_seq += 1;
                    let snap_id = format!("snap-s5-{}", g.next_seq);
                    let snap = json!({
                        "snapshotID": snap_id,
                        "sandboxID": id,
                        "mode": mode,
                        "backend": sbx["backend"].as_str().unwrap_or("cubestor"),
                        "remoteStatus": "inprogress",
                        "volumeMounts": sbx["volumeMounts"],
                    });
                    g.snapshots.insert(snap_id, snap.clone());
                    (StatusCode::CREATED, Json(snap))
                },
            ),
        )
        .route(
            "/files",
            get(
                |AxumState(st): AxumState<Arc<Mutex<Stage5CubeState>>>,
                 headers: HeaderMap,
                 Query(q): Query<HashMap<String, String>>| async move {
                    let supplied = headers
                        .get("x-access-token")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    let g = st.lock().unwrap();
                    let ok = g
                        .sandboxes
                        .values()
                        .any(|s| s["envdAccessToken"].as_str() == Some(supplied));
                    if !ok {
                        return (StatusCode::UNAUTHORIZED, Vec::new());
                    }
                    let path = q.get("path").cloned().unwrap_or_default();
                    match g.files.get(&path) {
                        Some(b) => (StatusCode::OK, b.clone()),
                        None => (StatusCode::NOT_FOUND, Vec::new()),
                    }
                },
            )
            .post(
                |AxumState(st): AxumState<Arc<Mutex<Stage5CubeState>>>,
                 headers: HeaderMap,
                 Query(q): Query<HashMap<String, String>>,
                 body: axum::body::Bytes| async move {
                    let supplied = headers
                        .get("x-access-token")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    let mut g = st.lock().unwrap();
                    let ok = g
                        .sandboxes
                        .values()
                        .any(|s| s["envdAccessToken"].as_str() == Some(supplied));
                    if !ok {
                        return StatusCode::UNAUTHORIZED;
                    }
                    let path = q.get("path").cloned().unwrap_or_default();
                    g.files.insert(path, body.to_vec());
                    StatusCode::OK
                },
            ),
        )
        .with_state(Arc::clone(&state));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (port, state)
}

fn make_principal(tenant: &str, user: &str, role: &str) -> PrincipalContext {
    let mut permissions = BTreeSet::new();
    permissions.insert("agistack.cloud-sandbox:read".into());
    permissions.insert("agistack.cloud-sandbox:configure".into());
    PrincipalContext {
        tenant_id: tenant.into(),
        user_id: user.into(),
        email: format!("{user}@{tenant}.test"),
        role: role.into(),
        permissions,
        auth_method: "bearer".into(),
    }
}

async fn call_plugin_route(
    kernel: &HostKernel,
    method: &str,
    path: &str,
    principal: PrincipalContext,
    body: Option<Value>,
) -> (u16, Value) {
    let matched = kernel
        .routes()
        .match_route(CLOUD_SANDBOX_PLUGIN_ID, method, path)
        .unwrap_or_else(|| panic!("route {method} {path} must be registered"));
    let req = PluginHttpRequest {
        method: method.into(),
        plugin_id: CLOUD_SANDBOX_PLUGIN_ID.into(),
        relative_path: path.into(),
        full_path: format!("/api/v1/p/{CLOUD_SANDBOX_PLUGIN_ID}{path}"),
        path_params: matched.path_params,
        query: BTreeMap::new(),
        headers: BTreeMap::new(),
        body: body
            .map(|v| serde_json::to_vec(&v).unwrap())
            .unwrap_or_default(),
        principal,
        trace_id: "trace-ws-v1-v5".into(),
    };
    let resp = (matched.handler)(req).await;
    let PluginHttpBody::Bytes(raw) = resp.body else {
        panic!("expected bytes body");
    };
    (
        resp.status,
        serde_json::from_slice(&raw).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn ws_v5_desktop_host_sandbox_adapter_never_invokes_cube_volumes() {
    with_global_policy_async(GlobalNetworkPolicyConfig::unrestricted(), || async {
        let (port, cube_state) = spawn_stage5_cube_server().await;
        let cube = Arc::new(
            CubeSandboxProvider::new(CubeSandboxConfig {
                api_url: format!("http://127.0.0.1:{port}"),
                api_key: Some("cube-secret-api-key".into()),
                domain: "cube.local".into(),
                proxy_node_ip: Some("127.0.0.1".into()),
                proxy_port: port,
                proxy_scheme: Some("http".into()),
                ..Default::default()
            })
            .unwrap(),
        );
        let ws = tempfile::tempdir().unwrap();
        let desktop_kernel = HostKernel::new("desktop");
        let factory =
            CloudSandboxFactory::new("agistack/execd:latest", DockerHardeningPolicy::default())
                .with_extra_provider(cube as Arc<dyn CloudSandboxProvider>);
        desktop_kernel
            .mount_plugin(factory.build(), None, None)
            .await
            .unwrap();

        let adapter = HostScopedSandboxAdapter::with_config_and_kernel(
            HostSandboxConfig::local_default(ws.path().to_owned()),
            desktop_kernel,
        );
        let desktop_principal = make_principal("desktop", "local-user", "admin");
        assert!(!adapter.uses_remote_fs(None));
        assert!(!adapter.uses_remote_fs(Some("sess-desktop")));

        // Explicitly targeting cubesandbox on Desktop MUST be rejected instead of routing remotely.
        let targeted_err = adapter
            .exec(
                &desktop_principal,
                "agistack.tools-workspace",
                agistack_runtime::SandboxExecRequest {
                    command: "/bin/sh".into(),
                    args: vec!["-c".into(), "echo blocked".into()],
                    session_id: Some("sess-desktop".into()),
                    provider: Some("cubesandbox".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(targeted_err.to_string().contains("SANDBOX_REJECTED"));

        // Local exec routes exclusively to local OS confinement (never CubeSandbox).
        let local_exec = adapter
            .exec(
                &desktop_principal,
                "agistack.tools-workspace",
                agistack_runtime::SandboxExecRequest {
                    command: "/bin/sh".into(),
                    args: vec![
                        "-c".into(),
                        "printf 'local desktop ok' > desktop_local.txt".into(),
                    ],
                    session_id: Some("sess-desktop".into()),
                    ..Default::default()
                },
            )
            .await;
        if agistack_sandbox_local::os_confinement_available() {
            assert_eq!(local_exec.unwrap().exit_code, 0);
            assert_eq!(
                std::fs::read(ws.path().join("desktop_local.txt")).unwrap(),
                b"local desktop ok"
            );
        } else {
            assert!(local_exec
                .unwrap_err()
                .to_string()
                .contains("OS confinement is unavailable"));
        }

        // Remote cloud fs_op MUST NOT intercept Desktop even with CloudSandbox mounted in kernel.
        let remote_fs_err = adapter
            .fs_op(
                &desktop_principal,
                "agistack.tools-workspace",
                SandboxFsRequest {
                    op: SandboxFsOp::Exists,
                    path: "desktop_local.txt".into(),
                    session_id: Some("sess-desktop".into()),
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
        assert!(remote_fs_err
            .to_string()
            .contains("no active cloud sandbox provider bound"));
        let g = cube_state.lock().unwrap();
        assert_eq!(g.volume_create_calls, 0);
        assert_eq!(g.sandbox_create_calls, 0);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL pointing to PostgreSQL 16"]
async fn pg16_ws_v1_to_ws_v5_scoped_routes_encrypted_vault_and_acl_end_to_end() {
    with_global_policy_async(GlobalNetworkPolicyConfig::unrestricted(), || async {
        let url = std::env::var("TEST_DATABASE_URL")
            .expect("TEST_DATABASE_URL must point to PostgreSQL 16");
        let pg = agistack_storage_pg::PgStore::connect(&url, 8)
            .await
            .unwrap();
        pg.migrate().await.unwrap();

        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let tenant_a = format!("t-s5a-{suffix}");
        let tenant_b = format!("t-s5b-{suffix}");
        let session_id = format!("sess-s5-{suffix}");

        // Real AES-256-GCM PostgreSQL encrypted vault (`plugin_encrypted_secrets`).
        let master_key_b64 = base64::engine::general_purpose::STANDARD.encode([0x5au8; 32]);
        let cipher = crate::adapters::resolve_shared_vault_cipher(true, Some(&master_key_b64))
            .unwrap()
            .unwrap();
        let secret_port: Arc<dyn ScopedSecretPort> =
            Arc::new(PgScopedSecretAdapter::new(pg.secret_store(), cipher));

        let (port, cube_state) = spawn_stage5_cube_server().await;
        let cube = Arc::new(
            CubeSandboxProvider::new(CubeSandboxConfig {
                api_url: format!("http://127.0.0.1:{port}"),
                api_key: Some("cube-super-secret-key".into()),
                domain: "cube.local".into(),
                proxy_node_ip: Some("127.0.0.1".into()),
                proxy_port: port,
                proxy_scheme: Some("http".into()),
                ..Default::default()
            })
            .unwrap(),
        );
        let coord = Arc::new(PgWorkspaceCoordinator::new(
            pg.workspace_store(),
            Arc::clone(&secret_port),
            format!("pod-s5-{suffix}"),
            "default",
        ));

        let kernel = HostKernel::new("cloud");
        let factory =
            CloudSandboxFactory::new("agistack/execd:latest", DockerHardeningPolicy::default())
                .with_extra_provider(Arc::clone(&cube) as Arc<dyn CloudSandboxProvider>)
                .with_workspace_coordinator(
                    Arc::clone(&coord) as Arc<dyn WorkspaceCoordinationPort>
                );
        kernel
            .mount_plugin(factory.build(), None, None)
            .await
            .unwrap();

        let (_meta, handle) = kernel
            .active_sandbox_provider_handle::<BoundCloudSandboxHandle>()
            .expect("cloud-sandbox handle bound");
        handle
            .0
            .switch_provider(Arc::clone(&cube) as Arc<dyn CloudSandboxProvider>, None);
        handle
            .0
            .set_persistence_mode(WorkspacePersistenceMode::DurableVolume)
            .unwrap();

        // WS-V1 + WS-V5: auto-create durable workspace & write `/workspace/app.py`.
        let wr = handle
            .0
            .fs_op_for_session(
                &tenant_a,
                Some(&session_id),
                SandboxFsRequest {
                    op: SandboxFsOp::WriteFile,
                    path: "app.py".into(),
                    session_id: Some(session_id.clone()),
                    sandbox_id: None,
                    provider: None,
                    content_base64: Some(
                        base64::engine::general_purpose::STANDARD.encode(b"print('pg16-s5')"),
                    ),
                    recursive: false,
                    no_auto_provision: false,
                    max_bytes: None,
                },
            )
            .await
            .unwrap();
        assert!(wr.ok);

        let (ws_a, _) = coord
            .find_workspace_for_session(&tenant_a, "default", &session_id)
            .await
            .unwrap()
            .expect("PG workspace created");
        let ws_id = ws_a.workspace_id.clone();
        let sbx_id = ws_a.active_sandbox_id.clone().unwrap();
        let vol_id = ws_a.cube_volume_id.clone().unwrap();

        // Verify `envdAccessToken` is strictly AES-256-GCM ciphertext in `plugin_encrypted_secrets`!
        let plaintext_tok = coord
            .token_vault()
            .load_token(&tenant_a, &sbx_id)
            .await
            .unwrap()
            .expect("decrypted token available to coordinator");
        assert!(plaintext_tok.starts_with("envd-secret-s5-"));
        let secret_key = format_sandbox_token_secret_key(&sbx_id).unwrap();
        let full_record_key =
            format!("tenant:{tenant_a}:plugin:{CLOUD_SANDBOX_PLUGIN_ID}:{secret_key}");
        let raw_ciphertext = pg
            .secret_store()
            .get(&full_record_key)
            .await
            .unwrap()
            .expect("ciphertext row must exist in plugin_encrypted_secrets");
        assert!(!raw_ciphertext.contains(&plaintext_tok));

        let tenant_a_admin = make_principal(&tenant_a, "alice-admin", "admin");
        let tenant_a_other = make_principal(&tenant_a, "charlie-member", "member");
        let tenant_b_admin = make_principal(&tenant_b, "mallory-admin", "owner");
        let superadmin = make_principal(&tenant_a, "platform-root", "superadmin");

        // WS-V5: Scoped plugin routes enforce tenant & owner ACLs and NEVER leak tokens or API keys.
        let (code, list_a) =
            call_plugin_route(&kernel, "GET", "/workspaces", tenant_a_admin.clone(), None).await;
        assert_eq!(code, 200);
        assert_eq!(list_a["coordinated"], true);
        assert_eq!(list_a["workspaces"].as_array().unwrap().len(), 1);
        let list_json = list_a.to_string();
        assert!(!list_json.contains(&plaintext_tok));
        assert!(!list_json.contains("cube-super-secret-key"));

        let (code, list_b) =
            call_plugin_route(&kernel, "GET", "/workspaces", tenant_b_admin.clone(), None).await;
        assert_eq!(code, 200);
        assert!(list_b["workspaces"].as_array().unwrap().is_empty());
        let (code, _) = call_plugin_route(
            &kernel,
            "GET",
            &format!("/workspaces/{ws_id}"),
            tenant_b_admin.clone(),
            None,
        )
        .await;
        assert_eq!(code, 404);
        let (code, _) = call_plugin_route(
            &kernel,
            "GET",
            &format!("/workspaces/{ws_id}"),
            tenant_a_other,
            None,
        )
        .await;
        assert_eq!(code, 404);
        let (code, _) = call_plugin_route(
            &kernel,
            "DELETE",
            &format!("/workspaces/{ws_id}"),
            tenant_b_admin.clone(),
            None,
        )
        .await;
        assert_eq!(code, 404);

        // WS-V3: Separated VM snapshots (`fs-only` -> 409; `full` -> 201 `covers_external_volume=false`)
        // vs external volume versions (`git_commit` -> 201) persisted in separate PG tables!
        let (code, _) = call_plugin_route(
            &kernel,
            "POST",
            &format!("/workspaces/{ws_id}/snapshots"),
            tenant_a_admin.clone(),
            Some(json!({ "mode": "fs-only", "name": "bad-fs-only" })),
        )
        .await;
        assert_eq!(code, 409);

        let (code, snap_resp) = call_plugin_route(
            &kernel,
            "POST",
            &format!("/workspaces/{ws_id}/snapshots"),
            tenant_a_admin.clone(),
            Some(json!({ "mode": "full", "name": "vm-chk-1" })),
        )
        .await;
        assert_eq!(code, 201);
        assert_eq!(snap_resp["covers_external_volume"], false);
        assert_eq!(snap_resp["remote_status"], "inprogress");
        assert_eq!(snap_resp["cross_node_ready"], false);

        let (code, ver_resp) = call_plugin_route(
            &kernel,
            "POST",
            &format!("/workspaces/{ws_id}/versions"),
            tenant_a_admin.clone(),
            Some(json!({
                "version_kind": "git_commit",
                "ref_value": "deadbeef1234",
                "verified_durable": true,
                "summary": { "branch": "main" }
            })),
        )
        .await;
        assert_eq!(code, 201);
        assert_eq!(ver_resp["version_kind"], "git_commit");

        let (code, detail) = call_plugin_route(
            &kernel,
            "GET",
            &format!("/workspaces/{ws_id}"),
            tenant_a_admin.clone(),
            None,
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(detail["vm_snapshots"].as_array().unwrap().len(), 1);
        assert_eq!(detail["volume_versions"].as_array().unwrap().len(), 1);
        assert_eq!(detail["vm_snapshots"][0]["covers_external_volume"], false);
        assert_eq!(detail["volume_versions"][0]["ref_value"], "deadbeef1234");

        // WS-V2: Audited platform-superadmin reconciling recovery with live safety probe.
        handle.0.detach_local_leases_only().await;
        assert!(coord
            .tx_mark_reconciling(MarkReconcilingSpec {
                tenant_id: tenant_a.clone(),
                project_id: "default".into(),
                workspace_id: ws_id.clone(),
                expected_intent_id: None,
                caller_lease_owner: None,
                caller_lease_epoch: None,
            })
            .await
            .unwrap());
        let (code, _) = call_plugin_route(
            &kernel,
            "POST",
            &format!("/workspaces/{ws_id}/recover"),
            tenant_a_admin.clone(),
            Some(json!({ "reason": "not superadmin", "confirm_cube_master_checked": true })),
        )
        .await;
        assert_eq!(code, 403);
        let (code, _) = call_plugin_route(
            &kernel,
            "POST",
            &format!("/workspaces/{ws_id}/recover"),
            superadmin.clone(),
            Some(json!({ "reason": "missing confirmation", "confirm_cube_master_checked": false })),
        )
        .await;
        assert_eq!(code, 400);
        // Live remote sandbox still visible -> MUST refuse manual recovery with 409!
        let (code, _) = call_plugin_route(
            &kernel,
            "POST",
            &format!("/workspaces/{ws_id}/recover"),
            superadmin.clone(),
            Some(json!({ "reason": "checked", "confirm_cube_master_checked": true })),
        )
        .await;
        assert_eq!(code, 409);

        // Remove remote sandbox, re-run audited superadmin recovery -> 200 ready!
        cube_state.lock().unwrap().sandboxes.remove(&sbx_id);
        let (code, rec_resp) = call_plugin_route(
            &kernel,
            "POST",
            &format!("/workspaces/{ws_id}/recover"),
            superadmin,
            Some(json!({
                "reason": "verified CubeMaster has zero in-flight sandboxes",
                "confirm_cube_master_checked": true
            })),
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(rec_resp["recovered"], true);
        assert_eq!(rec_resp["lifecycle_state"], "ready");

        // WS-V1: 3-phase safe DELETE /workspaces/{id} (202 gc_pending on 409 VolumeInUse, then 200 deleted).
        let (code, _) = call_plugin_route(
            &kernel,
            "GET",
            &format!("/workspaces/{ws_id}"),
            tenant_a_admin.clone(),
            None,
        )
        .await;
        assert_eq!(code, 200);
        // Re-attach a stuck sandbox holding the volume so DELETE /volumes returns 409 VolumeInUse.
        cube_state.lock().unwrap().sandboxes.insert(
            "sbx-stuck-gc".into(),
            json!({
                "sandboxID": "sbx-stuck-gc",
                "templateID": "base",
                "state": "running",
                "volumeMounts": [{ "name": vol_id, "path": "/workspace", "readOnly": false }],
                "metadata": { "agistack_workspace_id": ws_id },
            }),
        );
        cube_state
            .lock()
            .unwrap()
            .stuck_sandbox_ids
            .insert("sbx-stuck-gc".into());

        let (code, del_pending) = call_plugin_route(
            &kernel,
            "DELETE",
            &format!("/workspaces/{ws_id}"),
            tenant_a_admin.clone(),
            None,
        )
        .await;
        assert_eq!(code, 202);
        assert_eq!(del_pending["lifecycle_state"], "deleting");
        assert_eq!(del_pending["gc_pending"], true);
        assert!(pg
            .workspace_store()
            .get_volume_gc_entry(&tenant_a, "default", &ws_id)
            .await
            .unwrap()
            .is_some());

        // Release stuck sandbox -> follow-up DELETE confirms volume removal and clears PG GC queue!
        cube_state
            .lock()
            .unwrap()
            .stuck_sandbox_ids
            .remove("sbx-stuck-gc");
        let (code, del_done) = call_plugin_route(
            &kernel,
            "DELETE",
            &format!("/workspaces/{ws_id}"),
            tenant_a_admin,
            None,
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(del_done["lifecycle_state"], "deleted");
        assert_eq!(del_done["gc_pending"], false);
        assert!(!cube_state.lock().unwrap().volumes.contains_key(&vol_id));
        assert!(pg
            .workspace_store()
            .get_volume_gc_entry(&tenant_a, "default", &ws_id)
            .await
            .unwrap()
            .is_none());
    })
    .await;
}
