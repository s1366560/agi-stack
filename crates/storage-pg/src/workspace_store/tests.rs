//! Unit and disposable PostgreSQL 16 integration tests for [`PgWorkspaceStore`]
//! covering RFC 0002 migration 0019, single-writer lease fencing via `clock_timestamp()`,
//! `TX-Intent` / `TX-Commit`, fail-closed `reconciling`, Condition A + admin recovery,
//! separated VM snapshots vs volume versions, volume GC lifecycle, and cross-tenant ACLs.

use serde_json::json;
use sqlx::postgres::PgPoolOptions;
use sqlx::Executor;
use uuid::Uuid;

use super::*;
use crate::{PgStore, MIGRATION_0019_SQL};

pub(super) async fn setup_isolated_pg() -> Option<(PgStore, String)> {
    let url = std::env::var("TEST_DATABASE_URL").ok()?;
    let schema = format!("agistack_ws19_{}", Uuid::new_v4().simple());
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("connect admin pg");
    sqlx::query(&format!("CREATE SCHEMA \"{schema}\""))
        .execute(&admin)
        .await
        .expect("create isolated schema");
    drop(admin);

    let schema_owned = schema.clone();
    let pool = PgPoolOptions::new()
        .max_connections(6)
        .after_connect(move |conn, _meta| {
            let s = schema_owned.clone();
            Box::pin(async move {
                conn.execute(format!("SET search_path TO \"{s}\"").as_str())
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .expect("connect schema pool");
    let store = PgStore::from_pool(pool);
    store.migrate().await.expect("run migrations 0001..0019");
    Some((store, schema))
}

pub(super) async fn teardown(store: &PgStore, schema: &str) {
    let _ = sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
        .execute(store.pool())
        .await;
}

fn durable_input(
    tenant: &str,
    project: &str,
    ws_id: &str,
    owner: &str,
    visibility: &str,
) -> PgCreateWorkspaceInput {
    PgCreateWorkspaceInput {
        tenant_id: tenant.into(),
        project_id: project.into(),
        workspace_id: ws_id.into(),
        owner_user_id: owner.into(),
        name: format!("Workspace {ws_id}"),
        visibility: visibility.into(),
        provider_id: "cubesandbox".into(),
        persistence_mode: "durable_volume".into(),
        cube_volume_id: None,
        volume_driver: Some("juicefs".into()),
        mount_path: "/workspace".into(),
        writeback_mode: "sync_on_close".into(),
        lifecycle_state: "ready".into(),
        persistence_status: "unavailable".into(),
        quota_max_bytes: Some(10 * 1024 * 1024 * 1024),
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_workspace_leases_single_writer_fencing_and_clock_expiry_takeover() {
    let Some((store, schema)) = setup_isolated_pg().await else {
        return;
    };
    let ws_store = store.workspace_store();
    let created = ws_store
        .create_workspace(durable_input(
            "tenant-a", "proj-1", "ws-1", "user-1", "private",
        ))
        .await
        .expect("create workspace");
    assert!(created
        .cube_volume_id
        .as_deref()
        .unwrap()
        .starts_with("ws-"));

    // Pod A acquires lease (epoch 1).
    let acq_a = ws_store
        .acquire_lease("tenant-a", "proj-1", "ws-1", "pod-a:s1:t1", 5_000)
        .await
        .expect("acquire a");
    let epoch_a = match acq_a {
        PgWorkspaceLeaseAcquireOutcome::Acquired {
            lease_epoch,
            took_over_expired,
            dirty_exec_in_flight,
            ..
        } => {
            assert_eq!(lease_epoch, 1);
            assert!(!took_over_expired);
            assert!(!dirty_exec_in_flight);
            lease_epoch
        }
        other => panic!("expected Acquired, got {other:?}"),
    };

    // Contender Pod B MUST be rejected while Pod A's lease is live (409 WORKSPACE_LEASE_HELD).
    let held_b = ws_store
        .acquire_lease("tenant-a", "proj-1", "ws-1", "pod-b:s2:t1", 5_000)
        .await
        .expect("contend b");
    assert!(matches!(
        held_b,
        PgWorkspaceLeaseAcquireOutcome::Held { ref owner, .. } if owner == "pod-a:s1:t1"
    ));

    // Renew with valid (owner, epoch) succeeds; wrong epoch or wrong owner returns None.
    assert!(ws_store
        .renew_lease("tenant-a", "proj-1", "ws-1", "pod-a:s1:t1", epoch_a, 200)
        .await
        .unwrap()
        .is_some());
    assert!(ws_store
        .renew_lease(
            "tenant-a",
            "proj-1",
            "ws-1",
            "pod-a:s1:t1",
            epoch_a + 99,
            200
        )
        .await
        .unwrap()
        .is_none());
    assert!(ws_store
        .set_dirty_exec("tenant-a", "proj-1", "ws-1", "pod-a:s1:t1", epoch_a, true)
        .await
        .unwrap());

    // Wait for PG clock_timestamp() lease expiry (> 200ms).
    tokio::time::sleep(std::time::Duration::from_millis(320)).await;

    // Pod B takes over expired lease; epoch increments and dirty_exec_in_flight is surfaced.
    let acq_b = ws_store
        .acquire_lease("tenant-a", "proj-1", "ws-1", "pod-b:s2:t2", 5_000)
        .await
        .expect("takeover b");
    let epoch_b = match acq_b {
        PgWorkspaceLeaseAcquireOutcome::Acquired {
            lease_epoch,
            took_over_expired,
            dirty_exec_in_flight,
            ..
        } => {
            assert_eq!(lease_epoch, 2);
            assert!(took_over_expired);
            assert!(dirty_exec_in_flight);
            lease_epoch
        }
        other => panic!("expected Acquired takeover, got {other:?}"),
    };

    // Stale Pod A renew and release are strictly rejected.
    assert!(ws_store
        .renew_lease("tenant-a", "proj-1", "ws-1", "pod-a:s1:t1", epoch_a, 5_000)
        .await
        .unwrap()
        .is_none());
    assert!(!ws_store
        .release_lease("tenant-a", "proj-1", "ws-1", "pod-a:s1:t1", epoch_a)
        .await
        .unwrap());

    // M2: same lease_owner restarting after lease expiry still triggers took_over_expired=true.
    assert!(ws_store
        .renew_lease("tenant-a", "proj-1", "ws-1", "pod-b:s2:t2", epoch_b, 150)
        .await
        .unwrap()
        .is_some());
    assert!(ws_store
        .set_dirty_exec("tenant-a", "proj-1", "ws-1", "pod-b:s2:t2", epoch_b, true)
        .await
        .unwrap());
    tokio::time::sleep(std::time::Duration::from_millis(240)).await;
    let same_pod_restart = ws_store
        .acquire_lease("tenant-a", "proj-1", "ws-1", "pod-b:s2:t2", 5_000)
        .await
        .expect("same-pod restart takeover");
    let epoch_b2 = match same_pod_restart {
        PgWorkspaceLeaseAcquireOutcome::Acquired {
            lease_epoch,
            took_over_expired,
            dirty_exec_in_flight,
            ..
        } => {
            assert_eq!(lease_epoch, 3);
            assert!(
                took_over_expired,
                "same-Pod expired lease must trigger crash recovery"
            );
            assert!(dirty_exec_in_flight);
            lease_epoch
        }
        other => panic!("expected Acquired same-Pod restart takeover, got {other:?}"),
    };

    // Live Pod B release succeeds.
    assert!(ws_store
        .release_lease("tenant-a", "proj-1", "ws-1", "pod-b:s2:t2", epoch_b2)
        .await
        .unwrap());

    teardown(&store, &schema).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_workspace_tx_intent_commit_reconciling_and_admin_recovery() {
    let Some((store, schema)) = setup_isolated_pg().await else {
        return;
    };
    let ws_store = store.workspace_store();
    ws_store
        .create_workspace(durable_input(
            "tenant-a", "proj-1", "ws-tx", "user-1", "private",
        ))
        .await
        .unwrap();

    let PgWorkspaceLeaseAcquireOutcome::Acquired {
        lease_epoch: e1, ..
    } = ws_store
        .acquire_lease("tenant-a", "proj-1", "ws-tx", "pod-a", 10_000)
        .await
        .unwrap()
    else {
        panic!("expected acquired");
    };

    // TX-Intent records pending intent; duplicate TX-Intent fails closed with WORKSPACE_RECONCILING.
    ws_store
        .tx_record_create_intent("tenant-a", "proj-1", "ws-tx", "pod-a", e1, "intent-1")
        .await
        .unwrap();
    // C1: Healthy in-flight TX-Intent under a live lease MUST NOT appear in list_reconciling_workspaces!
    assert!(
        ws_store.list_reconciling_workspaces(20).await.unwrap().is_empty(),
        "healthy in-flight TX-Intent with live lease must never be returned for background reconciliation"
    );
    // C1: Unowned background reconciler MUST NOT clear a healthy live-lease TX-Intent!
    assert!(!ws_store
        .tx_complete_reconcile_condition_a(PgCompleteReconcileInput {
            tenant_id: "tenant-a".into(),
            project_id: "proj-1".into(),
            workspace_id: "ws-tx".into(),
            expected_intent_id: Some("intent-1".into()),
            caller_lease_owner: None,
            caller_lease_epoch: None,
            preserve_interrupted: false,
        })
        .await
        .unwrap());
    let dup = ws_store
        .tx_record_create_intent("tenant-a", "proj-1", "ws-tx", "pod-a", e1, "intent-2")
        .await
        .unwrap_err();
    assert!(dup.to_string().contains("WORKSPACE_RECONCILING"));

    // TX-Commit with mismatched intent fails; matching intent attaches sandbox and clears pending.
    assert!(ws_store
        .tx_commit_sandbox_attach(PgCommitSandboxAttach {
            tenant_id: "tenant-a".into(),
            project_id: "proj-1".into(),
            workspace_id: "ws-tx".into(),
            lease_owner: "pod-a".into(),
            lease_epoch: e1,
            intent_id: "wrong-intent".into(),
            sandbox_id: "sbx-1".into(),
            sandbox_state: "running".into(),
            sandbox_backend: Some("cubestor".into()),
        })
        .await
        .is_err());

    ws_store
        .tx_commit_sandbox_attach(PgCommitSandboxAttach {
            tenant_id: "tenant-a".into(),
            project_id: "proj-1".into(),
            workspace_id: "ws-tx".into(),
            lease_owner: "pod-a".into(),
            lease_epoch: e1,
            intent_id: "intent-1".into(),
            sandbox_id: "sbx-1".into(),
            sandbox_state: "running".into(),
            sandbox_backend: Some("cubestor".into()),
        })
        .await
        .unwrap();

    // C1: Stale tx_complete_reconcile_condition_a(Some("intent-1")) after TX-Commit returns Ok(false)
    // and leaves the newly attached active_sandbox_id intact!
    assert!(!ws_store
        .tx_complete_reconcile_condition_a(PgCompleteReconcileInput {
            tenant_id: "tenant-a".into(),
            project_id: "proj-1".into(),
            workspace_id: "ws-tx".into(),
            expected_intent_id: Some("intent-1".into()),
            caller_lease_owner: None,
            caller_lease_epoch: None,
            preserve_interrupted: false,
        })
        .await
        .unwrap());

    let attached = ws_store
        .get_workspace("tenant-a", "proj-1", "ws-tx")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(attached.lifecycle_state, "attached");
    assert_eq!(attached.active_sandbox_id.as_deref(), Some("sbx-1"));
    assert!(attached.pending_create_intent_id.is_none());

    // Enter reconciling with pending intent-2 intact; new RW create must be blocked.
    ws_store
        .tx_record_create_intent("tenant-a", "proj-1", "ws-tx", "pod-a", e1, "intent-2")
        .await
        .unwrap();
    assert!(ws_store
        .tx_mark_reconciling(PgMarkReconcilingInput {
            tenant_id: "tenant-a".into(),
            project_id: "proj-1".into(),
            workspace_id: "ws-tx".into(),
            expected_intent_id: Some("intent-2".into()),
            caller_lease_owner: Some("pod-a".into()),
            caller_lease_epoch: Some(e1),
        })
        .await
        .unwrap());
    let rec_list = ws_store.list_reconciling_workspaces(20).await.unwrap();
    assert_eq!(rec_list.len(), 1);
    assert_eq!(rec_list[0].workspace.lifecycle_state, "reconciling");
    assert_eq!(
        rec_list[0].workspace.pending_create_intent_id.as_deref(),
        Some("intent-2")
    );
    assert_eq!(rec_list[0].lease_epoch, e1);

    let blocked = ws_store
        .tx_record_create_intent("tenant-a", "proj-1", "ws-tx", "pod-a", e1, "intent-3")
        .await
        .unwrap_err();
    assert!(blocked.to_string().contains("WORKSPACE_RECONCILING"));

    // Condition A recovery with wrong expected_intent_id or unleased caller returns Ok(false);
    // leased matching caller clears cleanly.
    assert!(ws_store
        .set_dirty_exec("tenant-a", "proj-1", "ws-tx", "pod-a", e1, true)
        .await
        .unwrap());
    assert!(!ws_store
        .tx_complete_reconcile_condition_a(PgCompleteReconcileInput {
            tenant_id: "tenant-a".into(),
            project_id: "proj-1".into(),
            workspace_id: "ws-tx".into(),
            expected_intent_id: Some("stale-intent".into()),
            caller_lease_owner: Some("pod-a".into()),
            caller_lease_epoch: Some(e1),
            preserve_interrupted: false,
        })
        .await
        .unwrap());
    assert!(!ws_store
        .tx_complete_reconcile_condition_a(PgCompleteReconcileInput {
            tenant_id: "tenant-a".into(),
            project_id: "proj-1".into(),
            workspace_id: "ws-tx".into(),
            expected_intent_id: Some("intent-2".into()),
            caller_lease_owner: None,
            caller_lease_epoch: None,
            preserve_interrupted: false,
        })
        .await
        .unwrap());
    assert!(ws_store
        .tx_complete_reconcile_condition_a(PgCompleteReconcileInput {
            tenant_id: "tenant-a".into(),
            project_id: "proj-1".into(),
            workspace_id: "ws-tx".into(),
            expected_intent_id: Some("intent-2".into()),
            caller_lease_owner: Some("pod-a".into()),
            caller_lease_epoch: Some(e1),
            preserve_interrupted: false,
        })
        .await
        .unwrap());
    let after_cond_a = ws_store
        .get_workspace("tenant-a", "proj-1", "ws-tx")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after_cond_a.lifecycle_state, "ready");
    assert_eq!(after_cond_a.persistence_status, "interrupted");
    assert!(after_cond_a.pending_create_intent_id.is_none());
    assert!(after_cond_a.active_sandbox_id.is_none());

    // Audited admin recovery rejects live leases and mismatched intents fail-closed,
    // then succeeds once lease is released and intent matches.
    ws_store
        .tx_record_create_intent("tenant-a", "proj-1", "ws-tx", "pod-a", e1, "intent-admin")
        .await
        .unwrap();
    assert!(ws_store
        .tx_mark_reconciling(PgMarkReconcilingInput {
            tenant_id: "tenant-a".into(),
            project_id: "proj-1".into(),
            workspace_id: "ws-tx".into(),
            expected_intent_id: Some("intent-admin".into()),
            caller_lease_owner: Some("pod-a".into()),
            caller_lease_epoch: Some(e1),
        })
        .await
        .unwrap());
    // Live non-expired lease held -> MUST refuse recovery (Ok(false)).
    assert!(!ws_store
        .tx_admin_recover_reconciling("tenant-a", "proj-1", "ws-tx", Some("intent-admin"))
        .await
        .unwrap());
    assert!(ws_store
        .release_lease("tenant-a", "proj-1", "ws-tx", "pod-a", e1)
        .await
        .unwrap());
    // Mismatched expected_intent_id -> MUST refuse recovery (Ok(false)).
    assert!(!ws_store
        .tx_admin_recover_reconciling("tenant-a", "proj-1", "ws-tx", Some("intent-stale"))
        .await
        .unwrap());
    // Exact intent + no live lease -> succeeds and moves to ready.
    assert!(ws_store
        .tx_admin_recover_reconciling("tenant-a", "proj-1", "ws-tx", Some("intent-admin"))
        .await
        .unwrap());
    let recovered = ws_store
        .get_workspace("tenant-a", "proj-1", "ws-tx")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered.lifecycle_state, "ready");
    assert!(recovered.pending_create_intent_id.is_none());

    // Re-acquire lease to verify persistence status RFC 0002 §3.4 fail-closed rules.
    let e2 = match ws_store
        .acquire_lease("tenant-a", "proj-1", "ws-tx", "pod-a", 10_000)
        .await
        .unwrap()
    {
        PgWorkspaceLeaseAcquireOutcome::Acquired { lease_epoch, .. } => lease_epoch,
        other => panic!("expected acquire, got {other:?}"),
    };
    assert!(ws_store
        .update_workspace_persistence_status(PgPersistenceStatusUpdate {
            tenant_id: "tenant-a".into(),
            project_id: "proj-1".into(),
            workspace_id: "ws-tx".into(),
            lease_owner: "pod-a".into(),
            lease_epoch: e2,
            persistence_status: "durable_confirmed".into(),
            active_pause_snapshot_id: Some("psnap-1".into()),
            active_pause_remote_status: Some("inprogress".into()),
            flushed_on_unmount: false,
        })
        .await
        .is_err());

    // Transitioning to 'deleting' while an intent is active MUST forbid admin recovery!
    ws_store
        .tx_record_create_intent("tenant-a", "proj-1", "ws-tx", "pod-a", e2, "intent-del")
        .await
        .unwrap();
    assert!(ws_store
        .release_lease("tenant-a", "proj-1", "ws-tx", "pod-a", e2)
        .await
        .unwrap());
    let vol_id = recovered.cube_volume_id.as_deref().unwrap();
    assert!(ws_store
        .mark_deleting_and_enqueue_volume_gc("tenant-a", "proj-1", "ws-tx", vol_id, "user_delete")
        .await
        .unwrap());
    assert!(!ws_store
        .tx_admin_recover_reconciling("tenant-a", "proj-1", "ws-tx", Some("intent-del"))
        .await
        .unwrap());

    teardown(&store, &schema).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_workspace_snapshots_versions_gc_and_cross_tenant_acl_isolation() {
    let Some((store, schema)) = setup_isolated_pg().await else {
        return;
    };
    let ws_store = store.workspace_store();

    let priv_ws = ws_store
        .create_workspace(durable_input(
            "tenant-a", "proj-1", "ws-priv", "alice", "private",
        ))
        .await
        .unwrap();
    let shared_ws = ws_store
        .create_workspace(durable_input(
            "tenant-a",
            "proj-1",
            "ws-shared",
            "alice",
            "project_shared",
        ))
        .await
        .unwrap();

    // Cross-tenant & private vs project_shared ACL isolation.
    let alice = PgWorkspaceActor {
        tenant_id: "tenant-a".into(),
        project_id: "proj-1".into(),
        user_id: "alice".into(),
        is_project_member: true,
        is_superadmin: false,
    };
    let bob_same_tenant = PgWorkspaceActor {
        tenant_id: "tenant-a".into(),
        project_id: "proj-1".into(),
        user_id: "bob".into(),
        is_project_member: true,
        is_superadmin: false,
    };
    let eve_other_tenant = PgWorkspaceActor {
        tenant_id: "tenant-b".into(),
        project_id: "proj-1".into(),
        user_id: "alice".into(),
        is_project_member: true,
        is_superadmin: true,
    };

    assert!(ws_store
        .get_workspace_authorized(&alice, "ws-priv")
        .await
        .unwrap()
        .is_some());
    assert!(ws_store
        .get_workspace_authorized(&bob_same_tenant, "ws-priv")
        .await
        .unwrap()
        .is_none());
    assert!(ws_store
        .get_workspace_authorized(&bob_same_tenant, "ws-shared")
        .await
        .unwrap()
        .is_some());
    assert!(ws_store
        .get_workspace_authorized(&eve_other_tenant, "ws-shared")
        .await
        .unwrap()
        .is_none());

    // I2: User B creates > limit newer private workspaces; User A must still see older workspaces.
    for idx in 0..4 {
        ws_store
            .create_workspace(durable_input(
                "tenant-a",
                "proj-1",
                &format!("ws-bob-priv-{idx}"),
                "bob",
                "private",
            ))
            .await
            .unwrap();
    }
    let alice_listed = ws_store.list_workspaces_for_actor(&alice, 2).await.unwrap();
    assert_eq!(
        alice_listed.len(),
        2,
        "SQL ACL pushdown must not let bob's private rows push alice out of LIMIT"
    );
    assert!(alice_listed.iter().any(|w| w.workspace_id == "ws-priv"));
    assert!(alice_listed.iter().any(|w| w.workspace_id == "ws-shared"));

    // I3: Reject raw client cube_volume_id, cross-tenant prefix, and ephemeral cube_volume_id.
    let mut bad_raw = durable_input("tenant-a", "proj-1", "ws-bad-raw", "alice", "private");
    bad_raw.cube_volume_id = Some("raw-user-vol".into());
    assert!(ws_store.create_workspace(bad_raw).await.is_err());

    let mut bad_cross = durable_input("tenant-a", "proj-1", "ws-bad-cross", "alice", "private");
    bad_cross.cube_volume_id = Some(generate_cube_volume_id("tenant-b"));
    assert!(ws_store.create_workspace(bad_cross).await.is_err());

    let mut bad_ephem = durable_input("tenant-a", "proj-1", "ws-bad-ephem", "alice", "private");
    bad_ephem.persistence_mode = "ephemeral_local_dev".into();
    bad_ephem.cube_volume_id = Some(generate_cube_volume_id("tenant-a"));
    assert!(ws_store.create_workspace(bad_ephem).await.is_err());

    // M1: claim_initial_session_binding first writer wins; second returns (winner, false).
    let (b1, claimed1) = ws_store
        .claim_initial_session_binding(
            "tenant-a",
            "proj-1",
            "sess-race",
            "ws-priv",
            "read_write",
            "idle",
        )
        .await
        .unwrap();
    assert!(claimed1);
    assert_eq!(b1.workspace_id, "ws-priv");
    let (b2, claimed2) = ws_store
        .claim_initial_session_binding(
            "tenant-a",
            "proj-1",
            "sess-race",
            "ws-shared",
            "read_write",
            "idle",
        )
        .await
        .unwrap();
    assert!(!claimed2);
    assert_eq!(b2.workspace_id, "ws-priv");

    // I5: confirm_volume_deleted with no matching GC queue row returns Ok(false) and leaves ws intact.
    assert!(!ws_store
        .confirm_volume_deleted("tenant-a", "proj-1", "ws-priv", "ws-missing-vol")
        .await
        .unwrap());
    assert_eq!(
        ws_store
            .get_workspace("tenant-a", "proj-1", "ws-priv")
            .await
            .unwrap()
            .unwrap()
            .lifecycle_state,
        "ready"
    );

    // VM snapshot DB CHECK (covers_external_volume = FALSE) MUST reject TRUE.
    let bad_snap = sqlx::query(
        "INSERT INTO workspace_vm_snapshots (
            tenant_id, project_id, workspace_id, vm_snapshot_id, mode,
            attached_volume_ids_json, covers_external_volume, created_at_ms
         ) VALUES ('tenant-a', 'proj-1', 'ws-priv', 'snap-illegal', 'full', '[]'::jsonb, TRUE, 1000)",
    )
    .execute(store.pool())
    .await;
    assert!(
        bad_snap.is_err(),
        "DB CHECK (covers_external_volume = FALSE) must reject TRUE"
    );

    // Valid VM snapshot + separate volume version coexist independently.
    let snap = ws_store
        .record_vm_snapshot(PgRecordVmSnapshot {
            tenant_id: "tenant-a".into(),
            project_id: "proj-1".into(),
            workspace_id: "ws-priv".into(),
            vm_snapshot_id: "snap-1".into(),
            mode: "full".into(),
            backend: Some("cubestor".into()),
            remote_status: Some("inprogress".into()),
            attached_volume_ids_json: json!([priv_ws.cube_volume_id]),
            expires_at_ms: None,
            created_by_user_id: Some("alice".into()),
        })
        .await
        .unwrap();
    assert!(!snap.covers_external_volume);
    assert!(ws_store
        .update_vm_snapshot_remote_status("tenant-a", "proj-1", "ws-priv", "snap-1", "ready")
        .await
        .unwrap());
    let snaps = ws_store
        .list_vm_snapshots("tenant-a", "proj-1", "ws-priv")
        .await
        .unwrap();
    assert_eq!(snaps.len(), 1);
    assert_eq!(snaps[0].remote_status.as_deref(), Some("ready"));

    let ver = ws_store
        .record_volume_version(PgRecordVolumeVersion {
            tenant_id: "tenant-a".into(),
            project_id: "proj-1".into(),
            workspace_id: "ws-priv".into(),
            version_id: "ver-1".into(),
            version_kind: "git_commit".into(),
            ref_value: "abc123def456".into(),
            verified_durable: true,
            summary_json: Some(json!({"message": "initial commit"})),
            created_by_user_id: Some("alice".into()),
        })
        .await
        .unwrap();
    assert_eq!(ver.version_kind, "git_commit");
    assert_eq!(
        ws_store
            .list_volume_versions("tenant-a", "proj-1", "ws-priv")
            .await
            .unwrap()
            .len(),
        1
    );

    // Volume GC lifecycle: enqueue -> record failed attempt -> confirm_volume_deleted -> lifecycle=deleted.
    let vol_id = shared_ws.cube_volume_id.unwrap();
    assert!(ws_store
        .mark_deleting_and_enqueue_volume_gc(
            "tenant-a",
            "proj-1",
            "ws-shared",
            &vol_id,
            "user_delete",
        )
        .await
        .unwrap());
    // Deleting workspace refuses new leases.
    assert!(ws_store
        .acquire_lease("tenant-a", "proj-1", "ws-shared", "pod-a", 5_000)
        .await
        .is_err());
    assert!(ws_store
        .record_volume_gc_attempt(
            "tenant-a",
            "proj-1",
            "ws-shared",
            &vol_id,
            Some("409 VolumeInUse"),
        )
        .await
        .unwrap());
    let pending = ws_store.list_pending_volume_gc(10).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].attempt_count, 1);
    assert_eq!(pending[0].last_error.as_deref(), Some("409 VolumeInUse"));

    assert!(ws_store
        .confirm_volume_deleted("tenant-a", "proj-1", "ws-shared", &vol_id)
        .await
        .unwrap());
    assert!(ws_store
        .list_pending_volume_gc(10)
        .await
        .unwrap()
        .is_empty());
    let deleted_ws = ws_store
        .get_workspace("tenant-a", "proj-1", "ws-shared")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(deleted_ws.lifecycle_state, "deleted");

    // Re-applying 0019 SQL directly is strictly idempotent.
    store
        .pool()
        .execute(MIGRATION_0019_SQL)
        .await
        .expect("migration 0019 must be idempotent");

    teardown(&store, &schema).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_volume_gc_queue_prioritizes_fresh_and_rotates_failed_entries_without_starvation() {
    let Some((store, schema)) = setup_isolated_pg().await else {
        return;
    };
    let ws_store = store.workspace_store();

    let create_and_enqueue = |ws_id: &'static str| {
        let ws_store = ws_store.clone();
        async move {
            let created = ws_store
                .create_workspace(durable_input(
                    "tenant-gc",
                    "proj-gc",
                    ws_id,
                    "owner-1",
                    "private",
                ))
                .await
                .expect("create workspace");
            let vol = created.cube_volume_id.expect("auto-generated volume id");
            assert!(ws_store
                .mark_deleting_and_enqueue_volume_gc(
                    "tenant-gc",
                    "proj-gc",
                    ws_id,
                    &vol,
                    "user_delete",
                )
                .await
                .unwrap());
            vol
        }
    };

    let vol1 = create_and_enqueue("ws-gc-1").await;
    let vol2 = create_and_enqueue("ws-gc-2").await;
    let vol3 = create_and_enqueue("ws-gc-3").await;

    // Simulate a small batch cap (limit=2) where the two oldest entries fail deletion.
    let batch1 = ws_store.list_pending_volume_gc(2).await.unwrap();
    assert_eq!(batch1.len(), 2);
    for row in &batch1 {
        assert!(ws_store
            .record_volume_gc_attempt(
                &row.tenant_id,
                &row.project_id,
                &row.workspace_id,
                &row.cube_volume_id,
                Some("provider 500"),
            )
            .await
            .unwrap());
    }

    // Next batch with limit=2 MUST pick the never-attempted 3rd entry FIRST instead of
    // re-fetching the two failing older entries forever.
    let batch2 = ws_store.list_pending_volume_gc(2).await.unwrap();
    assert_eq!(batch2.len(), 2);
    let first_two_ids: std::collections::BTreeSet<&str> =
        batch1.iter().map(|r| r.workspace_id.as_str()).collect();
    assert!(
        !first_two_ids.contains(batch2[0].workspace_id.as_str()),
        "never-attempted volume must sort ahead of failed entries, got {:?}",
        batch2.iter().map(|r| &r.workspace_id).collect::<Vec<_>>()
    );
    assert_eq!(batch2[0].attempt_count, 0);
    assert_eq!(batch2[0].last_attempt_ms, None);

    // Fail the 3rd entry once and fail one of the earlier entries a 2nd time; the lower-attempt
    // entry must sort ahead of the higher-attempt entry even within the same millisecond.
    assert!(ws_store
        .record_volume_gc_attempt(
            &batch2[0].tenant_id,
            &batch2[0].project_id,
            &batch2[0].workspace_id,
            &batch2[0].cube_volume_id,
            Some("provider 500"),
        )
        .await
        .unwrap());
    assert!(ws_store
        .record_volume_gc_attempt(
            &batch1[0].tenant_id,
            &batch1[0].project_id,
            &batch1[0].workspace_id,
            &batch1[0].cube_volume_id,
            Some("provider 500 again"),
        )
        .await
        .unwrap());

    let batch3 = ws_store.list_pending_volume_gc(3).await.unwrap();
    assert_eq!(batch3.len(), 3);
    assert_eq!(
        batch3[2].workspace_id, batch1[0].workspace_id,
        "entry with 2 failed attempts (10s backoff) must sort behind 1-attempt entries (5s backoff)"
    );
    assert_eq!(batch3[2].attempt_count, 2);

    // Clean up all three volumes to verify confirm_volume_deleted works across all rows.
    for (ws_id, vol) in [("ws-gc-1", vol1), ("ws-gc-2", vol2), ("ws-gc-3", vol3)] {
        assert!(ws_store
            .confirm_volume_deleted("tenant-gc", "proj-gc", ws_id, &vol)
            .await
            .unwrap());
    }
    assert!(ws_store
        .list_pending_volume_gc(10)
        .await
        .unwrap()
        .is_empty());

    teardown(&store, &schema).await;
}
