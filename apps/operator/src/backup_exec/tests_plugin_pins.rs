//! Unit and real-PG16 integration tests for RFC 0001 Phase 5 backup strong-reference
//! pin barrier, pre-manifest plugin artifact verification, and post-restore cleanup.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agistack_storage_s3::S3Config;
use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use super::manifest::{sha256_bytes_hex, BackupS3Object};
use super::pg_tools::{PgConnectionConfig, PgToolRunner, SystemPgTools};
use super::plugin_pins::{
    build_acquire_backup_barrier_sql, build_count_in_flight_gc_sql,
    build_list_referenced_artifacts_sql, build_release_backup_barrier_sql,
    build_restore_cleanup_sql, gc_barrier_lock_key, parse_acquire_barrier_output,
    parse_in_flight_gc_output, parse_referenced_artifacts_output, parse_restore_cleanup_output,
    validate_pg_project_id, verify_referenced_plugin_artifacts_in_backup,
    PluginBackupBarrierAcquisition, ReferencedPluginArtifact, RestorePluginCleanupSummary,
    DEFAULT_BACKUP_PIN_TTL_MS,
};
use super::s3_sync::test_support::MemoryObjectTransferStore;
use super::s3_sync::{
    ObjectTransferStore, DEFAULT_TRANSFER_MAX_DUMP_BYTES, DEFAULT_TRANSFER_MAX_OBJECT_BYTES,
};
use super::{
    run_backup_with_deps, run_backup_with_deps_cancellable, run_restore_with_deps, BackupExecEnv,
    RestoreExecEnv,
};
use crate::builders::{
    ENV_BACKUP_ID, ENV_BACKUP_S3_ACCESS_KEY, ENV_BACKUP_S3_BUCKET, ENV_BACKUP_S3_PREFIX,
    ENV_BACKUP_S3_SECRET_KEY, ENV_CLUSTER_IMAGE, ENV_CLUSTER_NAME, ENV_CLUSTER_NAMESPACE,
    ENV_DATABASE_URL, ENV_PG_PROJECT_ID, ENV_RESTORE_MANIFEST_KEY, ENV_RESTORE_NAME,
    ENV_SOURCE_S3_ACCESS_KEY, ENV_SOURCE_S3_BUCKET, ENV_SOURCE_S3_KEY_PREFIX,
    ENV_SOURCE_S3_SECRET_KEY,
};

fn test_s3_cfg(bucket: &str, prefix: Option<&str>) -> S3Config {
    let mut cfg = S3Config::new(bucket, "us-east-1", "ak", "sk");
    cfg.key_prefix = prefix.map(str::to_string);
    cfg
}

fn reference_storage_pg_advisory_lock_key(scope: &str, id: &str) -> i64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0100_0000_01b3;
    let mut hash = FNV_OFFSET;
    for byte in scope.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash ^= 0xff;
    hash = hash.wrapping_mul(FNV_PRIME);
    for byte in id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash as i64
}

#[derive(Default)]
struct ScriptedPinPgRunner {
    events: Arc<Mutex<Vec<String>>>,
    initial_in_flight: u64,
    drain_sequence: Mutex<Vec<u64>>,
    drain_timeout: Option<Duration>,
    fail_dump: bool,
    referenced_artifacts: Vec<ReferencedPluginArtifact>,
    referenced_sequence: Mutex<Vec<Vec<ReferencedPluginArtifact>>>,
    release_calls: AtomicUsize,
    cleanup_calls: AtomicUsize,
}

impl ScriptedPinPgRunner {
    fn events_snapshot(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }
}

struct RecordingSourceStore {
    inner: MemoryObjectTransferStore,
    events: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl ObjectTransferStore for RecordingSourceStore {
    async fn list_keys(&self, prefix: &str) -> Result<Vec<String>, String> {
        self.events.lock().unwrap().push("s3_list".into());
        self.inner.list_keys(prefix).await
    }
    async fn get_bytes(&self, key: &str) -> Result<Option<Vec<u8>>, String> {
        self.inner.get_bytes(key).await
    }
    async fn put_bytes(&self, key: &str, bytes: Vec<u8>, ct: Option<&str>) -> Result<(), String> {
        self.inner.put_bytes(key, bytes, ct).await
    }
    async fn delete_key(&self, key: &str) -> Result<(), String> {
        self.inner.delete_key(key).await
    }
    async fn put_file(&self, key: &str, path: &Path, ct: Option<&str>) -> Result<u64, String> {
        self.inner.put_file(key, path, ct).await
    }
    async fn get_file(&self, key: &str, dest: &Path) -> Result<Option<u64>, String> {
        self.inner.get_file(key, dest).await
    }
}

#[async_trait]
impl PgToolRunner for ScriptedPinPgRunner {
    async fn dump(
        &self,
        _conn: &PgConnectionConfig,
        dump_path: &Path,
        _scratch_dir: &Path,
    ) -> Result<(), String> {
        self.events.lock().unwrap().push("dump".into());
        if self.fail_dump {
            return Err("simulated pg_dump failure".into());
        }
        std::fs::write(dump_path, b"PGDMP-TEST-PAYLOAD").map_err(|e| e.to_string())
    }

    async fn restore(
        &self,
        _conn: &PgConnectionConfig,
        _dump_path: &Path,
        _scratch_dir: &Path,
    ) -> Result<(), String> {
        self.events.lock().unwrap().push("restore".into());
        Ok(())
    }

    fn plugin_gc_drain_timeout(&self) -> Duration {
        self.drain_timeout.unwrap_or(Duration::from_millis(250))
    }

    fn plugin_gc_drain_poll_interval(&self) -> Duration {
        Duration::from_millis(5)
    }

    async fn acquire_plugin_backup_barrier(
        &self,
        _conn: &PgConnectionConfig,
        _scratch_dir: &Path,
        project_id: &str,
        backup_id: &str,
        _ttl_ms: i64,
        _cancel: &CancellationToken,
    ) -> Result<PluginBackupBarrierAcquisition, String> {
        self.events
            .lock()
            .unwrap()
            .push(format!("acquire:{project_id}:{backup_id}"));
        Ok(PluginBackupBarrierAcquisition::Acquired {
            in_flight_gc_deletions: self.initial_in_flight,
        })
    }

    async fn count_in_flight_plugin_gc_deletions(
        &self,
        _conn: &PgConnectionConfig,
        _scratch_dir: &Path,
        project_id: &str,
        _cancel: &CancellationToken,
    ) -> Result<u64, String> {
        let mut seq = self.drain_sequence.lock().unwrap();
        let next = if seq.is_empty() { 0 } else { seq.remove(0) };
        self.events
            .lock()
            .unwrap()
            .push(format!("poll_gc:{project_id}:{next}"));
        Ok(next)
    }

    async fn release_plugin_backup_barrier(
        &self,
        _conn: &PgConnectionConfig,
        _scratch_dir: &Path,
        project_id: &str,
        backup_id: &str,
    ) -> Result<(), String> {
        self.release_calls.fetch_add(1, Ordering::SeqCst);
        self.events
            .lock()
            .unwrap()
            .push(format!("release:{project_id}:{backup_id}"));
        Ok(())
    }

    async fn list_referenced_plugin_artifacts(
        &self,
        _conn: &PgConnectionConfig,
        _scratch_dir: &Path,
        project_id: &str,
        _cancel: &CancellationToken,
    ) -> Result<Vec<ReferencedPluginArtifact>, String> {
        self.events
            .lock()
            .unwrap()
            .push(format!("list_refs:{project_id}"));
        let mut seq = self.referenced_sequence.lock().unwrap();
        if !seq.is_empty() {
            return Ok(seq.remove(0));
        }
        Ok(self.referenced_artifacts.clone())
    }

    async fn cleanup_plugin_registry_after_restore(
        &self,
        _conn: &PgConnectionConfig,
        _scratch_dir: &Path,
        project_id: &str,
        reason: &str,
        _cancel: &CancellationToken,
    ) -> Result<RestorePluginCleanupSummary, String> {
        self.cleanup_calls.fetch_add(1, Ordering::SeqCst);
        self.events
            .lock()
            .unwrap()
            .push(format!("restore_cleanup:{project_id}:{reason}"));
        Ok(RestorePluginCleanupSummary {
            installed: true,
            cleared_replicas: 2,
            cleared_backup_pins: 1,
            failed_interrupted_tasks: 1,
        })
    }
}

#[test]
fn gc_barrier_lock_key_matches_storage_pg_fnv1a_byte_for_byte() {
    assert_eq!(gc_barrier_lock_key("default"), -2_192_523_865_574_855_641);
    assert_eq!(
        gc_barrier_lock_key("proj-alpha"),
        -9_212_802_119_745_121_768
    );
    for project in ["default", "proj-alpha", "tenant_42", "A-Z_0-9"] {
        assert_eq!(
            gc_barrier_lock_key(project),
            reference_storage_pg_advisory_lock_key("plugin_gc_barrier", project),
            "lock key parity mismatch for project '{project}'"
        );
    }
}

#[test]
fn project_id_validation_and_sql_builders_enforce_strict_escaping() {
    assert!(validate_pg_project_id("default").is_ok());
    assert!(validate_pg_project_id("prod_cluster-01").is_ok());
    assert!(validate_pg_project_id("").is_err());
    assert!(validate_pg_project_id("bad; DROP TABLE x;--").is_err());
    assert!(validate_pg_project_id("bad'quote").is_err());
    assert!(validate_pg_project_id(&"a".repeat(129)).is_err());

    let acquire_sql =
        build_acquire_backup_barrier_sql("proj-1", "bk'2026", 60_000).expect("build acquire sql");
    assert!(acquire_sql.contains("to_regclass('public.plugin_artifact_pins')"));
    assert!(acquire_sql.contains(&format!(
        "pg_advisory_xact_lock({})",
        gc_barrier_lock_key("proj-1")
    )));
    assert!(acquire_sql.contains("'backup:bk''2026'"));
    assert!(acquire_sql.contains("'backup_snapshot'"));

    assert!(build_acquire_backup_barrier_sql("proj-1", "bk\n1", 60_000).is_err());
    assert!(build_acquire_backup_barrier_sql("proj-1", r"bk\escape", 60_000).is_err());
    assert!(build_acquire_backup_barrier_sql("proj-1", "bk-1", 0).is_err());

    let count_sql = build_count_in_flight_gc_sql("proj-1").expect("build count sql");
    assert!(count_sql.contains("plugin_s3_gc_queue"));
    assert!(count_sql.contains("IN_FLIGHT="));

    let release_sql =
        build_release_backup_barrier_sql("proj-1", "bk-1").expect("build release sql");
    assert!(release_sql.contains("DELETE FROM plugin_artifact_pins"));
    assert!(release_sql.contains("pin_kind = 'backup_snapshot'"));

    let list_sql = build_list_referenced_artifacts_sql("proj-1").expect("build list sql");
    assert!(list_sql.contains("plugin_desired_packages"));
    assert!(list_sql.contains("plugin_artifact_pins"));

    let cleanup_sql =
        build_restore_cleanup_sql("proj-1", "interrupted by 'restore'").expect("build cleanup sql");
    assert!(cleanup_sql.contains("DELETE FROM plugin_replica_state"));
    assert!(cleanup_sql.contains("DELETE FROM plugin_artifact_pins"));
    assert!(cleanup_sql.contains("UPDATE plugin_s3_gc_queue"));
    assert!(cleanup_sql.contains("UPDATE plugin_tasks"));
    assert!(cleanup_sql.contains("'interrupted by ''restore'''"));
    assert!(build_restore_cleanup_sql("proj-1", r"bad\backslash").is_err());
}

#[test]
fn psql_output_parsers_and_artifact_completeness_gate_fail_closed() {
    assert_eq!(
        parse_acquire_barrier_output("NOT_INSTALLED=1\n").unwrap(),
        PluginBackupBarrierAcquisition::NotInstalled
    );
    assert_eq!(
        parse_acquire_barrier_output("ACQUIRED=3\n").unwrap(),
        PluginBackupBarrierAcquisition::Acquired {
            in_flight_gc_deletions: 3
        }
    );
    assert!(parse_acquire_barrier_output("").is_err());

    assert_eq!(parse_in_flight_gc_output("IN_FLIGHT=2\n").unwrap(), 2);
    assert!(parse_in_flight_gc_output("garbage").is_err());

    let sha = "a".repeat(64);
    let parsed_refs = parse_referenced_artifacts_output(&format!(
        "ARTIFACT={sha}\tprod/plugins/v1/projects/default/artifacts/{sha}.g1.agipkg\nLIST_OK=1\n"
    ))
    .unwrap();
    assert_eq!(parsed_refs.len(), 1);
    assert_eq!(parsed_refs[0].archive_sha256, sha);
    assert!(parse_referenced_artifacts_output("ARTIFACT=bad\tkey\nLIST_OK=1\n").is_err());
    assert!(parse_referenced_artifacts_output("").is_err());

    assert_eq!(
        parse_restore_cleanup_output(
            "CLEARED_REPLICAS=2\nCLEARED_BACKUP_PINS=1\nFAILED_INTERRUPTED_TASKS=3\n"
        )
        .unwrap(),
        RestorePluginCleanupSummary {
            installed: true,
            cleared_replicas: 2,
            cleared_backup_pins: 1,
            failed_interrupted_tasks: 3,
        }
    );
    assert_eq!(
        parse_restore_cleanup_output("NOT_INSTALLED=1\n").unwrap(),
        RestorePluginCleanupSummary::default()
    );

    let copied_ok = vec![BackupS3Object {
        relative_key: format!("plugins/v1/projects/default/artifacts/{sha}.g1.agipkg"),
        backup_key: format!("nightly/b1/s3/plugins/v1/projects/default/artifacts/{sha}.g1.agipkg"),
        sha256: sha.clone(),
        bytes: 128,
    }];
    verify_referenced_plugin_artifacts_in_backup(&parsed_refs, &copied_ok, Some("prod"))
        .expect("matching prefixed artifact passes");
    assert!(
        verify_referenced_plugin_artifacts_in_backup(&parsed_refs, &[], Some("prod")).is_err(),
        "missing artifact must fail closed"
    );
    let mut wrong_sha = copied_ok.clone();
    wrong_sha[0].sha256 = "b".repeat(64);
    assert!(
        verify_referenced_plugin_artifacts_in_backup(&parsed_refs, &wrong_sha, Some("prod"))
            .is_err(),
        "mismatched SHA-256 must fail closed"
    );
}

#[test]
fn env_parsers_load_and_validate_pg_project_id() {
    let mut bk: BTreeMap<&str, &str> = BTreeMap::from([
        (ENV_BACKUP_ID, "bk-1"),
        (ENV_CLUSTER_NAME, "prod"),
        (ENV_CLUSTER_NAMESPACE, "default"),
        (ENV_CLUSTER_IMAGE, "ghcr.io/s1366560/agistack-host:v1"),
        (ENV_DATABASE_URL, "postgres://u:p@pg:5432/db"),
        (ENV_BACKUP_S3_BUCKET, "backups"),
        (ENV_BACKUP_S3_PREFIX, "nightly"),
        (ENV_BACKUP_S3_ACCESS_KEY, "ak"),
        (ENV_BACKUP_S3_SECRET_KEY, "sk"),
        (ENV_SOURCE_S3_BUCKET, "data"),
        (ENV_SOURCE_S3_KEY_PREFIX, "prod"),
        (ENV_SOURCE_S3_ACCESS_KEY, "ak"),
        (ENV_SOURCE_S3_SECRET_KEY, "sk"),
    ]);
    let default_bk = BackupExecEnv::from_lookup(|k| bk.get(k).map(|v| (*v).to_string())).unwrap();
    assert_eq!(default_bk.pg_project_id, "default");

    bk.insert(ENV_PG_PROJECT_ID, "tenant_a-1");
    let custom_bk = BackupExecEnv::from_lookup(|k| bk.get(k).map(|v| (*v).to_string())).unwrap();
    assert_eq!(custom_bk.pg_project_id, "tenant_a-1");

    bk.insert(ENV_PG_PROJECT_ID, "invalid;sql");
    assert!(BackupExecEnv::from_lookup(|k| bk.get(k).map(|v| (*v).to_string())).is_err());

    let mut rs: BTreeMap<&str, &str> = BTreeMap::from([
        (ENV_RESTORE_NAME, "rs-1"),
        (ENV_CLUSTER_NAME, "prod"),
        (ENV_CLUSTER_NAMESPACE, "default"),
        (ENV_RESTORE_MANIFEST_KEY, "nightly/bk-1/manifest.json"),
        (ENV_DATABASE_URL, "postgres://u:p@pg:5432/db"),
        (ENV_BACKUP_S3_BUCKET, "backups"),
        (ENV_BACKUP_S3_PREFIX, "nightly"),
        (ENV_BACKUP_S3_ACCESS_KEY, "ak"),
        (ENV_BACKUP_S3_SECRET_KEY, "sk"),
        (ENV_SOURCE_S3_BUCKET, "data"),
        (ENV_SOURCE_S3_KEY_PREFIX, "prod"),
        (ENV_SOURCE_S3_ACCESS_KEY, "ak"),
        (ENV_SOURCE_S3_SECRET_KEY, "sk"),
        (ENV_PG_PROJECT_ID, "tenant_b-2"),
    ]);
    let custom_rs =
        RestoreExecEnv::from_lookup(|k| rs.get(k).map(|v| (*v).to_string()), false).unwrap();
    assert_eq!(custom_rs.pg_project_id, "tenant_b-2");

    rs.insert(ENV_PG_PROJECT_ID, "bad/project");
    assert!(RestoreExecEnv::from_lookup(|k| rs.get(k).map(|v| (*v).to_string()), false).is_err());
}

#[tokio::test]
async fn backup_acquires_barrier_drains_gc_verifies_artifacts_and_always_releases_pin() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let payload = b"synthetic-agipkg-payload".to_vec();
    let sha = sha256_bytes_hex(&payload);
    let art_key = format!("prod-data/plugins/v1/projects/proj-7/artifacts/{sha}.g1.agipkg");

    let source_inner = MemoryObjectTransferStore::default();
    source_inner.seed(&art_key, payload);
    let backup = MemoryObjectTransferStore::default();

    let pg = ScriptedPinPgRunner {
        initial_in_flight: 2,
        drain_sequence: Mutex::new(vec![1, 0]),
        referenced_artifacts: vec![ReferencedPluginArtifact {
            s3_object_key: art_key.clone(),
            archive_sha256: sha.clone(),
        }],
        ..Default::default()
    };
    let source = RecordingSourceStore {
        inner: source_inner,
        events: pg.events.clone(),
    };

    let env = BackupExecEnv {
        backup_id: "bk-pin-ok".into(),
        cluster_name: "prod".into(),
        cluster_namespace: "default".into(),
        cluster_image: "ghcr.io/s1366560/agistack-host:v1".into(),
        include_s3_artifacts: true,
        database_url: "postgres://agi:pw@pg:5432/agistack".into(),
        pg_project_id: "proj-7".into(),
        vault_master_key: None,
        source_s3: Some(test_s3_cfg("data", Some("prod-data"))),
        backup_s3: test_s3_cfg("backups", Some("nightly")),
        scratch_dir: tmp.path().to_path_buf(),
        termination_log_path: tmp.path().join("ok-term.json"),
        max_dump_bytes: DEFAULT_TRANSFER_MAX_DUMP_BYTES,
        max_object_bytes: DEFAULT_TRANSFER_MAX_OBJECT_BYTES,
    };

    let summary = run_backup_with_deps(&env, &pg, Some(&source), &backup)
        .await
        .expect("backup succeeds after GC drain and artifact verification");
    assert!(summary.ok);
    assert_eq!(
        pg.events_snapshot(),
        vec![
            "acquire:proj-7:bk-pin-ok",
            "poll_gc:proj-7:1",
            "poll_gc:proj-7:0",
            "list_refs:proj-7",
            "dump",
            "list_refs:proj-7",
            "s3_list",
            "release:proj-7:bk-pin-ok",
        ]
    );
    assert!(backup
        .get_bytes("nightly/bk-pin-ok/manifest.json")
        .await
        .unwrap()
        .is_some());

    // TOCTOU union guard: artifact referenced before pg_dump and uninstalled after pg_dump
    // MUST still be verified against S3 and fail closed BEFORE manifest.json while releasing barrier.
    let empty_source = MemoryObjectTransferStore::default();
    let backup_missing = MemoryObjectTransferStore::default();
    let pg_missing = ScriptedPinPgRunner {
        referenced_sequence: Mutex::new(vec![
            vec![ReferencedPluginArtifact {
                s3_object_key: art_key,
                archive_sha256: sha,
            }],
            Vec::new(),
        ]),
        ..Default::default()
    };
    let err = run_backup_with_deps(&env, &pg_missing, Some(&empty_source), &backup_missing)
        .await
        .expect_err("missing pre-dump referenced plugin artifact must fail backup");
    assert!(err.contains("missing referenced plugin artifact"));
    assert_eq!(pg_missing.release_calls.load(Ordering::SeqCst), 1);
    assert!(
        backup_missing
            .get_bytes("nightly/bk-pin-ok/manifest.json")
            .await
            .unwrap()
            .is_none(),
        "manifest.json must NEVER be written when referenced plugin artifact is missing"
    );

    // pg_dump failure MUST still release barrier pin.
    let pg_fail_dump = ScriptedPinPgRunner {
        fail_dump: true,
        ..Default::default()
    };
    let _ = run_backup_with_deps(&env, &pg_fail_dump, Some(&source), &backup_missing)
        .await
        .expect_err("pg_dump error propagates");
    assert_eq!(pg_fail_dump.release_calls.load(Ordering::SeqCst), 1);

    // Stuck in-flight GC MUST fail closed on drain timeout, skip pg_dump, and still release barrier.
    let pg_stuck_gc = ScriptedPinPgRunner {
        initial_in_flight: 1,
        drain_sequence: Mutex::new(vec![1; 32]),
        drain_timeout: Some(Duration::from_millis(20)),
        ..Default::default()
    };
    let timeout_err = run_backup_with_deps_cancellable(
        &env,
        &pg_stuck_gc,
        Some(&source),
        &backup_missing,
        CancellationToken::new(),
    )
    .await
    .expect_err("stuck GC must fail closed");
    assert!(timeout_err.contains("timed out waiting for"));
    assert!(!pg_stuck_gc.events_snapshot().iter().any(|e| e == "dump"));
    assert_eq!(pg_stuck_gc.release_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn restore_runs_plugin_cleanup_strictly_in_phase2_and_never_in_validate_only() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let source = MemoryObjectTransferStore::default();
    let backup = MemoryObjectTransferStore::default();
    let pg_bk = ScriptedPinPgRunner::default();

    let bk_env = BackupExecEnv {
        backup_id: "bk-rs-1".into(),
        cluster_name: "prod".into(),
        cluster_namespace: "default".into(),
        cluster_image: "ghcr.io/s1366560/agistack-host:v1".into(),
        include_s3_artifacts: false,
        database_url: "postgres://agi:pw@pg:5432/agistack".into(),
        pg_project_id: "proj-restore".into(),
        vault_master_key: None,
        source_s3: None,
        backup_s3: test_s3_cfg("backups", Some("nightly")),
        scratch_dir: tmp.path().to_path_buf(),
        termination_log_path: tmp.path().join("bk-term.json"),
        max_dump_bytes: DEFAULT_TRANSFER_MAX_DUMP_BYTES,
        max_object_bytes: DEFAULT_TRANSFER_MAX_OBJECT_BYTES,
    };
    let bk_sum = run_backup_with_deps(&bk_env, &pg_bk, None, &backup)
        .await
        .expect("backup succeeds");

    let mut rs_env = RestoreExecEnv {
        restore_name: "rs-check-1".into(),
        cluster_name: "prod".into(),
        cluster_namespace: "default".into(),
        manifest_key: bk_sum.manifest_key.unwrap(),
        restore_s3_artifacts: false,
        purge_s3_prefix_before_restore: false,
        ignore_vault_key_mismatch: true,
        ignore_s3_prefix_mismatch: true,
        validate_only: true,
        database_url: "postgres://agi:pw@pg:5432/agistack".into(),
        pg_project_id: "proj-restore".into(),
        vault_master_key: None,
        source_s3: None,
        backup_s3: test_s3_cfg("backups", Some("nightly")),
        scratch_dir: tmp.path().to_path_buf(),
        termination_log_path: tmp.path().join("rs-term.json"),
        max_dump_bytes: DEFAULT_TRANSFER_MAX_DUMP_BYTES,
        max_object_bytes: DEFAULT_TRANSFER_MAX_OBJECT_BYTES,
    };

    // 1. validate_only=true MUST NOT invoke restore or post-restore plugin cleanup.
    let pg_val = ScriptedPinPgRunner::default();
    run_restore_with_deps(&rs_env, &pg_val, Some(&source), &backup)
        .await
        .expect("validate_only succeeds");
    assert_eq!(pg_val.cleanup_calls.load(Ordering::SeqCst), 0);
    assert!(pg_val.events_snapshot().is_empty());

    // 2. Phase 2 full restore MUST run cleanup strictly AFTER restore succeeds.
    rs_env.validate_only = false;
    let pg_full = ScriptedPinPgRunner::default();
    run_restore_with_deps(&rs_env, &pg_full, Some(&source), &backup)
        .await
        .expect("full restore succeeds");
    assert_eq!(pg_full.cleanup_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        pg_full.events_snapshot(),
        vec![
            "restore",
            "restore_cleanup:proj-restore:interrupted by AgiStackRestore rs-check-1",
        ]
    );
}

#[tokio::test]
#[ignore = "requires live PostgreSQL 16 with migrations 0001..0018 (TEST_DATABASE_URL)"]
async fn pg16_real_psql_backup_barrier_pin_verify_and_restore_cleanup() {
    let database_url =
        std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL must be set for PG16 test");
    let conn = PgConnectionConfig::parse_database_url(&database_url).expect("parse database url");
    let tools = SystemPgTools::default();
    let tmp = tempfile::tempdir().expect("tempdir");
    let cancel = CancellationToken::new();
    let project_id = "op_pg16_pins_test";
    let sha_desired = "1".repeat(64);
    let sha_pinned = "2".repeat(64);
    let key_desired = format!("plugins/v1/projects/{project_id}/artifacts/{sha_desired}.g1.agipkg");
    let key_pinned = format!("plugins/v1/projects/{project_id}/artifacts/{sha_pinned}.g1.agipkg");

    let run_seed_sql = |sql: &str| {
        let mut cmd = std::process::Command::new(&tools.psql_bin);
        cmd.args([
            "--no-psqlrc",
            "--tuples-only",
            "--no-align",
            "--quiet",
            "--set=ON_ERROR_STOP=1",
            "--command",
            sql,
            &database_url,
        ]);
        let out = cmd.output().expect("spawn psql for test seed/assert");
        assert!(
            out.status.success(),
            "psql failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // Seed clean fixtures for this project_id (0016 schema must already be migrated).
    run_seed_sql(&format!(
        "DELETE FROM plugin_replica_state WHERE project_id = '{project_id}';\
         DELETE FROM plugin_tasks WHERE project_id = '{project_id}';\
         DELETE FROM plugin_s3_gc_queue WHERE project_id = '{project_id}';\
         DELETE FROM plugin_artifact_pins WHERE project_id = '{project_id}';\
         DELETE FROM plugin_desired_packages WHERE project_id = '{project_id}';\
         DELETE FROM plugin_cluster_head WHERE project_id = '{project_id}';\
         DELETE FROM plugin_artifacts WHERE project_id = '{project_id}';\
         INSERT INTO plugin_cluster_head (project_id, profile_name, desired_revision, updated_at_ms)\
           VALUES ('{project_id}', 'cloud', 3, 1700000000000);\
         INSERT INTO plugin_artifacts (project_id, archive_sha256, storage_generation, gc_state, dir_sha256, plugin_id, version, schema_version, runtime_kind, s3_object_key, archive_bytes, created_at_ms)\
           VALUES ('{project_id}', '{sha_desired}', 1, 'active', 'dir-1', 'test.echo', '1.0.0', '2', 'wasm_js', '{key_desired}', 1024, 1700000000000),\
                  ('{project_id}', '{sha_pinned}', 1, 'active', 'dir-2', 'test.pin', '1.0.0', '2', 'wasm_js', '{key_pinned}', 2048, 1700000000000);\
         INSERT INTO plugin_desired_packages (project_id, profile_name, plugin_id, installation_id, current_archive_sha256, current_dir_sha256, current_version, source, updated_at_ms)\
           VALUES ('{project_id}', 'cloud', 'test.echo', 'inst-1', '{sha_desired}', 'dir-1', '1.0.0', 'market', 1700000000000);\
         INSERT INTO plugin_artifact_pins (project_id, pin_id, pin_kind, required_gc_state, archive_sha256, holder_id, expires_at_ms, created_at_ms)\
           VALUES ('{project_id}', 'rollback:1', 'rollback_hold', 'active', '{sha_pinned}', 'worker-1', (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT + 600000, 1700000000000);\
         INSERT INTO plugin_s3_gc_queue (project_id, archive_sha256, storage_generation, s3_object_key, enqueued_at_ms, lease_owner, lease_expires_at_ms)\
           VALUES ('{project_id}', '{sha_desired}', 2, 'stale/key.agipkg', 1700000000000, 'gc-worker-1', (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT + 600000);"
    ));

    // 1. Acquire backup_snapshot barrier -> observes 1 in-flight GC deletion and writes pin row.
    let acq = tools
        .acquire_plugin_backup_barrier(
            &conn,
            tmp.path(),
            project_id,
            "bk-pg16-1",
            DEFAULT_BACKUP_PIN_TTL_MS,
            &cancel,
        )
        .await
        .expect("acquire backup barrier via real psql");
    assert_eq!(
        acq,
        PluginBackupBarrierAcquisition::Acquired {
            in_flight_gc_deletions: 1
        }
    );
    assert_eq!(
        run_seed_sql(&format!(
            "SELECT COUNT(*) FROM plugin_artifact_pins WHERE project_id = '{project_id}' AND pin_id = 'backup:bk-pg16-1' AND pin_kind = 'backup_snapshot'"
        )),
        "1"
    );

    // 2. Count in-flight GC -> 1 while leased, 0 after GC worker releases lease.
    assert_eq!(
        tools
            .count_in_flight_plugin_gc_deletions(&conn, tmp.path(), project_id, &cancel)
            .await
            .expect("count in-flight gc"),
        1
    );
    run_seed_sql(&format!(
        "UPDATE plugin_s3_gc_queue SET lease_owner = NULL, lease_expires_at_ms = NULL WHERE project_id = '{project_id}'"
    ));
    assert_eq!(
        tools
            .count_in_flight_plugin_gc_deletions(&conn, tmp.path(), project_id, &cancel)
            .await
            .expect("count drained gc"),
        0
    );

    // 3. List referenced plugin artifacts -> returns both desired and pinned artifacts.
    let refs = tools
        .list_referenced_plugin_artifacts(&conn, tmp.path(), project_id, &cancel)
        .await
        .expect("list referenced artifacts");
    assert_eq!(refs.len(), 2);
    assert!(refs
        .iter()
        .any(|r| r.archive_sha256 == sha_desired && r.s3_object_key == key_desired));
    assert!(refs
        .iter()
        .any(|r| r.archive_sha256 == sha_pinned && r.s3_object_key == key_pinned));

    // Pre-manifest gate rejects missing artifact and passes when complete.
    let partial_s3 = vec![BackupS3Object {
        relative_key: key_desired.clone(),
        backup_key: format!("b/{key_desired}"),
        sha256: sha_desired.clone(),
        bytes: 1024,
    }];
    assert!(verify_referenced_plugin_artifacts_in_backup(&refs, &partial_s3, None).is_err());
    let mut full_s3 = partial_s3;
    full_s3.push(BackupS3Object {
        relative_key: key_pinned.clone(),
        backup_key: format!("b/{key_pinned}"),
        sha256: sha_pinned.clone(),
        bytes: 2048,
    });
    verify_referenced_plugin_artifacts_in_backup(&refs, &full_s3, None)
        .expect("complete s3 passes");

    // 4. Release backup barrier -> pin row removed immediately.
    tools
        .release_plugin_backup_barrier(&conn, tmp.path(), project_id, "bk-pg16-1")
        .await
        .expect("release backup barrier");
    assert_eq!(
        run_seed_sql(&format!(
            "SELECT COUNT(*) FROM plugin_artifact_pins WHERE project_id = '{project_id}' AND pin_kind = 'backup_snapshot'"
        )),
        "0"
    );

    // 5. Simulate restored PG state containing leftover backup_snapshot pin, stale replica,
    //    leased GC row, and interrupted running task -> verify post-restore cleanup.
    run_seed_sql(&format!(
        "INSERT INTO plugin_artifact_pins (project_id, pin_id, pin_kind, required_gc_state, archive_sha256, holder_id, expires_at_ms, created_at_ms)\
           VALUES ('{project_id}', 'backup:old', 'backup_snapshot', 'active', NULL, 'old-bk', (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT + 600000, 1700000000000);\
         INSERT INTO plugin_replica_state (project_id, profile_name, replica_id, boot_id, host_version, applied_revision, sync_phase, last_sync_ms, heartbeat_at_ms, lease_expires_at_ms)\
           VALUES ('{project_id}', 'cloud', 'ghost-pod-0', 'boot-1', '0.1.0', 3, 'synced', 1700000000000, 1700000000000, (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT + 600000);\
         UPDATE plugin_s3_gc_queue SET lease_owner = 'ghost-worker', lease_expires_at_ms = (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT + 600000 WHERE project_id = '{project_id}';\
         INSERT INTO plugin_tasks (task_id, project_id, profile_name, plugin_id, operation, status, created_at_ms, started_at_ms, lease_expires_at_ms)\
           VALUES ('task-interrupted-1', '{project_id}', 'cloud', 'test.echo', 'update', 'running', 1700000000000, 1700000001000, (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT + 600000);"
    ));

    let cleanup = tools
        .cleanup_plugin_registry_after_restore(
            &conn,
            tmp.path(),
            project_id,
            "interrupted by AgiStackRestore pg16-test",
            &cancel,
        )
        .await
        .expect("post-restore cleanup via real psql");
    assert!(cleanup.installed);
    assert_eq!(
        (
            cleanup.cleared_replicas,
            cleanup.cleared_backup_pins,
            cleanup.failed_interrupted_tasks
        ),
        (1, 1, 1)
    );
    for (sql, want) in [
        (format!("SELECT COUNT(*) FROM plugin_replica_state WHERE project_id = '{project_id}'"), "0"),
        (format!("SELECT COUNT(*) FROM plugin_artifact_pins WHERE project_id = '{project_id}' AND pin_kind = 'backup_snapshot'"), "0"),
        (format!("SELECT COUNT(*) FROM plugin_s3_gc_queue WHERE project_id = '{project_id}' AND lease_owner IS NOT NULL"), "0"),
        ("SELECT status || '|' || COALESCE(error_message, '') FROM plugin_tasks WHERE task_id = 'task-interrupted-1'".into(), "failed|interrupted by AgiStackRestore pg16-test"),
    ] {
        assert_eq!(run_seed_sql(&sql), want, "sql={sql}");
    }
}
