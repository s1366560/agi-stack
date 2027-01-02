//! Live PostgreSQL 16 TDD tests for P2-4 hardening & `PgListener` disconnect semantics:
//! 1. PostgreSQL `clock_timestamp()` authority for task leases, replica liveness, and GC cutoffs.
//! 2. Automatic `gc_after_ms` stamping in `commit_desired_mutation` + `count_other_profile_references`.
//! 3. Safe `:policy:[` protection without unguarded `::jsonb` casts (corrupt row never breaks GC;
//!    valid compact and whitespace-formatted policy rows remain protected).
//! 4. `PgPluginSyncBroker::subscribe()` setting `eager_reconnect(false)` so `try_recv()` surfaces
//!    disconnects immediately instead of silently losing notifications.

use std::time::Duration;

use serde_json::json;

use super::desired::DEFAULT_ARTIFACT_GC_GRACE_MS;
use super::*;
use crate::PgStore;

const SHA_1: &str = "1010101010101010101010101010101010101010101010101010101010101010";
const SHA_2: &str = "2020202020202020202020202020202020202020202020202020202020202020";
const SHA_3: &str = "3030303030303030303030303030303030303030303030303030303030303030";

async fn connect_live_store() -> Option<PgStore> {
    let url = std::env::var("TEST_DATABASE_URL").ok()?;
    let store = PgStore::connect(&url, 12).await.expect("connect test pg");
    store.migrate().await.expect("run migrations");
    Some(store)
}

async fn seed_active_artifact(
    reg: &PgPluginRegistryStore,
    plugin_id: &str,
    version: &str,
    archive_sha256: &str,
    dir_sha256: &str,
) {
    let now = reg.server_now_ms().await.expect("server_now_ms");
    let res = reg
        .reserve_artifact_generation(&ReserveArtifactInput {
            archive_sha256: archive_sha256.into(),
            dir_sha256: dir_sha256.into(),
            plugin_id: plugin_id.into(),
            version: version.into(),
            schema_version: "2.1".into(),
            runtime_kind: "wasm_module".into(),
            parallel: true,
            signer_key_id: Some("official-key".into()),
            package_trust_json: json!({"trusted": true}),
            manifest_json: json!({"id": plugin_id, "version": version}),
            archive_bytes: 2048,
            now_ms: now,
        })
        .await
        .expect("reserve artifact");
    let gen = match res {
        ReserveArtifactOutcome::MustUpload { record, .. } => record.storage_generation,
        ReserveArtifactOutcome::AlreadyActive(record) => record.storage_generation,
    };
    reg.activate_artifact(archive_sha256, gen)
        .await
        .expect("activate artifact")
        .expect("active record");
}

#[tokio::test]
#[ignore = "requires isolated TEST_DATABASE_URL PostgreSQL instance"]
async fn pg_live_p2_4_clock_timestamp_authority_for_tasks_replicas_and_gc() {
    let Some(store) = connect_live_store().await else {
        return;
    };
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let proj = format!("proj_p24_clk_{suffix}");
    let reg = store.plugin_registry(&proj, "cloud", None).unwrap();

    let server_now = reg.server_now_ms().await.expect("server_now_ms");
    assert!(
        server_now > 1_700_000_000_000,
        "expected real PG epoch ms, got {server_now}"
    );

    // Enqueue task with bogus client timestamp; claim with 150ms TTL.
    let task_id = format!("task-clk-{suffix}");
    reg.enqueue_task(&EnqueuePluginTaskInput {
        task_id: task_id.clone(),
        batch_id: None,
        plugin_id: "agistack.clock-test".into(),
        operation: PluginTaskOperation::Install,
        idempotency_key: None,
        expected_patch_revision: None,
        request_json: json!({}),
        now_ms: 1_000,
    })
    .await
    .unwrap();

    let claimed = reg
        .claim_next_task("pod-a", 150, 3, 1_000)
        .await
        .unwrap()
        .expect("pod-a claims task");
    assert!(
        claimed.lease_expires_at_ms.unwrap() >= server_now,
        "task lease_expires_at_ms must use PG clock_timestamp(), not skewed client now_ms=1000"
    );

    // Even if pod-b passes a wildly future client clock, PG clock_timestamp() keeps pod-a's lease live.
    let premature = reg
        .claim_next_task("pod-b", 150, 3, 9_999_999_999_999)
        .await
        .unwrap();
    assert!(
        premature.is_none(),
        "skewed future client clock must NOT steal a lease still live on PG clock_timestamp()"
    );

    // Once real PG clock passes the 150ms TTL, pod-b takes over even with skewed client now_ms=0.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let takeover = reg
        .claim_next_task("pod-b", 5_000, 3, 0)
        .await
        .unwrap()
        .expect("pod-b reclaims after real PG clock expiry");
    assert_eq!(takeover.lease_epoch, 2);
    assert_eq!(takeover.claimed_by_replica.as_deref(), Some("pod-b"));

    // Replica liveness derives lease from PG clock + TTL and ignores skewed client read clocks.
    let rep = reg
        .upsert_replica_state(&UpsertReplicaStateInput {
            replica_id: "pod-clk".into(),
            boot_id: "boot-1".into(),
            host_version: "0.3.0".into(),
            applied_revision: 0,
            applied_trust_generation: 1,
            sync_phase: PluginSyncPhase::Synced,
            plugins_json: json!([]),
            last_error: None,
            last_sync_ms: 1_000,
            heartbeat_at_ms: 1_000,
            lease_expires_at_ms: 1_150, // 150ms TTL
        })
        .await
        .unwrap();
    assert!(
        rep.heartbeat_at_ms >= server_now && rep.lease_expires_at_ms >= server_now,
        "replica heartbeat and lease must be anchored to PG clock_timestamp()"
    );
    assert_eq!(
        reg.list_live_replicas(9_999_999_999_999)
            .await
            .unwrap()
            .len(),
        1,
        "replica must remain live under PG clock even when caller passes future client timestamp"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        reg.list_live_replicas(0).await.unwrap().is_empty(),
        "replica must expire under real PG clock even when caller passes past timestamp 0"
    );
    assert_eq!(reg.prune_expired_replicas(0).await.unwrap(), 1);
}

#[tokio::test]
#[ignore = "requires isolated TEST_DATABASE_URL PostgreSQL instance"]
async fn pg_live_p2_4_commit_desired_mutation_auto_stamps_gc_after_ms_and_counts_other_profiles() {
    let Some(store) = connect_live_store().await else {
        return;
    };
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let proj = format!("proj_p24_gc_{suffix}");
    let reg_a = store.plugin_registry(&proj, "cloud", None).unwrap();
    let reg_b = store.plugin_registry(&proj, "staging", None).unwrap();

    let dir_1 = format!("dir-1-{suffix}");
    let dir_2 = format!("dir-2-{suffix}");
    seed_active_artifact(&reg_a, "agistack.demo", "1.0.0", SHA_1, &dir_1).await;
    seed_active_artifact(&reg_a, "agistack.demo", "2.0.0", SHA_2, &dir_2).await;

    let now = reg_a.server_now_ms().await.unwrap();
    let make_pkg = |sha: &str, dir: &str, ver: &str| PluginDesiredPackageRecord {
        plugin_id: "agistack.demo".into(),
        installation_id: "inst-1".into(),
        parallel_revision: 1,
        current_archive_sha256: sha.into(),
        current_dir_sha256: dir.into(),
        current_version: ver.into(),
        previous_archive_sha256: None,
        previous_dir_sha256: None,
        previous_version: None,
        source: "market".into(),
        unavailable_optional_json: json!([]),
        updated_at_ms: now,
    };

    // Both profile "cloud" and profile "staging" reference SHA_1.
    reg_a
        .commit_desired_mutation(&DesiredStateMutation {
            expected_desired_revision: 0,
            now_ms: now,
            upsert_packages: vec![make_pkg(SHA_1, &dir_1, "1.0.0")],
            ..Default::default()
        })
        .await
        .unwrap();
    reg_b
        .commit_desired_mutation(&DesiredStateMutation {
            expected_desired_revision: 0,
            now_ms: now,
            upsert_packages: vec![make_pkg(SHA_1, &dir_1, "1.0.0")],
            ..Default::default()
        })
        .await
        .unwrap();

    assert_eq!(
        reg_a
            .count_other_profile_references("agistack.demo")
            .await
            .unwrap(),
        1
    );

    // Upgrade cloud profile from SHA_1 -> SHA_2 (no previous slot). Because staging still
    // references SHA_1, SHA_1 MUST NOT be stamped with gc_after_ms yet.
    reg_a
        .commit_desired_mutation(&DesiredStateMutation {
            expected_desired_revision: 1,
            now_ms: now,
            artifact_gc_grace_ms: Some(40),
            upsert_packages: vec![make_pkg(SHA_2, &dir_2, "2.0.0")],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        reg_a
            .get_artifact(SHA_1)
            .await
            .unwrap()
            .unwrap()
            .gc_after_ms,
        None,
        "artifact still referenced by another profile must not get gc_after_ms stamped"
    );

    // Now delete from staging profile -> SHA_1 has zero remaining desired references in project,
    // so commit_desired_mutation MUST auto-stamp gc_after_ms (~ now + 40ms).
    let before_retire = reg_b.server_now_ms().await.unwrap();
    reg_b
        .commit_desired_mutation(&DesiredStateMutation {
            expected_desired_revision: 1,
            now_ms: before_retire,
            artifact_gc_grace_ms: Some(40),
            delete_packages: vec!["agistack.demo".into()],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        reg_a
            .count_other_profile_references("agistack.demo")
            .await
            .unwrap(),
        0
    );
    let stamped_1 = reg_a
        .get_artifact(SHA_1)
        .await
        .unwrap()
        .unwrap()
        .gc_after_ms
        .expect("unreferenced retired SHA_1 must have gc_after_ms auto-stamped");
    assert!(stamped_1 >= before_retire && stamped_1 <= before_retire + 5_000);

    // After the 40ms grace elapses, Stage 1 GC picks up SHA_1 automatically with zero manual mark_gc_after.
    tokio::time::sleep(Duration::from_millis(80)).await;
    let staged = reg_a
        .stage_unreferenced_for_gc(StageGcOptions {
            now_ms: 0, // ignored in favor of PG clock_timestamp()
            staging_orphan_grace_ms: 60_000,
            limit: 10,
        })
        .await
        .unwrap();
    assert_eq!(staged.len(), 1);
    assert_eq!(staged[0].archive_sha256, SHA_1);

    // Default grace (None -> DEFAULT_ARTIFACT_GC_GRACE_MS = 24h) stamps ~24h ahead on uninstall.
    let before_uninstall = reg_a.server_now_ms().await.unwrap();
    reg_a
        .commit_desired_mutation(&DesiredStateMutation {
            expected_desired_revision: 2,
            now_ms: before_uninstall,
            delete_packages: vec!["agistack.demo".into()],
            ..Default::default()
        })
        .await
        .unwrap();
    let stamped_2 = reg_a
        .get_artifact(SHA_2)
        .await
        .unwrap()
        .unwrap()
        .gc_after_ms
        .expect("default grace gc_after_ms must be auto-stamped");
    assert!(
        stamped_2 >= before_uninstall + DEFAULT_ARTIFACT_GC_GRACE_MS - 5_000,
        "expected default 24h grace, got delta {}",
        stamped_2 - before_uninstall
    );
}

#[tokio::test]
#[ignore = "requires isolated TEST_DATABASE_URL PostgreSQL instance"]
async fn pg_live_p2_4_gc_skips_corrupt_policy_row_and_protects_valid_policy_rows() {
    let Some(store) = connect_live_store().await else {
        return;
    };
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let proj = format!("proj_p24_pol_{suffix}");
    let reg = store.plugin_registry(&proj, "cloud", None).unwrap();

    let dir_compact = format!("dir-compact-{suffix}");
    let dir_spaced = format!("dir-spaced-{suffix}");
    let dir_unref = format!("dir-unref-{suffix}");

    seed_active_artifact(&reg, "agistack.p1", "1.0.0", SHA_1, &dir_compact).await;
    seed_active_artifact(&reg, "agistack.p2", "1.0.0", SHA_2, &dir_spaced).await;
    seed_active_artifact(&reg, "agistack.p3", "1.0.0", SHA_3, &dir_unref).await;

    let past = reg.server_now_ms().await.unwrap() - 5_000;
    assert!(reg.mark_gc_after(SHA_1, past).await.unwrap());
    assert!(reg.mark_gc_after(SHA_2, past).await.unwrap());
    assert!(reg.mark_gc_after(SHA_3, past).await.unwrap());

    // Insert (a) a corrupt ':policy:[not-valid-json' row, (b) a valid compact scoped policy row,
    // and (c) a valid whitespace-padded global policy row.
    let corrupt_key = format!(":policy:[not-valid-json-{suffix}");
    let compact_key = format!(":policy:[\"agistack.p1\",\"{proj}\",\"{dir_compact}\"]");
    let spaced_key = format!(":policy:[ \"agistack.p2\" , null , \"{dir_spaced}\" ]");

    for key in [&corrupt_key, &compact_key, &spaced_key] {
        sqlx::query(
            "INSERT INTO plugin_journal_state (plugin_id, tenant, owner, rev, body)
             VALUES ($1, '', '', 1, 'open')
             ON CONFLICT (plugin_id, tenant, owner) DO UPDATE SET body = 'open'",
        )
        .bind(key)
        .execute(store.pool())
        .await
        .expect("insert policy journal state row");
    }

    let staged = reg
        .stage_unreferenced_for_gc(StageGcOptions {
            now_ms: 0,
            staging_orphan_grace_ms: 60_000,
            limit: 10,
        })
        .await
        .expect("corrupt :policy:[ row must NEVER break project GC");

    let staged_shas: Vec<&str> = staged.iter().map(|e| e.archive_sha256.as_str()).collect();
    assert_eq!(
        staged_shas,
        vec![SHA_3],
        "only unreferenced SHA_3 should stage; both compact and whitespace policy rows stay protected"
    );
    assert_eq!(
        reg.get_artifact(SHA_1).await.unwrap().unwrap().gc_state,
        PluginArtifactGcState::Active
    );
    assert_eq!(
        reg.get_artifact(SHA_2).await.unwrap().unwrap().gc_state,
        PluginArtifactGcState::Active
    );

    // Clean up global tenant='' test rows so unrelated tests don't see them.
    for key in [&corrupt_key, &compact_key, &spaced_key] {
        let _ = sqlx::query(
            "DELETE FROM plugin_journal_state WHERE tenant = '' AND owner = '' AND plugin_id = $1",
        )
        .bind(key)
        .execute(store.pool())
        .await;
    }
}

#[tokio::test]
#[ignore = "requires isolated TEST_DATABASE_URL PostgreSQL instance"]
async fn pg_live_p2_4_sync_broker_eager_reconnect_false_surfaces_disconnect_via_try_recv() {
    let Some(store) = connect_live_store().await else {
        return;
    };
    let broker = store.plugin_sync_broker("pod-disc-test");
    let mut listener = broker.subscribe().await.expect("subscribe");

    // Terminate active LISTEN backends on this channel to simulate a PG failover/drop.
    let killed: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM (
            SELECT pg_terminate_backend(pid)
            FROM pg_stat_activity
            WHERE pid <> pg_backend_pid()
              AND datname = current_database()
              AND query ILIKE '%LISTEN%agistack_plugin_sync%'
         ) t",
    )
    .fetch_one(store.pool())
    .await
    .expect("terminate listener backend");
    assert!(
        killed >= 1,
        "expected at least one LISTEN session to terminate"
    );

    // With eager_reconnect(false), try_recv() MUST surface disconnect (Ok(None) or Err) promptly
    // rather than hanging forever waiting for a notification after silently reconnecting.
    let recv = tokio::time::timeout(Duration::from_secs(3), listener.try_recv())
        .await
        .expect("try_recv must surface disconnect promptly when eager_reconnect(false) is set");
    assert!(
        matches!(recv, Ok(None) | Err(_)),
        "expected disconnect signal Ok(None) or Err(_), got {recv:?}"
    );
}

#[tokio::test]
#[ignore = "requires isolated TEST_DATABASE_URL PostgreSQL instance"]
async fn pg_live_p2_4_skewed_clock_pins_cross_project_refs_and_heartbeat_last_sync_ms() {
    let Some(store) = connect_live_store().await else {
        return;
    };
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let proj_a = format!("proj_p24_pin_a_{suffix}");
    let proj_b = format!("proj_p24_pin_b_{suffix}");
    let reg_a = store.plugin_registry(&proj_a, "cloud", None).unwrap();
    let reg_b = store.plugin_registry(&proj_b, "cloud", None).unwrap();

    let server_now = reg_a.server_now_ms().await.unwrap();
    seed_active_artifact(&reg_a, "agistack.pin-skew", "1.0.0", SHA_1, "dir-pin-skew").await;
    assert!(reg_a
        .mark_gc_after(SHA_1, server_now - 5_000)
        .await
        .unwrap());

    // [I1] Lagged caller clock (now_ms = 1_000, expires_at_ms = 61_000 -> TTL 60s) MUST anchor
    // expires_at_ms to PG clock_timestamp() and freeze Stage 1 GC!
    let barrier = reg_a
        .acquire_backup_barrier(&AcquirePinInput {
            pin_id: "bak-skew-1".into(),
            pin_kind: PluginPinKind::BackupSnapshot,
            archive_sha256: None,
            holder_id: "skewed-worker".into(),
            expires_at_ms: 61_000,
            now_ms: 1_000,
        })
        .await
        .expect("acquire skewed-clock backup barrier");
    assert!(
        barrier.pin.expires_at_ms >= server_now + 50_000,
        "barrier expires_at_ms must anchor to PG clock_timestamp(), got {}",
        barrier.pin.expires_at_ms
    );
    assert!(reg_a.has_active_backup_barrier(0).await.unwrap());
    let frozen = reg_a
        .stage_unreferenced_for_gc(StageGcOptions {
            now_ms: 0,
            staging_orphan_grace_ms: 60_000,
            limit: 10,
        })
        .await
        .unwrap();
    assert!(
        frozen.is_empty(),
        "skewed-clock barrier must freeze Stage 1 GC"
    );
    assert!(reg_a.release_pin("bak-skew-1").await.unwrap());

    // Also verify acquire_pin(RollbackHold) anchors expires_at_ms to PG clock_timestamp().
    let hold = reg_a
        .acquire_pin(&AcquirePinInput {
            pin_id: "hold-skew-1".into(),
            pin_kind: PluginPinKind::RollbackHold,
            archive_sha256: Some(SHA_1.into()),
            holder_id: "skewed-worker".into(),
            expires_at_ms: 61_000,
            now_ms: 1_000,
        })
        .await
        .expect("acquire skewed-clock rollback hold");
    assert!(hold.expires_at_ms >= server_now + 50_000);
    assert!(reg_a.release_pin("hold-skew-1").await.unwrap());

    // [C4] Cross-project reference count counts another project's reference to the same plugin_id.
    let shared_plugin = format!("agistack.crossproj.{suffix}");
    seed_active_artifact(&reg_b, &shared_plugin, "1.0.0", SHA_2, "dir-cross-b").await;
    reg_b
        .commit_desired_mutation(&DesiredStateMutation {
            expected_desired_revision: 0,
            now_ms: server_now,
            upsert_packages: vec![PluginDesiredPackageRecord {
                plugin_id: shared_plugin.clone(),
                installation_id: "inst-b".into(),
                parallel_revision: 1,
                current_archive_sha256: SHA_2.into(),
                current_dir_sha256: "dir-cross-b".into(),
                current_version: "1.0.0".into(),
                previous_archive_sha256: None,
                previous_dir_sha256: None,
                previous_version: None,
                source: "market".into(),
                unavailable_optional_json: json!([]),
                updated_at_ms: server_now,
            }],
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        reg_a
            .count_other_profile_references(&shared_plugin)
            .await
            .unwrap()
            >= 1,
        "count_other_profile_references must count references across other projects"
    );

    // [M4] No-op heartbeat advances heartbeat_at_ms while preserving last_sync_ms; revision advance updates last_sync_ms.
    let hb1 = reg_a
        .upsert_replica_state(&UpsertReplicaStateInput {
            replica_id: "pod-hb".into(),
            boot_id: "boot-1".into(),
            host_version: "0.3.0".into(),
            applied_revision: 1,
            applied_trust_generation: 1,
            sync_phase: PluginSyncPhase::Synced,
            plugins_json: json!([]),
            last_error: None,
            last_sync_ms: 1,
            heartbeat_at_ms: 0,
            lease_expires_at_ms: 30_000,
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let hb2 = reg_a
        .upsert_replica_state(&UpsertReplicaStateInput {
            replica_id: "pod-hb".into(),
            boot_id: "boot-1".into(),
            host_version: "0.3.0".into(),
            applied_revision: 1,
            applied_trust_generation: 1,
            sync_phase: PluginSyncPhase::Synced,
            plugins_json: json!([]),
            last_error: None,
            last_sync_ms: 1,
            heartbeat_at_ms: 0,
            lease_expires_at_ms: 30_000,
        })
        .await
        .unwrap();
    assert!(hb2.heartbeat_at_ms > hb1.heartbeat_at_ms);
    assert_eq!(
        hb2.last_sync_ms, hb1.last_sync_ms,
        "no-op heartbeat must preserve last_sync_ms"
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    let hb3 = reg_a
        .upsert_replica_state(&UpsertReplicaStateInput {
            replica_id: "pod-hb".into(),
            boot_id: "boot-1".into(),
            host_version: "0.3.0".into(),
            applied_revision: 2,
            applied_trust_generation: 1,
            sync_phase: PluginSyncPhase::Synced,
            plugins_json: json!([]),
            last_error: None,
            last_sync_ms: 1,
            heartbeat_at_ms: 0,
            lease_expires_at_ms: 30_000,
        })
        .await
        .unwrap();
    assert!(
        hb3.last_sync_ms > hb2.last_sync_ms,
        "sync revision advance must advance last_sync_ms"
    );
}

#[path = "retirement_tests.rs"]
mod retirement_tests;
