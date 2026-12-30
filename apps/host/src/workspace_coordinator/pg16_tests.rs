use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agistack_runtime::{SandboxFsRequest, ScopedSecretPort};
use agistack_sandbox_provider::workspace_store_port::WorkspaceCoordinationPort;
use agistack_sandbox_provider::{
    CubeSandboxConfig, CubeSandboxProvider, SandboxProviderRegistry, SessionSandboxConfig,
    SessionSandboxManager, WorkspacePersistenceMode,
};
use axum::extract::{Path as AxumPath, Query, State as AxumState};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

use super::*;
use crate::adapters::PgScopedSecretAdapter;

#[derive(Default)]
struct LoopbackCubeState {
    volumes: HashMap<String, Value>,
    sandboxes: HashMap<String, Value>,
    files: HashMap<String, Vec<u8>>,
    next_sbx_seq: u64,
    fail_next_create_ambiguous: bool,
    pending_delayed_sandbox: Option<Value>,
}

async fn start_loopback_cube_server() -> (u16, Arc<Mutex<LoopbackCubeState>>) {
    let state = Arc::new(Mutex::new(LoopbackCubeState::default()));
    let app = Router::new()
        .route("/health", get(|| async { StatusCode::OK }))
        .route(
            "/volumes",
            post(
                |AxumState(st): AxumState<Arc<Mutex<LoopbackCubeState>>>,
                 Json(body): Json<Value>| async move {
                    let name = body["name"].as_str().unwrap_or("").to_string();
                    let driver = body["driver"].as_str().unwrap_or("juicefs").to_string();
                    let vol = json!({ "volumeID": name, "name": name, "driver": driver });
                    st.lock().unwrap().volumes.insert(name, vol.clone());
                    (StatusCode::CREATED, Json(vol))
                },
            ),
        )
        .route(
            "/volumes/{id}",
            get(
                |AxumState(st): AxumState<Arc<Mutex<LoopbackCubeState>>>,
                 AxumPath(id): AxumPath<String>| async move {
                    match st.lock().unwrap().volumes.get(&id).cloned() {
                        Some(v) => (StatusCode::OK, Json(v)),
                        None => (StatusCode::NOT_FOUND, Json(json!({ "message": "not found" }))),
                    }
                },
            )
            .delete(
                |AxumState(st): AxumState<Arc<Mutex<LoopbackCubeState>>>,
                 AxumPath(id): AxumPath<String>| async move {
                    let mut g = st.lock().unwrap();
                    let in_use = g.sandboxes.values().any(|s| {
                        s["volumeMounts"].as_array().is_some_and(|arr| {
                            arr.iter().any(|m| m["volumeID"].as_str() == Some(&id))
                        })
                    });
                    if in_use {
                        return (
                            StatusCode::CONFLICT,
                            Json(json!({ "message": "volume in use" })),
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
                |AxumState(st): AxumState<Arc<Mutex<LoopbackCubeState>>>,
                 Json(body): Json<Value>| async move {
                    let mut g = st.lock().unwrap();
                    g.next_sbx_seq += 1;
                    let sbx_id = format!("sbx-cube-{}", g.next_sbx_seq);
                    let token = format!("envd-tok-secret-{}", g.next_sbx_seq);
                    let sbx = json!({
                        "sandboxID": sbx_id,
                        "templateID": body["templateID"].as_str().unwrap_or("base"),
                        "state": "running",
                        "envdAccessToken": token,
                        "workdir": "/workspace",
                        "backend": "jfs",
                        "volumeMounts": body.get("volumeMounts").cloned().unwrap_or_else(|| json!([])),
                        "metadata": body.get("metadata").cloned().unwrap_or_else(|| json!({})),
                    });
                    if g.fail_next_create_ambiguous {
                        g.fail_next_create_ambiguous = false;
                        g.pending_delayed_sandbox = Some(sbx);
                        return (
                            StatusCode::GATEWAY_TIMEOUT,
                            Json(json!({ "message": "upstream create timed out" })),
                        );
                    }
                    g.sandboxes.insert(sbx_id, sbx.clone());
                    (StatusCode::CREATED, Json(sbx))
                },
            )
            .get(
                |AxumState(st): AxumState<Arc<Mutex<LoopbackCubeState>>>| async move {
                    let list: Vec<Value> = st.lock().unwrap().sandboxes.values().cloned().collect();
                    (StatusCode::OK, Json(Value::Array(list)))
                },
            ),
        )
        .route(
            "/sandboxes/{id}",
            get(
                |AxumState(st): AxumState<Arc<Mutex<LoopbackCubeState>>>,
                 AxumPath(id): AxumPath<String>| async move {
                    match st.lock().unwrap().sandboxes.get(&id).cloned() {
                        Some(v) => (StatusCode::OK, Json(v)),
                        None => (StatusCode::NOT_FOUND, Json(json!({ "message": "not found" }))),
                    }
                },
            )
            .delete(
                |AxumState(st): AxumState<Arc<Mutex<LoopbackCubeState>>>,
                 AxumPath(id): AxumPath<String>| async move {
                    st.lock().unwrap().sandboxes.remove(&id);
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .route(
            "/files",
            get(
                |AxumState(st): AxumState<Arc<Mutex<LoopbackCubeState>>>,
                 headers: HeaderMap,
                 Query(q): Query<HashMap<String, String>>| async move {
                    let supplied = headers
                        .get("x-access-token")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    let g = st.lock().unwrap();
                    let token_valid = g
                        .sandboxes
                        .values()
                        .any(|s| s["envdAccessToken"].as_str() == Some(supplied));
                    if !token_valid {
                        return (StatusCode::UNAUTHORIZED, Vec::new());
                    }
                    let path = q.get("path").cloned().unwrap_or_default();
                    match g.files.get(&path) {
                        Some(bytes) => (StatusCode::OK, bytes.clone()),
                        None => (StatusCode::NOT_FOUND, Vec::new()),
                    }
                },
            )
            .post(
                |AxumState(st): AxumState<Arc<Mutex<LoopbackCubeState>>>,
                 headers: HeaderMap,
                 Query(q): Query<HashMap<String, String>>,
                 body: axum::body::Bytes| async move {
                    let supplied = headers
                        .get("x-access-token")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    let mut g = st.lock().unwrap();
                    let token_valid = g
                        .sandboxes
                        .values()
                        .any(|s| s["envdAccessToken"].as_str() == Some(supplied));
                    if !token_valid {
                        return StatusCode::UNAUTHORIZED;
                    }
                    let path = q.get("path").cloned().unwrap_or_default();
                    // Extract file bytes from multipart payload if present, or store raw body.
                    let payload = if let Some(pos) = body.windows(4).position(|w| w == b"\r\n\r\n") {
                        let rest = &body[pos + 4..];
                        let end = rest
                            .windows(4)
                            .position(|w| w == b"\r\n--")
                            .unwrap_or(rest.len());
                        rest[..end].to_vec()
                    } else {
                        body.to_vec()
                    };
                    g.files.insert(path, payload);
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

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL pointing to PostgreSQL 16"]
async fn pg16_dual_pod_warm_reconnect_shutdown_reconciling_and_volume_gc_end_to_end() {
    let url =
        std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL must point to PostgreSQL 16");
    let pg = agistack_storage_pg::PgStore::connect(&url, 8)
        .await
        .unwrap();
    pg.migrate().await.unwrap();

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let tenant = format!("t-dual-{suffix}");
    let project = format!("p-dual-{suffix}");
    let session_id = format!("sess-{suffix}");

    // Shared encrypted PostgreSQL Vault (`plugin_encrypted_secrets` AES-256-GCM).
    let master_key_b64 =
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [0x42u8; 32]);
    let cipher = crate::adapters::resolve_shared_vault_cipher(true, Some(&master_key_b64))
        .unwrap()
        .unwrap();
    let secret_port: Arc<dyn ScopedSecretPort> =
        Arc::new(PgScopedSecretAdapter::new(pg.secret_store(), cipher));

    let (port, cube_state) = start_loopback_cube_server().await;
    let make_pod = |pod_name: &str| {
        let provider = Arc::new(
            CubeSandboxProvider::new(CubeSandboxConfig {
                api_url: format!("http://127.0.0.1:{port}"),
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
            pod_name,
            &project,
        ));
        let reg = SandboxProviderRegistry::new();
        let mgr = SessionSandboxManager::new(
            reg,
            provider.clone(),
            SessionSandboxConfig {
                fallback_enabled: false,
                ..Default::default()
            },
        );
        mgr.set_workspace_coordinator(Some(coord.clone()));
        mgr.set_persistence_mode(WorkspacePersistenceMode::DurableVolume)
            .unwrap();
        (mgr, provider, coord)
    };

    // 1. Pod A auto-creates JuiceFS volume `ws-<hash12>-<uuid32>`, attaches sandbox via TX-Intent/Commit,
    //    stores `envdAccessToken` encrypted in PG Vault, and writes a file in `/workspace`.
    let (pod_a, _prov_a, coord_a) = make_pod("pod-a");
    let write_res = pod_a
        .fs_op_for_session(
            &tenant,
            Some(&session_id),
            SandboxFsRequest {
                op: agistack_runtime::SandboxFsOp::WriteFile,
                path: "hello.txt".into(),
                session_id: Some(session_id.clone()),
                sandbox_id: None,
                provider: None,
                content_base64: Some(base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    b"hello from pod-a",
                )),
                recursive: false,
            },
        )
        .await
        .unwrap();
    assert!(write_res.ok);

    let (ws_after_a, _) = coord_a
        .find_workspace_for_session(&tenant, &project, &session_id)
        .await
        .unwrap()
        .expect("workspace auto-created and bound");
    let vol_id = ws_after_a.cube_volume_id.clone().unwrap();
    assert!(vol_id.starts_with("ws-"));
    let sbx_id = ws_after_a.active_sandbox_id.clone().unwrap();
    assert_eq!(ws_after_a.lifecycle_state, "attached");
    // Verify `envdAccessToken` exists in encrypted PG secret vault and NOT in `agent_workspaces`.
    let tok = coord_a
        .token_vault()
        .load_token(&tenant, &sbx_id)
        .await
        .unwrap()
        .expect("envdAccessToken persisted encrypted in PG Vault");
    assert!(tok.starts_with("envd-tok-secret-"));

    // 2. While Pod A holds the single-writer lease, Pod B MUST receive `409 WORKSPACE_LEASE_HELD`.
    let (pod_b, prov_b, coord_b) = make_pod("pod-b");
    let held_err = pod_b
        .fs_op_for_session(
            &tenant,
            Some(&session_id),
            SandboxFsRequest {
                op: agistack_runtime::SandboxFsOp::ReadFile,
                path: "hello.txt".into(),
                session_id: Some(session_id.clone()),
                sandbox_id: None,
                provider: None,
                content_base64: None,
                recursive: false,
            },
        )
        .await
        .unwrap_err();
    assert!(held_err.to_string().contains("WORKSPACE_LEASE_HELD"));

    // 3. Pod A graceful shutdown (`detach_local_leases_only`) releases PG lease WITHOUT destroying
    //    the warm sandbox or JuiceFS volume!
    pod_a.detach_local_leases_only().await;
    assert_eq!(cube_state.lock().unwrap().sandboxes.len(), 1);
    assert_eq!(cube_state.lock().unwrap().volumes.len(), 1);

    // 4. Pod B seamlessly reconnects to Pod A's warm sandbox using the encrypted PG Vault token
    //    with ZERO second sandbox created and reads `hello.txt`!
    let read_res = pod_b
        .fs_op_for_session(
            &tenant,
            Some(&session_id),
            SandboxFsRequest {
                op: agistack_runtime::SandboxFsOp::ReadFile,
                path: "hello.txt".into(),
                session_id: Some(session_id.clone()),
                sandbox_id: None,
                provider: None,
                content_base64: None,
                recursive: false,
            },
        )
        .await
        .unwrap();
    assert!(read_res.ok);
    let bytes = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        read_res.content_base64.unwrap(),
    )
    .unwrap();
    assert_eq!(bytes, b"hello from pod-a");
    assert_eq!(cube_state.lock().unwrap().next_sbx_seq, 1);

    // 5. Ambiguous `POST /sandboxes` 504 + empty `GET /sandboxes` on a new session ->
    //    Fail-Closed `WORKSPACE_RECONCILING`, zero second RW sandbox created, then delayed sandbox
    //    appears and reconciler clears Condition A cleanly!
    let session_rec = format!("sess-rec-{suffix}");
    cube_state.lock().unwrap().fail_next_create_ambiguous = true;
    let ambig_err = pod_b
        .ensure_session_sandbox(&tenant, &session_rec, None, None)
        .await
        .err()
        .expect("expected ambiguous create to fail closed with WORKSPACE_RECONCILING");
    assert!(ambig_err.to_string().contains("WORKSPACE_RECONCILING"));
    let (ws_rec, _) = coord_b
        .find_workspace_for_session(&tenant, &project, &session_rec)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ws_rec.lifecycle_state, "reconciling");
    assert!(ws_rec.pending_create_intent_id.is_some());

    // Reconciler pass while GET /sandboxes is empty MUST hold fail-closed.
    let p_hold = run_workspace_reconcile_pass(coord_b.as_ref(), prov_b.as_ref()).await;
    assert_eq!(p_hold.reconciled_held, 1);
    assert_eq!(p_hold.reconciled_cleared, 0);

    // Delayed sandbox materializes in CubeAPI `GET /sandboxes`.
    {
        let mut g = cube_state.lock().unwrap();
        let delayed = g.pending_delayed_sandbox.take().unwrap();
        let did = delayed["sandboxID"].as_str().unwrap().to_string();
        g.sandboxes.insert(did, delayed);
    }
    let p_clear = run_workspace_reconcile_pass(coord_b.as_ref(), prov_b.as_ref()).await;
    assert_eq!(p_clear.reconciled_cleared, 1);
    let ws_rec_after = coord_b
        .get_workspace(&tenant, &project, &ws_rec.workspace_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ws_rec_after.lifecycle_state, "ready");
    assert_eq!(ws_rec_after.pending_create_intent_id, None);

    // 6. Enqueue volume GC for the active workspace while sandbox still mounts it (409 VolumeInUse):
    //    reconciler terminates orphan sandbox, confirms DELETE /volumes/{id}, and marks `deleted`!
    coord_b
        .mark_deleting_and_enqueue_volume_gc(
            &tenant,
            &project,
            &ws_after_a.workspace_id,
            &vol_id,
            "user_delete",
        )
        .await
        .unwrap();
    let p_gc = run_workspace_reconcile_pass(coord_b.as_ref(), prov_b.as_ref()).await;
    assert_eq!(p_gc.volumes_gc_deleted, 1);
    let ws_deleted = coord_b
        .get_workspace(&tenant, &project, &ws_after_a.workspace_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ws_deleted.lifecycle_state, "deleted");
    assert!(!cube_state.lock().unwrap().volumes.contains_key(&vol_id));
}
