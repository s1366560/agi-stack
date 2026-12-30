//! Dedicated RFC 0002 §8 Stage 5 loopback wire verification suite (`WS-V1`..`WS-V5`).
//!
//! Runs non-ignored end-to-end checks over real loopback TCP (`axum` CubeAPI + `envd`
//! wire servers) covering coordinated workspace lifecycle, 3-phase safe deletion,
//! cross-Pod handoff & Condition A/B fencing, VM snapshot vs external volume version
//! separation, anti-DinD & legacy CubeAPI fail-closed behavior, and multi-tenant ACL +
//! encrypted token + Desktop isolation.
//!
//! Note: Linux KVM MicroVM kernel/QEMU, `/dev/fuse`, `juicefs mount --subdir`,
//! `juicefs umount --flush`, and `cubestorcli sync` physical layers are NOT exercised
//! by loopback wire tests and require Linux KVM cluster verification.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agistack_net_guard::{with_global_policy_async, GlobalNetworkPolicyConfig};
use agistack_sandbox_provider::{
    generate_scoped_volume_id, CloudSandboxProvider, CreateWorkspaceSpec, RemotePersistenceStatus,
    SandboxCreateSpec, SandboxProviderError, SandboxProviderRegistry, SandboxTokenSecretPort,
    SessionSandboxConfig, SessionSandboxManager, VmSnapshotCreateSpec, VmSnapshotMode,
    VolumeAttachSpec, VolumeContentUrlSpec, VolumeCreateSpec, VolumeMountSpec,
    WorkspaceActorContext, WorkspaceCoordinationPort, WorkspacePersistenceMode,
    WorkspaceVolumeVersionRecord, META_CREATE_INTENT_ID, META_LEASE_EPOCH, META_PROJECT_ID,
    META_TENANT_ID, META_VOLUME_ID, META_WORKSPACE_ID,
};
use base64::Engine;

use crate::common::coord_stub::{
    CountingDindProvider, InMemoryTokenVault, SharedCoordState, SharedInMemoryCoordinator,
};
use crate::common::reconcile_server::{mk_sbx, spawn_reconcile_server};
use crate::common::{
    fs_read_req, fs_write_req, make_cube_provider, spawn_cube_wire_server, ApiLevel,
};

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn unb64(encoded: &str) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .unwrap()
}

fn actor(tenant: &str, user: &str, admin: bool, superadmin: bool) -> WorkspaceActorContext {
    WorkspaceActorContext {
        tenant_id: tenant.into(),
        project_id: "default".into(),
        user_id: user.into(),
        is_tenant_admin: admin,
        is_platform_superadmin: superadmin,
    }
}

fn durable_mgr(
    cube: Arc<dyn CloudSandboxProvider>,
    coord: Option<Arc<dyn WorkspaceCoordinationPort>>,
) -> SessionSandboxManager {
    let mgr = SessionSandboxManager::new_durable(
        SandboxProviderRegistry::new(),
        cube,
        SessionSandboxConfig::cloud_durable_cubesandbox(),
    )
    .unwrap();
    if let Some(c) = coord {
        mgr.set_workspace_coordinator(Some(c));
    }
    mgr
}

#[tokio::test]
async fn ws_v1_volume_crud_mounts_recreate_and_3phase_delete() {
    with_global_policy_async(GlobalNetworkPolicyConfig::unrestricted(), || async {
        let (api_url, port, wire) = spawn_cube_wire_server().await;
        let cube = Arc::new(make_cube_provider(api_url, port));
        let coord = SharedInMemoryCoordinator::new(
            "pod-a",
            "default",
            Arc::new(Mutex::new(SharedCoordState::default())),
            Arc::new(InMemoryTokenVault::default()),
        );
        let mgr = durable_mgr(Arc::clone(&cube) as _, Some(coord.clone()));

        // Auto-provision durable volume + `sbx-A`, write `/workspace/app.py`.
        let payload = b"print('rfc0002-ws-v1-durable')\n";
        let wr = mgr
            .fs_op_for_session(
                "tenant-a",
                Some("sess-v1"),
                fs_write_req("/workspace/app.py", b64(payload)),
            )
            .await
            .unwrap();
        assert!(wr.ok);

        let (ws_a, _) = coord
            .find_workspace_for_session("tenant-a", "default", "sess-v1")
            .await
            .unwrap()
            .expect("coordinated workspace auto-created");
        let vol_id = ws_a.cube_volume_id.clone().expect("cube_volume_id set");
        let sbx_a = ws_a.active_sandbox_id.clone().expect("sbx-A attached");

        // Deleting volume while mounted on `sbx-A` MUST return `409 VolumeInUse`.
        let del_in_use = cube.delete_volume(&vol_id).await.unwrap_err();
        assert!(matches!(del_in_use, SandboxProviderError::VolumeInUse(_)));
        assert!(wire.lock().await.volumes.contains_key(&vol_id));

        // Destroy `sbx-A`: volume MUST survive with `/workspace/app.py` intact.
        mgr.destroy_sandbox_by_id("tenant-a", &sbx_a).await.unwrap();
        assert!(wire.lock().await.volumes.contains_key(&vol_id));
        assert!(!wire.lock().await.sandboxes.contains_key(&sbx_a));

        // Re-provision `sbx-B` mounting same `cube_volume_id`, read back `/workspace/app.py`.
        let rd = mgr
            .fs_op_for_session(
                "tenant-a",
                Some("sess-v1"),
                fs_read_req("/workspace/app.py"),
            )
            .await
            .unwrap();
        assert!(rd.ok);
        assert_eq!(unb64(&rd.content_base64.unwrap()), payload);
        let (ws_b, _) = coord
            .find_workspace_for_session("tenant-a", "default", "sess-v1")
            .await
            .unwrap()
            .unwrap();
        let sbx_b = ws_b.active_sandbox_id.clone().unwrap();
        assert_ne!(sbx_b, sbx_a);
        assert_eq!(ws_b.cube_volume_id.as_deref(), Some(vol_id.as_str()));

        // 3-phase safe delete: stuck `sbx-B` (`409 VolumeInUse`) -> `deleting` + `gc_pending = true`.
        wire.lock().await.stuck_sandbox_ids.insert(sbx_b.clone());
        let actor_a = actor("tenant-a", &ws_b.owner_user_id, true, false);
        let first_del = mgr
            .delete_coordinated_workspace(&actor_a, &ws_b.workspace_id)
            .await
            .unwrap();
        assert_eq!(first_del.lifecycle_state, "deleting");
        assert!(first_del.gc_pending);
        assert!(wire.lock().await.volumes.contains_key(&vol_id));
        assert!(coord
            .get_volume_gc_entry("tenant-a", "default", &ws_b.workspace_id)
            .await
            .unwrap()
            .is_some());

        // Release stuck sandbox -> follow-up safe delete confirms volume removal and marks `deleted`.
        wire.lock().await.stuck_sandbox_ids.remove(&sbx_b);
        let final_del = mgr
            .delete_coordinated_workspace(&actor_a, &ws_b.workspace_id)
            .await
            .unwrap();
        assert_eq!(final_del.lifecycle_state, "deleted");
        assert!(!final_del.gc_pending);
        assert!(!wire.lock().await.volumes.contains_key(&vol_id));
        assert!(coord
            .get_volume_gc_entry("tenant-a", "default", &ws_b.workspace_id)
            .await
            .unwrap()
            .is_none());
    })
    .await;
}

#[tokio::test]
async fn ws_v2_cross_pod_handoff_crash_reconcile_delayed_create_and_provider_fencing() {
    with_global_policy_async(GlobalNetworkPolicyConfig::unrestricted(), || async {
        let (api_url, port, wire) = spawn_reconcile_server().await;
        let cube = Arc::new(make_cube_provider(api_url, port));
        let shared_state = Arc::new(Mutex::new(SharedCoordState::default()));
        let shared_vault = Arc::new(InMemoryTokenVault::default());

        let coord_a = SharedInMemoryCoordinator::new("pod-a", "default", Arc::clone(&shared_state), Arc::clone(&shared_vault));
        let coord_b = SharedInMemoryCoordinator::new("pod-b", "default", Arc::clone(&shared_state), Arc::clone(&shared_vault));
        let pod_a = durable_mgr(Arc::clone(&cube) as _, Some(coord_a));
        let pod_b = durable_mgr(Arc::clone(&cube) as _, Some(coord_b.clone()));

        // 1. Cross-Pod handoff: Pod A holds lease -> Pod B blocked (`WORKSPACE_LEASE_HELD`) ->
        //    Pod A detaches without destroying warm sandbox -> Pod B reads file seamlessly.
        let data = b"cross-pod-handoff-ok";
        pod_a
            .fs_op_for_session("tenant-a", Some("sess-handoff"), fs_write_req("/workspace/handoff.txt", b64(data)))
            .await
            .unwrap();
        let blocked = pod_b
            .fs_op_for_session("tenant-a", Some("sess-handoff"), fs_read_req("/workspace/handoff.txt"))
            .await
            .unwrap_err();
        assert!(blocked.to_string().contains("WORKSPACE_LEASE_HELD"));

        pod_a.detach_local_leases_only().await;
        assert_eq!(wire.lock().await.sandboxes.len(), 1);
        let rd = pod_b
            .fs_op_for_session("tenant-a", Some("sess-handoff"), fs_read_req("/workspace/handoff.txt"))
            .await
            .unwrap();
        assert!(rd.ok);
        assert_eq!(unb64(&rd.content_base64.unwrap()), data);

        // 2. End-to-end coordinated `delayed-create-after-empty-list` + `DELETE 503` fail-closed ->
        //    Condition A unlock (`DELETE 204`) -> `sbx-B` mounting same volume & reading `/workspace` data!
        let persisted = b"ws-v2-delayed-reconcile-payload";
        pod_a
            .fs_op_for_session("tenant-a", Some("sess-delay"), fs_write_req("/workspace/v2.txt", b64(persisted)))
            .await
            .unwrap();
        let (ws_delay, _) = coord_b
            .find_workspace_for_session("tenant-a", "default", "sess-delay")
            .await
            .unwrap()
            .unwrap();
        let vol_id = ws_delay.cube_volume_id.clone().unwrap();
        let sbx_initial = ws_delay.active_sandbox_id.clone().unwrap();
        pod_a.destroy_sandbox_by_id("tenant-a", &sbx_initial).await.unwrap();
        pod_a.detach_local_leases_only().await;

        // Pod B attempts create during CubeAPI 503 -> enters fail-closed `reconciling` with persisted intent.
        wire.lock().await.fail_create_503 = true;
        assert!(pod_b.ensure_session_sandbox("tenant-a", "sess-delay", None, None).await.is_err());
        wire.lock().await.fail_create_503 = false;
        let ws_after_503 = coord_b.get_workspace("tenant-a", "default", &ws_delay.workspace_id).await.unwrap().unwrap();
        assert_eq!(ws_after_503.lifecycle_state, "reconciling");
        let intent_id = ws_after_503.pending_create_intent_id.clone().expect("intent recorded");

        // Retry #1 while GET /sandboxes is empty -> MUST fail closed (`WORKSPACE_RECONCILING`, zero new create).
        wire.lock().await.list_calls = 0;
        wire.lock().await.delayed_visible_sandbox = Some(mk_sbx(
            "sbx-delayed-unknown",
            "unknown",
            &vol_id,
            false,
            &[
                (META_TENANT_ID, "tenant-a"),
                (META_PROJECT_ID, "default"),
                (META_WORKSPACE_ID, &ws_delay.workspace_id),
                (META_VOLUME_ID, &vol_id),
                (META_CREATE_INTENT_ID, &intent_id),
            ],
        ));
        let creates_before = wire.lock().await.create_calls;
        let empty_err = pod_b.ensure_session_sandbox("tenant-a", "sess-delay", None, None).await.err().unwrap();
        assert!(matches!(empty_err, SandboxProviderError::Conflict(ref m) if m.contains("WORKSPACE_RECONCILING")));
        assert_eq!(wire.lock().await.create_calls, creates_before);

        // Retry #2: delayed `unknown` orphan materializes, DELETE returns 503 -> MUST fail closed with ZERO `sbx-B` created!
        wire.lock().await.fail_delete_503 = true;
        let del503_err = pod_b.ensure_session_sandbox("tenant-a", "sess-delay", None, None).await.err().unwrap();
        assert!(
            matches!(del503_err, SandboxProviderError::Conflict(ref m) if m.contains("WORKSPACE_RECONCILING") && m.contains("503")),
            "expected fail-closed WORKSPACE_RECONCILING conflict mentioning 503, got {del503_err:?}"
        );
        assert_eq!(wire.lock().await.create_calls, creates_before);
        let ws_still_rec = coord_b.get_workspace("tenant-a", "default", &ws_delay.workspace_id).await.unwrap().unwrap();
        assert_eq!(ws_still_rec.lifecycle_state, "reconciling");
        assert!(wire.lock().await.sandboxes.contains_key("sbx-delayed-unknown"));

        // Retry #3: DELETE recovers (204) -> Condition A terminates orphan, clears intent,
        // provisions `sbx-B` mounting the exact same `vol_id`, and reads back `/workspace/v2.txt`!
        wire.lock().await.fail_delete_503 = false;
        let rd_v2 = pod_b
            .fs_op_for_session("tenant-a", Some("sess-delay"), fs_read_req("/workspace/v2.txt"))
            .await
            .unwrap();
        assert!(rd_v2.ok);
        assert_eq!(unb64(&rd_v2.content_base64.unwrap()), persisted);
        assert!(!wire.lock().await.sandboxes.contains_key("sbx-delayed-unknown"));
        let ws_recovered = coord_b.get_workspace("tenant-a", "default", &ws_delay.workspace_id).await.unwrap().unwrap();
        assert_eq!(ws_recovered.lifecycle_state, "attached");
        assert_eq!(ws_recovered.cube_volume_id.as_deref(), Some(vol_id.as_str()));
        assert_ne!(ws_recovered.active_sandbox_id.as_deref(), Some(sbx_initial.as_str()));

        // 3. Audited manual recovery live safety probe refuses bypass while orphan is visible,
        //    then succeeds once live `GET /sandboxes` confirms absence.
        let audit_vol_id = "vol-rec-audit-9".to_string();
        let mut ws_rec = coord_b
            .create_workspace(CreateWorkspaceSpec {
                tenant_id: "tenant-a".into(),
                project_id: "default".into(),
                workspace_id: "ws-rec-audit".into(),
                owner_user_id: "alice".into(),
                name: "Stuck WS".into(),
                visibility: "private".into(),
                provider_id: "cubesandbox".into(),
                persistence_mode: "durable_volume".into(),
                cube_volume_id: Some(audit_vol_id.clone()),
                volume_driver: Some("juicefs".into()),
                mount_path: "/workspace".into(),
                writeback_mode: "sync_on_close".into(),
                lifecycle_state: "reconciling".into(),
                persistence_status: "interrupted".into(),
                quota_max_bytes: Some(1_000_000),
            })
            .await
            .unwrap();
        ws_rec.pending_create_intent_id = Some("intent-stuck-9".into());
        shared_state.lock().unwrap().workspaces.insert(
            ("tenant-a".into(), "default".into(), "ws-rec-audit".into()),
            ws_rec,
        );
        wire.lock().await.sandboxes.insert(
            "sbx-still-alive".into(),
            mk_sbx(
                "sbx-still-alive",
                "unknown",
                &audit_vol_id,
                false,
                &[(META_WORKSPACE_ID, "ws-rec-audit"), (META_CREATE_INTENT_ID, "intent-stuck-9")],
            ),
        );
        let superadmin = actor("tenant-a", "root", true, true);
        let blocked_manual = pod_b
            .admin_recover_reconciling_workspace(&superadmin, "ws-rec-audit", "checked master", true)
            .await
            .unwrap_err();
        assert!(matches!(blocked_manual, SandboxProviderError::Conflict(_)));

        wire.lock().await.sandboxes.remove("sbx-still-alive");
        let recovered = pod_b
            .admin_recover_reconciling_workspace(
                &superadmin,
                "ws-rec-audit",
                "verified CubeMaster has zero in-flight creates",
                true,
            )
            .await
            .unwrap();
        assert!(recovered.recovered);
        assert_eq!(recovered.lifecycle_state, "ready");

        // 4. Condition B provider-enforced epoch fencing rejects stale lease epoch with `409`.
        wire.lock().await.fenced_volume_epochs.insert(vol_id.clone(), 5);
        let mut stale_meta = BTreeMap::new();
        stale_meta.insert(META_LEASE_EPOCH.into(), "2".into());
        let fenced_err = cube
            .create_sandbox(SandboxCreateSpec {
                tenant_id: "tenant-a".into(),
                session_id: "sess-stale".into(),
                volume_mounts: vec![VolumeMountSpec {
                    volume_id: vol_id,
                    mount_path: "/workspace".into(),
                    read_only: false,
                }],
                metadata: stale_meta,
                require_durable_volume: true,
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(matches!(fenced_err, SandboxProviderError::Conflict(_)));
    })
    .await;
}

#[tokio::test]
async fn ws_v3_vm_snapshot_vs_volume_version_separation_and_remote_status_gate() {
    with_global_policy_async(GlobalNetworkPolicyConfig::unrestricted(), || async {
        let (api_url, port, wire) = spawn_cube_wire_server().await;
        wire.lock().await.default_snap_status_seq = Some(vec!["inprogress".into(), "ready".into()]);
        let cube = Arc::new(make_cube_provider(api_url, port));
        let coord = SharedInMemoryCoordinator::new(
            "pod-a",
            "default",
            Arc::new(Mutex::new(SharedCoordState::default())),
            Arc::new(InMemoryTokenVault::default()),
        );
        let mgr = durable_mgr(Arc::clone(&cube) as _, Some(coord.clone()));

        mgr.fs_op_for_session(
            "tenant-a",
            Some("sess-v3"),
            fs_write_req("/workspace/app.py", b64(b"version-1-before-snap")),
        )
        .await
        .unwrap();
        let (ws, _) = coord
            .find_workspace_for_session("tenant-a", "default", "sess-v3")
            .await
            .unwrap()
            .unwrap();
        let sbx_id = ws.active_sandbox_id.clone().unwrap();
        let owner = actor("tenant-a", &ws.owner_user_id, true, false);

        // `mode="fs-only"` with writable external volume MUST return `409 Conflict`.
        let fs_only_err = mgr
            .create_coordinated_workspace_vm_snapshot(
                &owner,
                &ws.workspace_id,
                VmSnapshotCreateSpec {
                    name: Some("bad-fs-only".into()),
                    ttl_seconds: None,
                    mode: VmSnapshotMode::FsOnly,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(fs_only_err, SandboxProviderError::Conflict(_)));

        // `cubestor` backend: initial `remoteStatus=inprogress` -> NOT cross-node ready;
        // `covers_external_volume` MUST ALWAYS be `false`.
        let snap_res = mgr
            .create_coordinated_workspace_vm_snapshot(
                &owner,
                &ws.workspace_id,
                VmSnapshotCreateSpec {
                    name: Some("chk-cubestor".into()),
                    ttl_seconds: None,
                    mode: VmSnapshotMode::Full,
                },
            )
            .await
            .unwrap();
        assert!(!snap_res.snapshot.covers_external_volume);
        assert_eq!(
            snap_res.snapshot.remote_status.as_deref(),
            Some("inprogress")
        );
        assert!(!snap_res.cross_node_ready);

        // Subsequent CubeAPI polls transition `remoteStatus` from `inprogress` to `ready`.
        let polled = cube.list_vm_snapshots(None).await.unwrap();
        let found = polled
            .iter()
            .find(|s| s.snapshot_id == snap_res.snapshot.vm_snapshot_id)
            .unwrap();
        assert_eq!(found.remote_status, RemotePersistenceStatus::InProgress);
        let polled_ready = cube.list_vm_snapshots(None).await.unwrap();
        let found_ready = polled_ready
            .iter()
            .find(|s| s.snapshot_id == snap_res.snapshot.vm_snapshot_id)
            .unwrap();
        assert_eq!(found_ready.remote_status, RemotePersistenceStatus::Ready);

        // Mutate external volume after VM snapshot, then rollback VM snapshot:
        // external volume MUST preserve newer `v2_bytes` (rollback does NOT revert external volume).
        let v2_bytes = b"version-2-after-snap-persisted-on-volume";
        mgr.fs_op_for_session(
            "tenant-a",
            Some("sess-v3"),
            fs_write_req("/workspace/app.py", b64(v2_bytes)),
        )
        .await
        .unwrap();
        cube.rollback_vm_snapshot(&sbx_id, &snap_res.snapshot.vm_snapshot_id)
            .await
            .unwrap();
        let rd_after_rb = mgr
            .fs_op_for_session(
                "tenant-a",
                Some("sess-v3"),
                fs_read_req("/workspace/app.py"),
            )
            .await
            .unwrap();
        assert_eq!(unb64(&rd_after_rb.content_base64.unwrap()), v2_bytes);

        // `xfs` backend with empty `remoteStatus` MUST be classified as `local_only`.
        wire.lock()
            .await
            .sandboxes
            .get_mut(&sbx_id)
            .unwrap()
            .backend = "xfs".into();
        let xfs_snap = mgr
            .create_coordinated_workspace_vm_snapshot(
                &owner,
                &ws.workspace_id,
                VmSnapshotCreateSpec {
                    name: Some("chk-xfs".into()),
                    ttl_seconds: None,
                    mode: VmSnapshotMode::Full,
                },
            )
            .await
            .unwrap();
        assert!(!xfs_snap.snapshot.covers_external_volume);
        assert_eq!(
            xfs_snap.snapshot.remote_status.as_deref(),
            Some("local_only")
        );
        assert!(!xfs_snap.cross_node_ready);

        // Record external volume logical version (`git_commit`) and verify strict separation.
        coord
            .record_volume_version(&WorkspaceVolumeVersionRecord {
                version_id: "ver-git-1".into(),
                tenant_id: "tenant-a".into(),
                project_id: "default".into(),
                workspace_id: ws.workspace_id.clone(),
                version_kind: "git_commit".into(),
                ref_value: "9f86d081884c7d659a2feaa0c55ad015".into(),
                verified_durable: true,
                summary_json: Some(serde_json::json!({ "branch": "main" })),
                created_by_user_id: Some("alice".into()),
                created_at_ms: 2000,
            })
            .await
            .unwrap();

        let snaps = coord
            .list_vm_snapshots("tenant-a", "default", &ws.workspace_id, 50)
            .await
            .unwrap();
        let vers = coord
            .list_volume_versions("tenant-a", "default", &ws.workspace_id, 50)
            .await
            .unwrap();
        assert_eq!(snaps.len(), 2);
        assert!(snaps.iter().all(|s| !s.covers_external_volume));
        assert_eq!(vers.len(), 1);
        assert_eq!(vers[0].version_kind, "git_commit");
        assert!(vers[0].verified_durable);
    })
    .await;
}

#[tokio::test]
async fn ws_v4_anti_dind_downgrade_and_legacy_cubeapi_fail_closed() {
    with_global_policy_async(GlobalNetworkPolicyConfig::unrestricted(), || async {
        let (api_url, port, wire) = spawn_cube_wire_server().await;
        let cube = Arc::new(make_cube_provider(api_url, port));
        let dind_calls = Arc::new(AtomicUsize::new(0));
        let dind: Arc<dyn CloudSandboxProvider> = Arc::new(CountingDindProvider {
            create_calls: Arc::clone(&dind_calls),
        });
        let reg = SandboxProviderRegistry::new();
        reg.register(Arc::clone(&dind));

        // Durable mode rejects non-durable Docker/DinD initial provider with DurabilityViolation.
        assert!(matches!(
            SessionSandboxManager::new_durable(
                SandboxProviderRegistry::new(),
                Arc::clone(&dind),
                SessionSandboxConfig::cloud_durable_cubesandbox(),
            ),
            Err(SandboxProviderError::DurabilityViolation(_))
        ));

        // Even if caller passes fallback_enabled=true + fallback_provider=docker, new_durable
        // permanently suppresses fallback downgrade and NEVER invokes DinD on CubeAPI 503.
        let attempted_fallback_cfg = SessionSandboxConfig {
            fallback_enabled: true,
            fallback_provider: Some("docker".into()),
            ..SessionSandboxConfig::cloud_durable_cubesandbox()
        };
        let mgr =
            SessionSandboxManager::new_durable(reg, Arc::clone(&cube) as _, attempted_fallback_cfg)
                .unwrap();
        let vol_id = generate_scoped_volume_id("tenant-a", "proj-v4").unwrap();
        cube.create_volume(VolumeCreateSpec {
            name: vol_id.clone(),
            driver: Some("juicefs".into()),
            private_data: None,
        })
        .await
        .unwrap();
        mgr.bind_session_volume_mounts(
            "tenant-a",
            "sess-v4",
            vec![VolumeMountSpec {
                volume_id: vol_id.clone(),
                mount_path: "/workspace".into(),
                read_only: false,
            }],
        )
        .unwrap();

        // CubeAPI 503 outage -> fail closed with Unavailable and ZERO calls to DinD fallback!
        wire.lock().await.outage_503 = true;
        let outage_err = mgr
            .ensure_session_sandbox("tenant-a", "sess-v4", None, None)
            .await
            .err()
            .expect("CubeAPI 503 MUST fail closed without DinD fallback");
        assert!(matches!(
            outage_err,
            SandboxProviderError::Unavailable(_, _)
        ));
        assert_eq!(dind_calls.load(Ordering::SeqCst), 0);
        wire.lock().await.outage_503 = false;

        // Legacy CubeAPI < 0.6.0 (`/volumes` -> 404), < 0.8.0 (`/v2/volumes` -> 404),
        // < 0.9.0 (`/sandboxes/{id}/volumes` & `content-url` -> 404), and `juicefs` without presign (`501`).
        wire.lock().await.api_level = ApiLevel::LegacyPre06;
        assert!(cube
            .create_volume(VolumeCreateSpec {
                name: generate_scoped_volume_id("tenant-a", "pre06").unwrap(),
                driver: Some("juicefs".into()),
                private_data: None,
            })
            .await
            .is_err());

        wire.lock().await.api_level = ApiLevel::LegacyPre08;
        assert!(cube
            .create_volume(VolumeCreateSpec {
                name: generate_scoped_volume_id("tenant-a", "pre08").unwrap(),
                driver: Some("s3".into()),
                private_data: Some(serde_json::json!({ "bucket": "b" }).to_string()),
            })
            .await
            .is_err());

        wire.lock().await.api_level = ApiLevel::LegacyPre09;
        assert!(cube
            .attach_volume(
                "sbx-any",
                VolumeAttachSpec {
                    volume_id: vol_id.clone(),
                    mount_path: "/data".into(),
                    read_only: true,
                },
            )
            .await
            .is_err());
        assert!(cube
            .get_volume_content_url(
                &vol_id,
                VolumeContentUrlSpec {
                    path: Some("/app.py".into()),
                    prefix: None
                },
            )
            .await
            .is_err());

        wire.lock().await.api_level = ApiLevel::V09;
        let presign_err = cube
            .get_volume_content_url(
                &vol_id,
                VolumeContentUrlSpec {
                    path: Some("/app.py".into()),
                    prefix: None,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(
            presign_err,
            SandboxProviderError::Unsupported(_, _)
        ));
    })
    .await;
}

#[tokio::test]
async fn ws_v5_multi_tenant_acl_encrypted_token_and_desktop_isolation() {
    with_global_policy_async(GlobalNetworkPolicyConfig::unrestricted(), || async {
        let (api_url, port, wire) = spawn_cube_wire_server().await;
        let cube = Arc::new(make_cube_provider(api_url, port));
        let vault = Arc::new(InMemoryTokenVault::default());
        let coord = SharedInMemoryCoordinator::new(
            "pod-a",
            "default",
            Arc::new(Mutex::new(SharedCoordState::default())),
            Arc::clone(&vault),
        );
        let mgr = durable_mgr(Arc::clone(&cube) as _, Some(coord.clone()));

        let (_, inst) = mgr
            .ensure_session_sandbox("tenant-a", "sess-acl", None, None)
            .await
            .unwrap();
        let (ws_a, _) = coord
            .find_workspace_for_session("tenant-a", "default", "sess-acl")
            .await
            .unwrap()
            .unwrap();

        // 1. Token isolation: `envdAccessToken` stored ONLY in token vault, NEVER in WorkspaceRecord.
        let vaulted = vault
            .load_token("tenant-a", &inst.sandbox_id)
            .await
            .unwrap()
            .expect("token saved");
        assert!(vaulted.starts_with("envd-tok-"));
        let ws_json = serde_json::to_string(&ws_a).unwrap();
        assert!(!ws_json.contains(&vaulted) && !format!("{ws_a:?}").contains(&vaulted));
        assert!(!ws_json.contains("cube-secret-api-key"));

        // 2. Cross-tenant ACL isolation: Tenant B cannot read, list, recover, or delete Tenant A's
        //    workspace or guess its `cube_volume_id`.
        let tenant_b = actor("tenant-b", "bob", true, false);
        assert!(coord
            .list_workspaces_for_actor(&tenant_b, 50)
            .await
            .unwrap()
            .is_empty());
        assert!(coord
            .get_workspace_for_actor(&tenant_b, &ws_a.workspace_id)
            .await
            .unwrap()
            .is_none());
        let guessed_vol = ws_a.cube_volume_id.as_deref().unwrap();
        assert!(coord
            .get_workspace_for_actor(&tenant_b, guessed_vol)
            .await
            .unwrap()
            .is_none());
        assert!(matches!(
            mgr.delete_coordinated_workspace(&tenant_b, &ws_a.workspace_id)
                .await,
            Err(SandboxProviderError::NotFound(_))
        ));
        assert!(matches!(
            mgr.admin_recover_reconciling_workspace(&tenant_b, &ws_a.workspace_id, "hijack", true)
                .await,
            Err(SandboxProviderError::PermissionDenied(_))
        ));

        // 3. Same-tenant non-owner member cannot read/delete another user's private workspace.
        let other_member = actor("tenant-a", "charlie-non-owner", false, false);
        assert!(coord
            .get_workspace_for_actor(&other_member, &ws_a.workspace_id)
            .await
            .unwrap()
            .is_none());
        assert!(matches!(
            mgr.delete_coordinated_workspace(&other_member, &ws_a.workspace_id)
                .await,
            Err(SandboxProviderError::NotFound(_))
        ));

        // 4. Desktop/local ephemeral mode NEVER calls CubeSandbox Volume APIs.
        let v1_before = wire.lock().await.v1_volume_creates;
        let v2_before = wire.lock().await.v2_volume_creates;
        let local_mgr = SessionSandboxManager::new(
            SandboxProviderRegistry::new(),
            Arc::clone(&cube) as _,
            SessionSandboxConfig::default(),
        );
        local_mgr
            .set_persistence_mode(WorkspacePersistenceMode::EphemeralLocalDev)
            .unwrap();
        local_mgr
            .ensure_session_sandbox("desktop-local", "sess-desktop", None, None)
            .await
            .unwrap();
        assert_eq!(wire.lock().await.v1_volume_creates, v1_before);
        assert_eq!(wire.lock().await.v2_volume_creates, v2_before);
    })
    .await;
}
