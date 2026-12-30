//! TDD tests for PR-2C Workstream 3B (`backup_exec`):
//! P1-O6 (safe upsert-before-delete purge + retries), P2-5 (single-download restore + hot backup NoSuchKey skip),
//! P2-6 (multi-host PG URL + allowlisted query params + pg_dump --lock-wait-timeout=60000).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use async_trait::async_trait;

use crate::backup_exec::env::BackupExecEnv;
use crate::backup_exec::manifest::{sha256_bytes_hex, BackupManifest, BackupS3Object};
use crate::backup_exec::pg_tools::{PgConnectionConfig, PgToolRunner, SystemPgTools};
use crate::backup_exec::restore_exec::run_restore_with_deps;
use crate::backup_exec::s3_sync::test_support::MemoryObjectTransferStore;
use crate::backup_exec::s3_sync::{
    backup_s3_objects, restore_s3_objects, ObjectTransferStore, S3RestoreParams,
};
use crate::backup_exec::{run_backup_with_deps, RestoreExecEnv};
use agistack_storage_s3::S3Config;

struct CountingTransferStore {
    inner: MemoryObjectTransferStore,
    get_counts: Mutex<BTreeMap<String, usize>>,
    batch_delete_calls: AtomicUsize,
    fail_put_key: Option<String>,
    missing_on_get_key: Option<String>,
}

impl CountingTransferStore {
    fn new(inner: MemoryObjectTransferStore) -> Self {
        Self {
            inner,
            get_counts: Mutex::new(BTreeMap::new()),
            batch_delete_calls: AtomicUsize::new(0),
            fail_put_key: None,
            missing_on_get_key: None,
        }
    }

    fn get_count(&self, key: &str) -> usize {
        *self.get_counts.lock().unwrap().get(key).unwrap_or(&0)
    }

    fn record_get(&self, key: &str) {
        *self
            .get_counts
            .lock()
            .unwrap()
            .entry(key.to_string())
            .or_insert(0) += 1;
    }
}

#[async_trait]
impl ObjectTransferStore for CountingTransferStore {
    fn max_object_bytes(&self) -> usize {
        self.inner.max_object_bytes()
    }

    fn max_dump_bytes(&self) -> u64 {
        self.inner.max_dump_bytes()
    }

    async fn list_keys(&self, prefix: &str) -> Result<Vec<String>, String> {
        self.inner.list_keys(prefix).await
    }

    async fn get_bytes(&self, key: &str) -> Result<Option<Vec<u8>>, String> {
        self.record_get(key);
        if self.missing_on_get_key.as_deref() == Some(key) {
            return Ok(None);
        }
        self.inner.get_bytes(key).await
    }

    async fn put_bytes(
        &self,
        key: &str,
        bytes: Vec<u8>,
        content_type: Option<&str>,
    ) -> Result<(), String> {
        if self.fail_put_key.as_deref() == Some(key) {
            return Err(format!("injected mid-restore PUT failure on '{key}'"));
        }
        self.inner.put_bytes(key, bytes, content_type).await
    }

    async fn put_file(
        &self,
        key: &str,
        path: &Path,
        content_type: Option<&str>,
    ) -> Result<u64, String> {
        if self.fail_put_key.as_deref() == Some(key) {
            return Err(format!("injected mid-restore PUT failure on '{key}'"));
        }
        self.inner.put_file(key, path, content_type).await
    }

    async fn get_file(&self, key: &str, dest: &Path) -> Result<Option<u64>, String> {
        self.record_get(key);
        if self.missing_on_get_key.as_deref() == Some(key) {
            return Ok(None);
        }
        self.inner.get_file(key, dest).await
    }

    async fn delete_key(&self, key: &str) -> Result<(), String> {
        self.inner.delete_key(key).await
    }

    async fn delete_keys_batch(&self, keys: &[String]) -> Result<u64, String> {
        self.batch_delete_calls.fetch_add(1, Ordering::SeqCst);
        let mut deleted = 0;
        for key in keys {
            self.inner.delete_key(key).await?;
            deleted += 1;
        }
        Ok(deleted)
    }
}

struct NoopPgRunner;

#[async_trait]
impl PgToolRunner for NoopPgRunner {
    async fn dump(
        &self,
        _conn: &PgConnectionConfig,
        dump_path: &Path,
        _scratch_dir: &Path,
    ) -> Result<(), String> {
        fs::write(dump_path, b"PGDMP-PR2C").map_err(|e| e.to_string())
    }

    async fn restore(
        &self,
        _conn: &PgConnectionConfig,
        _dump_path: &Path,
        _scratch_dir: &Path,
    ) -> Result<(), String> {
        Ok(())
    }
}

fn test_s3(bucket: &str, prefix: Option<&str>) -> S3Config {
    let mut cfg = S3Config::new(bucket, "us-east-1", "test-ak", "test-sk");
    cfg.endpoint = Some("http://127.0.0.1:9000".to_string());
    cfg.key_prefix = prefix.map(str::to_string);
    cfg.force_path_style = true;
    cfg.max_retry_attempts = Some(3);
    cfg
}

#[tokio::test]
async fn purge_restore_upserts_before_batch_deleting_surplus_and_preserves_target_on_failure() {
    let source_mem = MemoryObjectTransferStore::default();
    source_mem.seed("prod-data/keep.txt", b"old-keep".to_vec());
    source_mem.seed("prod-data/surplus-1.txt", b"stale-1".to_vec());
    source_mem.seed("prod-data/surplus-2.txt", b"stale-2".to_vec());
    source_mem.seed("other-prefix/untouched.txt", b"safe".to_vec());

    let backup_mem = MemoryObjectTransferStore::default();
    backup_mem.seed("nightly/bk-1/s3/keep.txt", b"new-keep".to_vec());
    backup_mem.seed("nightly/bk-1/s3/second.txt", b"new-second".to_vec());

    let manifest = BackupManifest {
        backup_id: "bk-1".to_string(),
        created_at: "2026-12-29T00:00:00Z".to_string(),
        cluster_name: "prod".to_string(),
        cluster_namespace: "default".to_string(),
        agistack_image: "ghcr.io/s1366560/agistack-host:v1".to_string(),
        postgres_dump_key: "nightly/bk-1/postgres.dump".to_string(),
        postgres_dump_sha256: sha256_bytes_hex(b"dump"),
        postgres_dump_bytes: 4,
        s3_source_prefix: Some("prod-data".to_string()),
        s3_objects: vec![
            BackupS3Object {
                relative_key: "keep.txt".to_string(),
                backup_key: "nightly/bk-1/s3/keep.txt".to_string(),
                sha256: sha256_bytes_hex(b"new-keep"),
                bytes: 8,
            },
            BackupS3Object {
                relative_key: "second.txt".to_string(),
                backup_key: "nightly/bk-1/s3/second.txt".to_string(),
                sha256: sha256_bytes_hex(b"new-second"),
                bytes: 10,
            },
        ],
        vault_key_fingerprint: None,
    };

    // 1. Mid-restore PUT failure on the second object MUST NOT have deleted surplus keys!
    let mut failing_source = CountingTransferStore::new(source_mem);
    failing_source.fail_put_key = Some("prod-data/second.txt".to_string());
    let err = restore_s3_objects(
        &failing_source,
        &backup_mem,
        &S3RestoreParams {
            source_bucket: "shared",
            source_prefix: Some("prod-data"),
            backup_bucket: "shared",
            backup_prefix: Some("nightly"),
            manifest_key: "nightly/bk-1/manifest.json",
            manifest: &manifest,
            purge_before_restore: true,
        },
    )
    .await
    .expect_err("mid-restore PUT failure must fail");
    assert!(err.contains("injected mid-restore PUT failure"));
    let snap_after_fail = failing_source.inner.snapshot();
    assert_eq!(
        snap_after_fail
            .get("prod-data/surplus-1.txt")
            .map(Vec::as_slice),
        Some(b"stale-1".as_slice()),
        "pre-existing target objects must NOT be purged when restore fails mid-way"
    );
    assert_eq!(
        snap_after_fail
            .get("prod-data/surplus-2.txt")
            .map(Vec::as_slice),
        Some(b"stale-2".as_slice()),
    );
    assert_eq!(failing_source.batch_delete_calls.load(Ordering::SeqCst), 0);

    // 2. When all upserts succeed, ONLY the 2 surplus keys are deleted via delete_keys_batch!
    failing_source.fail_put_key = None;
    let outcome = restore_s3_objects(
        &failing_source,
        &backup_mem,
        &S3RestoreParams {
            source_bucket: "shared",
            source_prefix: Some("prod-data"),
            backup_bucket: "shared",
            backup_prefix: Some("nightly"),
            manifest_key: "nightly/bk-1/manifest.json",
            manifest: &manifest,
            purge_before_restore: true,
        },
    )
    .await
    .expect("purge restore succeeds");
    assert_eq!(outcome.restored_count, 2);
    assert_eq!(
        outcome.purged_count, 2,
        "only surplus keys not in manifest must be purged"
    );
    assert_eq!(
        failing_source.batch_delete_calls.load(Ordering::SeqCst),
        1,
        "surplus purge must use batched DeleteObjects"
    );
    let snap_ok = failing_source.inner.snapshot();
    assert!(!snap_ok.contains_key("prod-data/surplus-1.txt"));
    assert!(!snap_ok.contains_key("prod-data/surplus-2.txt"));
    assert_eq!(
        snap_ok.get("prod-data/keep.txt").map(Vec::as_slice),
        Some(b"new-keep".as_slice())
    );
    assert_eq!(
        snap_ok.get("prod-data/second.txt").map(Vec::as_slice),
        Some(b"new-second".as_slice())
    );
    assert_eq!(
        snap_ok.get("other-prefix/untouched.txt").map(Vec::as_slice),
        Some(b"safe".as_slice())
    );
}

#[tokio::test]
async fn restore_downloads_each_s3_object_once_and_hot_backup_skips_no_such_key() {
    // 1. Hot backup skips concurrently deleted object (`None` / `NoSuchKey`) instead of aborting.
    let src_mem = MemoryObjectTransferStore::default();
    src_mem.seed("prod-data/live.txt", b"live-data".to_vec());
    src_mem.seed("prod-data/ephemeral.txt", b"gone-mid-scan".to_vec());
    let mut hot_src = CountingTransferStore::new(src_mem);
    hot_src.missing_on_get_key = Some("prod-data/ephemeral.txt".to_string());
    let bk_store = MemoryObjectTransferStore::default();

    let copied = backup_s3_objects(&hot_src, &bk_store, Some("prod-data"), "nightly/bk-hot")
        .await
        .expect("hot backup must skip concurrently vanished object cleanly");
    assert_eq!(copied.len(), 1);
    assert_eq!(copied[0].relative_key, "live.txt");

    // 2. Full non-validate-only restore downloads each S3 object ONCE (not 2x).
    let tmp = tempfile::tempdir().expect("tempdir");
    let src_store = MemoryObjectTransferStore::default();
    src_store.seed("prod-data/a.bin", b"payload-alpha".to_vec());
    src_store.seed("prod-data/b.bin", b"payload-beta".to_vec());
    let bk_inner = MemoryObjectTransferStore::default();

    let backup_env = BackupExecEnv {
        backup_id: "bk-once".to_string(),
        cluster_name: "prod".to_string(),
        cluster_namespace: "default".to_string(),
        cluster_image: "ghcr.io/s1366560/agistack-host:v1".to_string(),
        include_s3_artifacts: true,
        database_url: "postgres://agistack:pw@pg.internal:5432/agistack".to_string(),
        pg_project_id: "default".to_string(),
        vault_master_key: None,
        source_s3: Some(test_s3("data", Some("prod-data"))),
        backup_s3: test_s3("backups", Some("nightly")),
        scratch_dir: tmp.path().join("bk-scratch"),
        termination_log_path: tmp.path().join("bk-term.json"),
        max_dump_bytes: 1024 * 1024,
        max_object_bytes: 1024 * 1024,
    };
    let bk_summary = run_backup_with_deps(&backup_env, &NoopPgRunner, Some(&src_store), &bk_inner)
        .await
        .expect("backup succeeds");

    let counting_backup = CountingTransferStore::new(bk_inner);
    let target_store = MemoryObjectTransferStore::default();
    let restore_env = RestoreExecEnv {
        restore_name: "rs-once".to_string(),
        cluster_name: "prod".to_string(),
        cluster_namespace: "default".to_string(),
        manifest_key: bk_summary.manifest_key.unwrap(),
        restore_s3_artifacts: true,
        purge_s3_prefix_before_restore: false,
        ignore_vault_key_mismatch: true,
        ignore_s3_prefix_mismatch: false,
        validate_only: false,
        database_url: "postgres://agistack:pw@pg.internal:5432/agistack".to_string(),
        pg_project_id: "default".to_string(),
        vault_master_key: None,
        source_s3: Some(test_s3("data", Some("prod-data"))),
        backup_s3: test_s3("backups", Some("nightly")),
        scratch_dir: tmp.path().join("rs-scratch"),
        termination_log_path: tmp.path().join("rs-term.json"),
        max_dump_bytes: 1024 * 1024,
        max_object_bytes: 1024 * 1024,
    };
    run_restore_with_deps(
        &restore_env,
        &NoopPgRunner,
        Some(&target_store),
        &counting_backup,
    )
    .await
    .expect("restore succeeds");

    assert_eq!(
        counting_backup.get_count("nightly/bk-once/s3/a.bin"),
        1,
        "non-validate-only restore must download each S3 object exactly once"
    );
    assert_eq!(
        counting_backup.get_count("nightly/bk-once/s3/b.bin"),
        1,
        "non-validate-only restore must download each S3 object exactly once"
    );
}

#[tokio::test]
async fn pg_multihost_allowlisted_params_and_pg_dump_lock_wait_timeout() {
    use std::os::unix::fs::PermissionsExt;

    let conn = PgConnectionConfig::parse_database_url(
        "postgres://agistack:s3cr3t@pg1.internal:5432,pg2.internal:5433/agistack?sslmode=verify-full&channel_binding=require&target_session_attrs=read-write&options=-c%20statement_timeout%3D30000&unknown_unsafe_param=dropme",
    )
    .expect("multi-host libpq URL must parse cleanly");
    assert_eq!(conn.host, "pg1.internal,pg2.internal");
    assert_eq!(conn.port, 5432);
    assert_eq!(
        conn.hosts,
        vec![
            ("pg1.internal".to_string(), 5432),
            ("pg2.internal".to_string(), 5433),
        ]
    );
    assert_eq!(conn.sslmode.as_deref(), Some("verify-full"));
    assert_eq!(conn.channel_binding.as_deref(), Some("require"));
    assert_eq!(conn.target_session_attrs.as_deref(), Some("read-write"));
    assert_eq!(conn.options.as_deref(), Some("-c statement_timeout=30000"));

    let pgpass = conn.format_pgpass_line().expect("pgpass lines");
    assert!(pgpass.contains("pg1.internal:5432:agistack:agistack:s3cr3t"));
    assert!(pgpass.contains("pg2.internal:5433:agistack:agistack:s3cr3t"));

    // Verify invalid channel_binding or target_session_attrs rejected.
    assert!(PgConnectionConfig::parse_database_url(
        "postgres://agistack:pw@pg1:5432/db?channel_binding=bogus"
    )
    .is_err());
    assert!(PgConnectionConfig::parse_database_url(
        "postgres://agistack:pw@pg1:5432/db?target_session_attrs=invalid"
    )
    .is_err());

    // Verify IPv6 multi-host URL parses cleanly.
    let v6 = PgConnectionConfig::parse_database_url(
        "postgresql://u:p@[::1]:5432,[2001:db8::1]:5434/agistack",
    )
    .expect("IPv6 multi-host URL");
    assert_eq!(
        v6.hosts,
        vec![("::1".to_string(), 5432), ("2001:db8::1".to_string(), 5434)]
    );

    // Verify SystemPgTools::dump passes --lock-wait-timeout=60000 and multi-host PGHOST/PGPORT/PGCHANNELBINDING/PGTARGETSESSIONATTRS/PGOPTIONS.
    let tmp = tempfile::tempdir().expect("tempdir");
    let capture = tmp.path().join("capture.txt");
    let fake_dump = tmp.path().join("fake-pg-dump.sh");
    let script = format!(
        "#!/bin/sh\nset -eu\n\
         printf 'ARGS=%s\\nPGHOST=%s\\nPGPORT=%s\\nCB=%s\\nTSA=%s\\nOPTS=%s\\n' \
         \"$*\" \"$PGHOST\" \"$PGPORT\" \"${{PGCHANNELBINDING:-}}\" \"${{PGTARGETSESSIONATTRS:-}}\" \"${{PGOPTIONS:-}}\" > \"{}\"\n\
         for a in \"$@\"; do case \"$a\" in --file=*) printf 'PGDMP' > \"${{a#--file=}}\" ;; esac; done\n",
        capture.display()
    );
    fs::write(&fake_dump, script).unwrap();
    fs::set_permissions(&fake_dump, fs::Permissions::from_mode(0o700)).unwrap();

    let tools = SystemPgTools {
        pg_dump_bin: fake_dump,
        ..Default::default()
    };
    let dump_path = tmp.path().join("out.dump");
    tools.dump(&conn, &dump_path, tmp.path()).await.unwrap();
    let captured = fs::read_to_string(&capture).unwrap();
    assert!(
        captured.contains("--lock-wait-timeout=60000"),
        "pg_dump must pass --lock-wait-timeout=60000, got:\n{captured}"
    );
    assert!(captured.contains("PGHOST=pg1.internal,pg2.internal"));
    assert!(captured.contains("PGPORT=5432,5433"));
    assert!(captured.contains("CB=require"));
    assert!(captured.contains("TSA=read-write"));
    assert!(captured.contains("OPTS=-c statement_timeout=30000"));
}

#[test]
fn backup_exec_env_defaults_s3_max_retry_attempts_and_honors_stream_idle_timeout() {
    let vars = BTreeMap::from([
        ("AGISTACK_BACKUP_ID", "bk-1"),
        ("AGISTACK_CLUSTER_NAME", "prod"),
        ("AGISTACK_CLUSTER_NAMESPACE", "default"),
        (
            "AGISTACK_CLUSTER_IMAGE",
            "ghcr.io/s1366560/agistack-host:v1",
        ),
        ("AGISTACK_BACKUP_INCLUDE_S3", "0"),
        ("DATABASE_URL", "postgres://u:p@pg:5432/agistack"),
        ("AGISTACK_BACKUP_S3_BUCKET", "backups"),
        ("AGISTACK_BACKUP_S3_ACCESS_KEY", "ak"),
        ("AGISTACK_BACKUP_S3_SECRET_KEY", "sk"),
        ("AGISTACK_S3_STREAM_IDLE_TIMEOUT_MS", "45000"),
    ]);
    let env = BackupExecEnv::from_lookup(|k| vars.get(k).map(|v| (*v).to_string()))
        .expect("parse BackupExecEnv");
    assert_eq!(
        env.backup_s3.max_retry_attempts,
        Some(3),
        "backup/restore/cleanup S3 clients must default max_retry_attempts to Some(3)"
    );
    assert_eq!(env.backup_s3.stream_idle_timeout_ms, Some(45_000));
}
