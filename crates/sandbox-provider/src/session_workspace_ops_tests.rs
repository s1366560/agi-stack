#[path = "session_workspace_ops_test_stubs.rs"]
mod stubs;

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::provider::{
    SandboxInstance, SandboxProviderError, SandboxProviderRegistry, SandboxState,
};
use crate::provider_workspace::{
    RemotePersistenceStatus, VmSnapshotCreateSpec, VmSnapshotMode, VolumeMountSpec,
};
use crate::session_manager::{SessionSandboxConfig, SessionSandboxManager};
use crate::workspace_reconcile::{
    META_CREATE_INTENT_ID, META_PROJECT_ID, META_TENANT_ID, META_VOLUME_ID, META_WORKSPACE_ID,
};
use crate::workspace_store_port::{
    WorkspaceActorContext, WorkspaceCoordinationPort, WorkspaceRecord,
};
use stubs::{StubCoordinator, StubCubeProvider, StubProviderState};

fn sample_workspace(lifecycle_state: &str, vol_id: Option<&str>) -> WorkspaceRecord {
    WorkspaceRecord {
        tenant_id: "tenant-a".into(),
        project_id: "default".into(),
        workspace_id: "ws-1".into(),
        owner_user_id: "alice".into(),
        name: "Alpha".into(),
        visibility: "private".into(),
        provider_id: "cubesandbox".into(),
        persistence_mode: if vol_id.is_some() {
            "durable_volume".into()
        } else {
            "ephemeral_local_dev".into()
        },
        cube_volume_id: vol_id.map(str::to_string),
        volume_driver: vol_id.map(|_| "juicefs".into()),
        mount_path: "/workspace".into(),
        writeback_mode: "sync_on_close".into(),
        active_sandbox_id: Some("sbx-1".into()),
        active_sandbox_state: Some("running".into()),
        active_sandbox_backend: Some("cubestor".into()),
        active_pause_snapshot_id: None,
        active_pause_remote_status: None,
        pending_create_intent_id: (lifecycle_state == "reconciling").then(|| "intent-9".into()),
        pending_create_lease_epoch: (lifecycle_state == "reconciling").then_some(3),
        pending_create_started_at_ms: (lifecycle_state == "reconciling").then_some(100),
        lifecycle_state: lifecycle_state.into(),
        persistence_status: "durable_confirmed".into(),
        quota_max_bytes: None,
        created_at_ms: 10,
        updated_at_ms: 20,
    }
}

fn make_manager(
    provider: Arc<StubCubeProvider>,
    coord: Arc<StubCoordinator>,
) -> SessionSandboxManager {
    let reg = SandboxProviderRegistry::new();
    let mgr = SessionSandboxManager::new(reg, provider, SessionSandboxConfig::default());
    mgr.set_workspace_coordinator(Some(coord));
    mgr
}

#[tokio::test]
async fn delete_coordinated_workspace_handles_volume_in_use_and_confirm_delete() {
    let ws = sample_workspace("attached", Some("ws-000000000001-vol1"));
    let coord = StubCoordinator::new(vec![ws]);
    coord
        .token_vault()
        .save_token("tenant-a", "sbx-1", "secret-tok")
        .await
        .unwrap();

    let mut metadata = BTreeMap::new();
    metadata.insert(META_TENANT_ID.into(), "tenant-a".into());
    metadata.insert(META_PROJECT_ID.into(), "default".into());
    metadata.insert(META_WORKSPACE_ID.into(), "ws-1".into());
    metadata.insert(META_VOLUME_ID.into(), "ws-000000000001-vol1".into());
    let provider = StubCubeProvider::new(StubProviderState {
        remote_sandboxes: vec![SandboxInstance {
            sandbox_id: "sbx-1".into(),
            provider_id: "cubesandbox".into(),
            tenant_id: "tenant-a".into(),
            session_id: "s1".into(),
            template_id: "base".into(),
            state: SandboxState::Running,
            workdir: "/workspace".into(),
            endpoint: None,
            access_token: None,
            backend: Some("cubestor".into()),
            pause_snapshot_id: None,
            pause_remote_status: None,
            volume_mounts: vec![VolumeMountSpec {
                volume_id: "ws-000000000001-vol1".into(),
                mount_path: "/workspace".into(),
                read_only: false,
            }],
            metadata,
            created_at_ms: 1,
            last_used_at_ms: 1,
        }],
        delete_volume_in_use: true,
        ..Default::default()
    });
    let mgr = make_manager(Arc::clone(&provider), Arc::clone(&coord));
    let alice = WorkspaceActorContext {
        tenant_id: "tenant-a".into(),
        project_id: "default".into(),
        user_id: "alice".into(),
        is_tenant_admin: false,
        is_platform_superadmin: false,
    };
    let bob_other_tenant = WorkspaceActorContext {
        tenant_id: "tenant-b".into(),
        project_id: "default".into(),
        user_id: "bob".into(),
        is_tenant_admin: true,
        is_platform_superadmin: false,
    };
    assert!(matches!(
        mgr.delete_coordinated_workspace(&bob_other_tenant, "ws-1")
            .await
            .unwrap_err(),
        SandboxProviderError::NotFound(_)
    ));

    let pending = mgr
        .delete_coordinated_workspace(&alice, "ws-1")
        .await
        .unwrap();
    assert_eq!(pending.lifecycle_state, "deleting");
    assert!(pending.gc_pending);
    assert!(pending.destroyed_sandbox_ids.contains(&"sbx-1".to_string()));
    assert!(coord
        .token_vault()
        .load_token("tenant-a", "sbx-1")
        .await
        .unwrap()
        .is_none());
    assert!(coord
        .get_volume_gc_entry("tenant-a", "default", "ws-1")
        .await
        .unwrap()
        .is_some());

    provider.state.lock().unwrap().delete_volume_in_use = false;
    let done = mgr
        .delete_coordinated_workspace(&alice, "ws-1")
        .await
        .unwrap();
    assert_eq!(done.lifecycle_state, "deleted");
    assert!(!done.gc_pending);
    assert!(coord
        .get_volume_gc_entry("tenant-a", "default", "ws-1")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn delete_ephemeral_workspace_without_volume_destroys_sandbox_and_marks_deleted() {
    let ws = sample_workspace("attached", None);
    let coord = StubCoordinator::new(vec![ws]);
    let provider = StubCubeProvider::new(StubProviderState::default());
    let mgr = make_manager(Arc::clone(&provider), Arc::clone(&coord));
    let alice = WorkspaceActorContext {
        tenant_id: "tenant-a".into(),
        project_id: "default".into(),
        user_id: "alice".into(),
        is_tenant_admin: false,
        is_platform_superadmin: false,
    };
    let res = mgr
        .delete_coordinated_workspace(&alice, "ws-1")
        .await
        .unwrap();
    assert_eq!(res.lifecycle_state, "deleted");
    assert!(!res.gc_pending);
    assert_eq!(
        provider.state.lock().unwrap().destroyed_sandboxes,
        vec!["sbx-1"]
    );
}

#[tokio::test]
async fn admin_recover_enforces_superadmin_reason_and_live_remote_probe() {
    let ws = sample_workspace("reconciling", Some("ws-000000000001-vol1"));
    let coord = StubCoordinator::new(vec![ws]);
    let mut metadata = BTreeMap::new();
    metadata.insert(META_CREATE_INTENT_ID.into(), "intent-9".into());
    metadata.insert(META_VOLUME_ID.into(), "ws-000000000001-vol1".into());
    let provider = StubCubeProvider::new(StubProviderState {
        remote_sandboxes: vec![SandboxInstance {
            sandbox_id: "sbx-orphan".into(),
            provider_id: "cubesandbox".into(),
            tenant_id: "tenant-a".into(),
            session_id: "s1".into(),
            template_id: "base".into(),
            state: SandboxState::Unknown,
            workdir: "/workspace".into(),
            endpoint: None,
            access_token: None,
            backend: None,
            pause_snapshot_id: None,
            pause_remote_status: None,
            volume_mounts: Vec::new(),
            metadata,
            created_at_ms: 1,
            last_used_at_ms: 1,
        }],
        ..Default::default()
    });
    let mgr = make_manager(Arc::clone(&provider), Arc::clone(&coord));

    let tenant_admin = WorkspaceActorContext {
        tenant_id: "tenant-a".into(),
        project_id: "default".into(),
        user_id: "admin".into(),
        is_tenant_admin: true,
        is_platform_superadmin: false,
    };
    assert!(matches!(
        mgr.admin_recover_reconciling_workspace(&tenant_admin, "ws-1", "checked", true)
            .await
            .unwrap_err(),
        SandboxProviderError::PermissionDenied(_)
    ));

    let superadmin = WorkspaceActorContext {
        tenant_id: "tenant-a".into(),
        project_id: "default".into(),
        user_id: "root".into(),
        is_tenant_admin: false,
        is_platform_superadmin: true,
    };
    assert!(matches!(
        mgr.admin_recover_reconciling_workspace(&superadmin, "ws-1", "", true)
            .await
            .unwrap_err(),
        SandboxProviderError::InvalidConfig(_)
    ));
    assert!(matches!(
        mgr.admin_recover_reconciling_workspace(&superadmin, "ws-1", "checked", false)
            .await
            .unwrap_err(),
        SandboxProviderError::InvalidConfig(_)
    ));
    // Refuses manual bypass while matching sandbox is still visible on provider (409).
    assert!(matches!(
        mgr.admin_recover_reconciling_workspace(&superadmin, "ws-1", "checked master", true)
            .await
            .unwrap_err(),
        SandboxProviderError::Conflict(_)
    ));

    provider.state.lock().unwrap().remote_sandboxes.clear();
    let rec = mgr
        .admin_recover_reconciling_workspace(&superadmin, "ws-1", "verified CubeMaster empty", true)
        .await
        .unwrap();
    assert!(rec.recovered);
    assert_eq!(rec.lifecycle_state, "ready");
    assert_eq!(rec.previous_intent_id.as_deref(), Some("intent-9"));

    // Second recovery when no longer reconciling returns 409 Conflict.
    assert!(matches!(
        mgr.admin_recover_reconciling_workspace(&superadmin, "ws-1", "again", true)
            .await
            .unwrap_err(),
        SandboxProviderError::Conflict(_)
    ));
}

#[tokio::test]
async fn create_vm_snapshot_rejects_fs_only_with_writable_volume_and_maps_xfs_local_only() {
    let ws = sample_workspace("attached", Some("ws-000000000001-vol1"));
    let coord = StubCoordinator::new(vec![ws]);
    let provider = StubCubeProvider::new(StubProviderState {
        snapshot_backend: Some("xfs".into()),
        snapshot_remote_status: RemotePersistenceStatus::LocalOnly,
        ..Default::default()
    });
    let mgr = make_manager(Arc::clone(&provider), Arc::clone(&coord));
    let alice = WorkspaceActorContext {
        tenant_id: "tenant-a".into(),
        project_id: "default".into(),
        user_id: "alice".into(),
        is_tenant_admin: false,
        is_platform_superadmin: false,
    };

    let fs_only_err = mgr
        .create_coordinated_workspace_vm_snapshot(
            &alice,
            "ws-1",
            VmSnapshotCreateSpec {
                name: Some("bad-fs-only".into()),
                ttl_seconds: Some(3600),
                mode: VmSnapshotMode::FsOnly,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(fs_only_err, SandboxProviderError::Conflict(_)));

    let created = mgr
        .create_coordinated_workspace_vm_snapshot(
            &alice,
            "ws-1",
            VmSnapshotCreateSpec {
                name: Some("vm-snap-xfs".into()),
                ttl_seconds: Some(3600),
                mode: VmSnapshotMode::Full,
            },
        )
        .await
        .unwrap();
    assert!(!created.snapshot.covers_external_volume);
    assert_eq!(
        created.snapshot.remote_status.as_deref(),
        Some("local_only")
    );
    assert!(!created.cross_node_ready);

    // Cubestor ready snapshot reports cross_node_ready=true while STILL keeping covers_external_volume=false.
    {
        let mut st = provider.state.lock().unwrap();
        st.snapshot_backend = Some("cubestor".into());
        st.snapshot_remote_status = RemotePersistenceStatus::Ready;
    }
    let ready = mgr
        .create_coordinated_workspace_vm_snapshot(
            &alice,
            "ws-1",
            VmSnapshotCreateSpec {
                name: Some("vm-snap-ready".into()),
                ttl_seconds: Some(3600),
                mode: VmSnapshotMode::Full,
            },
        )
        .await
        .unwrap();
    assert!(!ready.snapshot.covers_external_volume);
    assert_eq!(ready.snapshot.remote_status.as_deref(), Some("ready"));
    assert!(ready.cross_node_ready);
}

#[tokio::test]
async fn delete_never_bypasses_hold_reconciling_on_empty_list_and_redacts_non_superadmin_msg() {
    let mut ws = sample_workspace("reconciling", Some("ws-000000000001-vol1"));
    ws.pending_create_intent_id = Some("intent-in-flight".into());
    ws.pending_create_lease_epoch = Some(3);
    let coord = StubCoordinator::new(vec![ws]);
    // Provider returns empty GET /sandboxes while pending create intent is unresolved!
    let provider = StubCubeProvider::new(StubProviderState::default());
    let mgr = make_manager(provider.clone(), coord.clone());
    let alice = WorkspaceActorContext {
        tenant_id: "tenant-a".into(),
        project_id: "default".into(),
        user_id: "alice".into(),
        is_tenant_admin: false,
        is_platform_superadmin: false,
    };

    let outcome = mgr
        .delete_coordinated_workspace(&alice, "ws-1")
        .await
        .unwrap();
    assert_eq!(outcome.lifecycle_state, "deleting");
    assert!(outcome.gc_pending);
    // MUST NOT call DELETE /volumes/{id} or confirm_volume_deleted!
    assert!(provider.state.lock().unwrap().deleted_volumes.is_empty());
    let gc = coord
        .get_volume_gc_entry("tenant-a", "default", "ws-1")
        .await
        .unwrap()
        .expect("GC entry must remain pending");
    assert!(gc.last_error.is_some());
    // M1: non-superadmin message must not leak internal reconcile/provider details.
    assert_eq!(
        outcome.message,
        "workspace marked deleting and queued for background volume GC"
    );
}

#[tokio::test]
async fn snapshots_versions_and_recover_enforce_lifecycle_leases_durability_and_control_chars() {
    let mut ws_buf = sample_workspace("attached", Some("ws-000000000001-vol1"));
    ws_buf.writeback_mode = "async_buffered".into();
    ws_buf.persistence_status = "buffered_pending_flush".into();
    let mut ws_rec = sample_workspace("reconciling", Some("ws-000000000001-vol2"));
    ws_rec.workspace_id = "ws-rec".into();
    ws_rec.pending_create_intent_id = Some("intent-rec".into());
    let coord = StubCoordinator::new(vec![ws_buf, ws_rec]);
    let provider = StubCubeProvider::new(StubProviderState::default());
    let mgr = make_manager(provider, coord.clone());
    let alice = WorkspaceActorContext {
        tenant_id: "tenant-a".into(),
        project_id: "default".into(),
        user_id: "alice".into(),
        is_tenant_admin: false,
        is_platform_superadmin: false,
    };
    let root = WorkspaceActorContext {
        tenant_id: "tenant-a".into(),
        project_id: "default".into(),
        user_id: "root".into(),
        is_tenant_admin: true,
        is_platform_superadmin: true,
    };

    // M3: control characters in recovery reason rejected.
    let ctrl_err = mgr
        .admin_recover_reconciling_workspace(&root, "ws-rec", "checked\nforged=log", true)
        .await
        .unwrap_err();
    assert!(matches!(ctrl_err, SandboxProviderError::InvalidConfig(_)));

    // I1: reconciling workspace rejected for both snapshots and volume versions.
    assert!(matches!(
        mgr.create_coordinated_workspace_vm_snapshot(
            &alice,
            "ws-rec",
            VmSnapshotCreateSpec::default(),
        )
        .await,
        Err(SandboxProviderError::Conflict(_))
    ));
    assert!(matches!(
        mgr.record_coordinated_workspace_volume_version(
            &alice,
            "ws-rec",
            crate::RecordCoordinatedVolumeVersionSpec {
                version_id: "v1".into(),
                version_kind: "git_commit".into(),
                ref_value: "abc1234".into(),
                verified_durable: false,
                summary_json: None,
            },
        )
        .await,
        Err(SandboxProviderError::Conflict(_))
    ));

    // I1: async_buffered without durable_confirmed rejects verified_durable=true (400).
    let dur_err = mgr
        .record_coordinated_workspace_volume_version(
            &alice,
            "ws-1",
            crate::RecordCoordinatedVolumeVersionSpec {
                version_id: "v2".into(),
                version_kind: "git_commit".into(),
                ref_value: "abc1234".into(),
                verified_durable: true,
                summary_json: None,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(
        dur_err,
        SandboxProviderError::DurabilityViolation(_)
    ));

    // I1: active lease held by another Pod rejects both snapshot and version with WORKSPACE_LEASE_HELD.
    coord
        .acquire_lease("tenant-a", "default", "ws-1", "other-pod", 30_000)
        .await
        .unwrap();
    let snap_held = mgr
        .create_coordinated_workspace_vm_snapshot(&alice, "ws-1", VmSnapshotCreateSpec::default())
        .await
        .unwrap_err();
    assert!(snap_held.to_string().contains("WORKSPACE_LEASE_HELD"));
    let ver_held = mgr
        .record_coordinated_workspace_volume_version(
            &alice,
            "ws-1",
            crate::RecordCoordinatedVolumeVersionSpec {
                version_id: "v3".into(),
                version_kind: "git_commit".into(),
                ref_value: "abc1234".into(),
                verified_durable: false,
                summary_json: None,
            },
        )
        .await
        .unwrap_err();
    assert!(ver_held.to_string().contains("WORKSPACE_LEASE_HELD"));
}

#[tokio::test]
async fn new_i1_op_lease_owner_unique_nonce_prevents_same_pod_collision_and_truncates_utf8_bytes() {
    // Multi-byte UTF-8 replica_id (>256 bytes) must stay <= 256 UTF-8 bytes and preserve the nonce suffix.
    let utf8_replica = "节点-".repeat(90);
    assert!(utf8_replica.len() > super::MAX_LEASE_OWNER_LEN);
    let owner_a = super::format_op_lease_owner(&utf8_replica, "op-snap");
    let owner_b = super::format_op_lease_owner(&utf8_replica, "op-snap");
    assert!(
        owner_a.len() <= super::MAX_LEASE_OWNER_LEN,
        "owner_a UTF-8 bytes must be <= 256, got {}",
        owner_a.len()
    );
    assert!(
        owner_b.len() <= super::MAX_LEASE_OWNER_LEN,
        "owner_b UTF-8 bytes must be <= 256, got {}",
        owner_b.len()
    );
    assert_ne!(
        owner_a, owner_b,
        "each op lease call must produce a unique nonce"
    );
    assert!(
        owner_a.contains(":op-snap:"),
        "suffix+nonce must be preserved, got {owner_a}"
    );

    // Two concurrent same-Pod op leases on the same workspace MUST fail closed with 409 WORKSPACE_LEASE_HELD.
    let mut ws = sample_workspace("attached", Some("vol-sp"));
    ws.workspace_id = "ws-same-pod".into();
    let coord = StubCoordinator::new(vec![ws.clone()]);
    let mgr = make_manager(
        StubCubeProvider::new(StubProviderState::default()),
        coord.clone(),
    );
    let coord_port: Arc<dyn WorkspaceCoordinationPort> = coord.clone();
    let guard1 = mgr
        .acquire_op_lease(&coord_port, &ws, "op-snap")
        .await
        .expect("first same-Pod op lease succeeds");
    let err2 = mgr
        .acquire_op_lease(&coord_port, &ws, "op-snap")
        .await
        .err()
        .expect("second concurrent same-Pod op lease must fail closed");
    assert!(
        matches!(err2, SandboxProviderError::Conflict(ref m) if m.contains("WORKSPACE_LEASE_HELD")),
        "expected WORKSPACE_LEASE_HELD, got {err2:?}"
    );
    SessionSandboxManager::release_op_lease(&coord_port, &ws, guard1, false).await;
}

#[tokio::test]
async fn new_i2_and_new_m2_enforce_unconditional_durable_confirmed_and_unresolved_intent_guards() {
    let mut ws_interrupted = sample_workspace("attached", Some("vol-int"));
    ws_interrupted.workspace_id = "ws-int".into();
    ws_interrupted.writeback_mode = "sync_on_close".into();
    ws_interrupted.persistence_status = "interrupted".into();

    let mut ws_pending = sample_workspace("ready", Some("vol-pend"));
    ws_pending.workspace_id = "ws-pend".into();
    ws_pending.pending_create_intent_id = Some("intent-in-flight".into());

    let mut ws_eph_pending = sample_workspace("ready", None);
    ws_eph_pending.workspace_id = "ws-eph-pend".into();
    ws_eph_pending.persistence_mode = "ephemeral_local_dev".into();
    ws_eph_pending.pending_create_intent_id = Some("intent-eph".into());

    let coord = StubCoordinator::new(vec![ws_interrupted, ws_pending, ws_eph_pending]);
    let mgr = make_manager(StubCubeProvider::new(StubProviderState::default()), coord);
    let alice = WorkspaceActorContext {
        tenant_id: "tenant-a".into(),
        project_id: "default".into(),
        user_id: "alice".into(),
        is_tenant_admin: false,
        is_platform_superadmin: false,
    };

    // NEW-I2(a): sync_on_close + persistence_status='interrupted' MUST reject verified_durable=true.
    let dur_err = mgr
        .record_coordinated_workspace_volume_version(
            &alice,
            "ws-int",
            crate::RecordCoordinatedVolumeVersionSpec {
                version_id: "v-int".into(),
                version_kind: "git_commit".into(),
                ref_value: "deadbeef".into(),
                verified_durable: true,
                summary_json: None,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(
        dur_err,
        SandboxProviderError::DurabilityViolation(_)
    ));

    // NEW-I2(b): unresolved pending_create_intent_id rejected on BOTH snapshot and version.
    let snap_err = mgr
        .create_coordinated_workspace_vm_snapshot(
            &alice,
            "ws-pend",
            VmSnapshotCreateSpec::default(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(snap_err, SandboxProviderError::Conflict(ref m) if m.contains("WORKSPACE_RECONCILING")),
        "expected WORKSPACE_RECONCILING on snapshot, got {snap_err:?}"
    );
    let ver_err = mgr
        .record_coordinated_workspace_volume_version(
            &alice,
            "ws-pend",
            crate::RecordCoordinatedVolumeVersionSpec {
                version_id: "v-pend".into(),
                version_kind: "git_commit".into(),
                ref_value: "deadbeef".into(),
                verified_durable: false,
                summary_json: None,
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(ver_err, SandboxProviderError::Conflict(ref m) if m.contains("WORKSPACE_RECONCILING")),
        "expected WORKSPACE_RECONCILING on version, got {ver_err:?}"
    );

    // NEW-M2: ephemeral workspace delete rejects unresolved pending_create_intent_id.
    let del_err = mgr
        .delete_coordinated_workspace(&alice, "ws-eph-pend")
        .await
        .unwrap_err();
    assert!(
        matches!(del_err, SandboxProviderError::Conflict(ref m) if m.contains("WORKSPACE_RECONCILING")),
        "expected WORKSPACE_RECONCILING on ephemeral delete, got {del_err:?}"
    );
}
