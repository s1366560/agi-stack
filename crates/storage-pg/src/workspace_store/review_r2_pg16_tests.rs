//! Unit tests + live PostgreSQL 16 regression tests for PR-5A Review Round 2 findings:
//! - NEW-C3: `tx_commit_sandbox_attach` rejects `'deleting'`/`'reconciling'`; `confirm_volume_deleted`
//!   locks `(agent_workspaces, workspace_leases)` first and requires `'deleting'`.
//! - NEW-I1: `tx_complete_reconcile_condition_a` enforces exact `expected_intent_id` (including `None`)
//!   and `(caller_lease_owner, caller_lease_epoch)` live fencing (blocking ABA & stale-epoch bypass).
//! - NEW-M2: `tx_mark_reconciling` enforces exact `expected_intent_id` (including `None`) and
//!   `(caller_lease_owner, caller_lease_epoch)` fencing.

use super::tests::{setup_isolated_pg, teardown};
use super::{
    generate_cube_volume_id, validate_cube_volume_id, PgCommitSandboxAttach,
    PgCompleteReconcileInput, PgCreateWorkspaceInput, PgMarkReconcilingInput,
    PgWorkspaceLeaseAcquireOutcome,
};
use crate::{MIGRATION_0019_SQL, MIN_REQUIRED_MIGRATION_VERSION};

#[test]
fn generate_cube_volume_id_is_scoped_unguessable_and_valid_cube_ident() {
    let v1 = generate_cube_volume_id("tenant-alpha");
    let v2 = generate_cube_volume_id("tenant-alpha");
    let v_other = generate_cube_volume_id("tenant-beta");

    assert_eq!(v1.len(), 3 + 12 + 1 + 32);
    assert!(v1.starts_with("ws-"));
    assert_eq!(
        &v1[..16],
        &v2[..16],
        "same tenant shares deterministic hash prefix"
    );
    assert_ne!(v1, v2, "random UUIDv4 suffix must differ across calls");
    assert_ne!(
        &v1[..16],
        &v_other[..16],
        "distinct tenants must produce distinct hash prefixes"
    );
    assert!(
        v1.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "cube_volume_id must match ^[a-zA-Z0-9_-]{{1,128}}$"
    );
    assert_eq!(validate_cube_volume_id("tenant-alpha", &v1).unwrap(), v1);
    // Reject cross-tenant, raw client input, empty suffix, and illegal chars (I3).
    assert!(validate_cube_volume_id("tenant-alpha", &v_other).is_err());
    assert!(validate_cube_volume_id("tenant-alpha", "raw-client-vol").is_err());
    assert!(validate_cube_volume_id("tenant-alpha", &v1[..16]).is_err());
    assert!(validate_cube_volume_id("tenant-alpha", &format!("{v1}/escape")).is_err());
}

#[test]
fn migration_0019_is_strictly_expand_only_and_defines_all_six_tables() {
    const { assert!(MIN_REQUIRED_MIGRATION_VERSION >= 19) };
    for forbidden in ["DROP TABLE", "DROP COLUMN", "ALTER TABLE", "TRUNCATE"] {
        assert!(
            !MIGRATION_0019_SQL.to_ascii_uppercase().contains(forbidden),
            "migration 0019 must be strictly expand-only, found '{forbidden}'"
        );
    }
    for required in [
        "CREATE TABLE IF NOT EXISTS agent_workspaces",
        "CREATE TABLE IF NOT EXISTS workspace_leases",
        "CREATE TABLE IF NOT EXISTS workspace_session_bindings",
        "CREATE TABLE IF NOT EXISTS workspace_vm_snapshots",
        "CREATE TABLE IF NOT EXISTS workspace_volume_versions",
        "CREATE TABLE IF NOT EXISTS workspace_volume_gc_queue",
        "CHECK (covers_external_volume = FALSE)",
        "idx_agent_workspaces_lifecycle",
        "idx_agent_workspaces_active_sandbox",
        "idx_workspace_session_bindings_ws",
        "idx_workspace_volume_gc_queue_enqueued",
    ] {
        assert!(
            MIGRATION_0019_SQL.contains(required),
            "migration 0019 missing required clause: {required}"
        );
    }
    let ddl_only: String = MIGRATION_0019_SQL
        .lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    // Security invariant: never store plaintext tokens or API keys in workspace tables.
    for secret_col in ["envd_access_token", "cube_api_key", "access_token"] {
        assert!(
            !ddl_only.to_ascii_lowercase().contains(secret_col),
            "migration 0019 must never add plaintext secret column '{secret_col}'"
        );
    }
}

fn new_ws_input(workspace_id: &str) -> PgCreateWorkspaceInput {
    PgCreateWorkspaceInput {
        tenant_id: "tenant-r2".into(),
        project_id: "proj-r2".into(),
        workspace_id: workspace_id.into(),
        owner_user_id: "user-1".into(),
        name: format!("Workspace {workspace_id}"),
        visibility: "private".into(),
        provider_id: "cubesandbox".into(),
        persistence_mode: "durable_volume".into(),
        cube_volume_id: None,
        volume_driver: Some("juicefs".into()),
        mount_path: "/workspace".into(),
        writeback_mode: "sync_on_close".into(),
        lifecycle_state: "ready".into(),
        persistence_status: "unavailable".into(),
        quota_max_bytes: None,
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg16_r2_commit_rejects_deleting_and_reconciling_and_fences_aba_stale_epochs() {
    let Some((store, schema)) = setup_isolated_pg().await else {
        return;
    };
    let ws_store = store.workspace_store();

    // --- 1. NEW-C3(a): tx_commit_sandbox_attach rejects 'reconciling' and 'deleting' ---
    let ws_rec = ws_store
        .create_workspace(new_ws_input("ws-c3-rec"))
        .await
        .unwrap();
    let PgWorkspaceLeaseAcquireOutcome::Acquired {
        lease_epoch: e1, ..
    } = ws_store
        .acquire_lease(
            "tenant-r2",
            "proj-r2",
            &ws_rec.workspace_id,
            "pod-a",
            30_000,
        )
        .await
        .unwrap()
    else {
        panic!("expected acquire");
    };
    ws_store
        .tx_record_create_intent(
            "tenant-r2",
            "proj-r2",
            &ws_rec.workspace_id,
            "pod-a",
            e1,
            "i-rec",
        )
        .await
        .unwrap();
    assert!(ws_store
        .tx_mark_reconciling(PgMarkReconcilingInput {
            tenant_id: "tenant-r2".into(),
            project_id: "proj-r2".into(),
            workspace_id: ws_rec.workspace_id.clone(),
            expected_intent_id: Some("i-rec".into()),
            caller_lease_owner: Some("pod-a".into()),
            caller_lease_epoch: Some(e1),
        })
        .await
        .unwrap());
    let rec_commit_err = ws_store
        .tx_commit_sandbox_attach(PgCommitSandboxAttach {
            tenant_id: "tenant-r2".into(),
            project_id: "proj-r2".into(),
            workspace_id: ws_rec.workspace_id.clone(),
            lease_owner: "pod-a".into(),
            lease_epoch: e1,
            intent_id: "i-rec".into(),
            sandbox_id: "sbx-should-fail".into(),
            sandbox_state: "running".into(),
            sandbox_backend: Some("cubestor".into()),
        })
        .await
        .unwrap_err();
    assert!(
        rec_commit_err.to_string().contains("WORKSPACE_RECONCILING"),
        "expected WORKSPACE_RECONCILING, got {rec_commit_err}"
    );

    let ws_del = ws_store
        .create_workspace(new_ws_input("ws-c3-del"))
        .await
        .unwrap();
    let del_vol = ws_del.cube_volume_id.clone().unwrap();
    let PgWorkspaceLeaseAcquireOutcome::Acquired {
        lease_epoch: e_del, ..
    } = ws_store
        .acquire_lease(
            "tenant-r2",
            "proj-r2",
            &ws_del.workspace_id,
            "pod-a",
            30_000,
        )
        .await
        .unwrap()
    else {
        panic!("expected acquire");
    };
    ws_store
        .tx_record_create_intent(
            "tenant-r2",
            "proj-r2",
            &ws_del.workspace_id,
            "pod-a",
            e_del,
            "i-del",
        )
        .await
        .unwrap();
    assert!(ws_store
        .mark_deleting_and_enqueue_volume_gc(
            "tenant-r2",
            "proj-r2",
            &ws_del.workspace_id,
            &del_vol,
            "user_delete",
        )
        .await
        .unwrap());
    let del_commit_err = ws_store
        .tx_commit_sandbox_attach(PgCommitSandboxAttach {
            tenant_id: "tenant-r2".into(),
            project_id: "proj-r2".into(),
            workspace_id: ws_del.workspace_id.clone(),
            lease_owner: "pod-a".into(),
            lease_epoch: e_del,
            intent_id: "i-del".into(),
            sandbox_id: "sbx-del-fail".into(),
            sandbox_state: "running".into(),
            sandbox_backend: Some("cubestor".into()),
        })
        .await
        .unwrap_err();
    assert!(
        del_commit_err.to_string().contains("WORKSPACE_DELETING"),
        "expected WORKSPACE_DELETING, got {del_commit_err}"
    );

    // --- 2. NEW-C3(b): confirm_volume_deleted locks workspace first and rejects non-deleting ---
    assert!(ws_store
        .confirm_volume_deleted("tenant-r2", "proj-r2", &ws_del.workspace_id, &del_vol)
        .await
        .unwrap());
    let deleted_row = ws_store
        .get_workspace("tenant-r2", "proj-r2", &ws_del.workspace_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(deleted_row.lifecycle_state, "deleted");
    // Second call returns Ok(false) cleanly.
    assert!(!ws_store
        .confirm_volume_deleted("tenant-r2", "proj-r2", &ws_del.workspace_id, &del_vol)
        .await
        .unwrap());

    // --- 3. NEW-I1: ABA (expected_intent_id = None vs live Some("intent-2")) & same-Pod stale epoch ---
    let ws_aba = ws_store
        .create_workspace(new_ws_input("ws-i1-aba"))
        .await
        .unwrap();
    let PgWorkspaceLeaseAcquireOutcome::Acquired {
        lease_epoch: ep1, ..
    } = ws_store
        .acquire_lease(
            "tenant-r2",
            "proj-r2",
            &ws_aba.workspace_id,
            "pod-same",
            100,
        )
        .await
        .unwrap()
    else {
        panic!("expected acquire ep1");
    };
    tokio::time::sleep(std::time::Duration::from_millis(160)).await;
    // Same Pod restarts and acquires ep2 > ep1, then records intent-2.
    let PgWorkspaceLeaseAcquireOutcome::Acquired {
        lease_epoch: ep2,
        took_over_expired,
        ..
    } = ws_store
        .acquire_lease(
            "tenant-r2",
            "proj-r2",
            &ws_aba.workspace_id,
            "pod-same",
            30_000,
        )
        .await
        .unwrap()
    else {
        panic!("expected acquire ep2");
    };
    assert!(took_over_expired);
    assert!(ep2 > ep1);
    ws_store
        .tx_record_create_intent(
            "tenant-r2",
            "proj-r2",
            &ws_aba.workspace_id,
            "pod-same",
            ep2,
            "intent-2",
        )
        .await
        .unwrap();

    // (a) Same-Pod stale epoch (ep1) MUST be rejected even with matching owner & intent!
    assert!(!ws_store
        .tx_complete_reconcile_condition_a(PgCompleteReconcileInput {
            tenant_id: "tenant-r2".into(),
            project_id: "proj-r2".into(),
            workspace_id: ws_aba.workspace_id.clone(),
            expected_intent_id: Some("intent-2".into()),
            caller_lease_owner: Some("pod-same".into()),
            caller_lease_epoch: Some(ep1),
            preserve_interrupted: false,
        })
        .await
        .unwrap());

    // (b) ABA: expected_intent_id = None MUST be rejected when DB holds Some("intent-2"),
    //     even from the live owner!
    assert!(!ws_store
        .tx_complete_reconcile_condition_a(PgCompleteReconcileInput {
            tenant_id: "tenant-r2".into(),
            project_id: "proj-r2".into(),
            workspace_id: ws_aba.workspace_id.clone(),
            expected_intent_id: None,
            caller_lease_owner: Some("pod-same".into()),
            caller_lease_epoch: Some(ep2),
            preserve_interrupted: false,
        })
        .await
        .unwrap());

    // --- 4. NEW-M2: tx_mark_reconciling rejects mismatched intent (including None) & stale epoch ---
    assert!(!ws_store
        .tx_mark_reconciling(PgMarkReconcilingInput {
            tenant_id: "tenant-r2".into(),
            project_id: "proj-r2".into(),
            workspace_id: ws_aba.workspace_id.clone(),
            expected_intent_id: None,
            caller_lease_owner: Some("pod-same".into()),
            caller_lease_epoch: Some(ep2),
        })
        .await
        .unwrap());
    assert!(!ws_store
        .tx_mark_reconciling(PgMarkReconcilingInput {
            tenant_id: "tenant-r2".into(),
            project_id: "proj-r2".into(),
            workspace_id: ws_aba.workspace_id.clone(),
            expected_intent_id: Some("intent-2".into()),
            caller_lease_owner: Some("pod-same".into()),
            caller_lease_epoch: Some(ep1),
        })
        .await
        .unwrap());
    // Workspace must remain uncorrupted with intent-2 intact!
    let still_healthy = ws_store
        .get_workspace("tenant-r2", "proj-r2", &ws_aba.workspace_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(still_healthy.lifecycle_state, "ready");
    assert_eq!(
        still_healthy.pending_create_intent_id.as_deref(),
        Some("intent-2")
    );

    // --- 5. NEW-M2: mark_workspace_deleted_no_volume enforces live lease fence & rejects unresolved intent ---
    let mut eph_input = new_ws_input("ws-m2-eph");
    eph_input.persistence_mode = "ephemeral_local_dev".into();
    eph_input.cube_volume_id = None;
    eph_input.volume_driver = None;
    let ws_eph = ws_store.create_workspace(eph_input).await.unwrap();
    let PgWorkspaceLeaseAcquireOutcome::Acquired {
        lease_epoch: ep_eph,
        ..
    } = ws_store
        .acquire_lease(
            "tenant-r2",
            "proj-r2",
            &ws_eph.workspace_id,
            "pod-del:op-del:nonce1",
            30_000,
        )
        .await
        .unwrap()
    else {
        panic!("expected acquire for ephemeral workspace");
    };
    // Stale/wrong lease owner or epoch MUST fail closed.
    assert!(ws_store
        .mark_workspace_deleted_no_volume(
            "tenant-r2",
            "proj-r2",
            &ws_eph.workspace_id,
            "pod-other",
            ep_eph,
        )
        .await
        .is_err());
    assert!(ws_store
        .mark_workspace_deleted_no_volume(
            "tenant-r2",
            "proj-r2",
            &ws_eph.workspace_id,
            "pod-del:op-del:nonce1",
            ep_eph + 99,
        )
        .await
        .is_err());
    // Unresolved pending_create_intent_id MUST fail closed even with matching live lease.
    ws_store
        .tx_record_create_intent(
            "tenant-r2",
            "proj-r2",
            &ws_eph.workspace_id,
            "pod-del:op-del:nonce1",
            ep_eph,
            "intent-eph-live",
        )
        .await
        .unwrap();
    let intent_err = ws_store
        .mark_workspace_deleted_no_volume(
            "tenant-r2",
            "proj-r2",
            &ws_eph.workspace_id,
            "pod-del:op-del:nonce1",
            ep_eph,
        )
        .await
        .unwrap_err();
    assert!(
        intent_err.to_string().contains("WORKSPACE_RECONCILING"),
        "expected WORKSPACE_RECONCILING, got {intent_err}"
    );
    // Once intent clears, matching live lease marks ephemeral workspace deleted cleanly.
    assert!(ws_store
        .tx_complete_reconcile_condition_a(PgCompleteReconcileInput {
            tenant_id: "tenant-r2".into(),
            project_id: "proj-r2".into(),
            workspace_id: ws_eph.workspace_id.clone(),
            expected_intent_id: Some("intent-eph-live".into()),
            caller_lease_owner: Some("pod-del:op-del:nonce1".into()),
            caller_lease_epoch: Some(ep_eph),
            preserve_interrupted: false,
        })
        .await
        .unwrap());
    assert!(ws_store
        .mark_workspace_deleted_no_volume(
            "tenant-r2",
            "proj-r2",
            &ws_eph.workspace_id,
            "pod-del:op-del:nonce1",
            ep_eph,
        )
        .await
        .unwrap());
    let eph_after = ws_store
        .get_workspace("tenant-r2", "proj-r2", &ws_eph.workspace_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(eph_after.lifecycle_state, "deleted");

    teardown(&store, &schema).await;
}
