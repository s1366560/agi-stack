//! TDD regression tests for Pillar 2:
//! - P0-O2: Atomic `--single-transaction` PG restore with pre-restore non-extension schema cleanup
//! - P1-O5: `pgvector` / non-`plpgsql` extension preservation & pre-restore `pg_extension` probe
//! - P1-O11: Cross-cluster `storage.s3.keyPrefix` mismatch guard + `ignoreS3PrefixMismatch` override

use std::fs;
use std::path::PathBuf;

use agistack_storage_s3::S3Config;

use super::manifest::compute_vault_key_fingerprint;
use super::pg_tools::{filter_pg_restore_toc, PgConnectionConfig, PgToolRunner, SystemPgTools};
use super::s3_sync::test_support::MemoryObjectTransferStore;
use super::{
    run_backup_with_deps, run_restore_with_deps, BackupExecEnv, RestoreExecEnv,
    DEFAULT_TRANSFER_MAX_DUMP_BYTES, DEFAULT_TRANSFER_MAX_OBJECT_BYTES,
};

struct NoopPgRunner {
    restore_calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl PgToolRunner for NoopPgRunner {
    async fn dump(
        &self,
        _conn: &PgConnectionConfig,
        dump_path: &std::path::Path,
        _scratch_dir: &std::path::Path,
    ) -> Result<(), String> {
        fs::write(dump_path, b"PGDMP-TEST-DATA").map_err(|e| e.to_string())
    }

    async fn restore(
        &self,
        _conn: &PgConnectionConfig,
        _dump_path: &std::path::Path,
        _scratch_dir: &std::path::Path,
    ) -> Result<(), String> {
        self.restore_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

fn s3_cfg(bucket: &str, prefix: Option<&str>) -> S3Config {
    let mut cfg = S3Config::new(bucket, "us-east-1", "ak-test", "sk-test");
    cfg.key_prefix = prefix.map(str::to_string);
    cfg
}

#[test]
fn filter_pg_restore_toc_preserves_pgvector_and_only_strips_plpgsql_and_extension_comments() {
    let raw_toc = "\
; Archive created
1; 3079 13500 EXTENSION - plpgsql
2; 3079 16385 EXTENSION - pgcrypto
3; 3079 16422 EXTENSION - vector
4; 3079 16425 EXTENSION - \"uuid-ossp\"
5; 0 0 COMMENT - EXTENSION plpgsql
6; 0 0 COMMENT - EXTENSION vector
7; 0 0 COMMENT public EXTENSION pg_trgm
215; 1259 16500 TABLE public sessions agistack
";
    let filtered = filter_pg_restore_toc(raw_toc);
    assert!(
        !filtered.contains("EXTENSION - plpgsql"),
        "plpgsql extension entry must be stripped:\n{filtered}"
    );
    assert!(
        !filtered.contains("COMMENT - EXTENSION"),
        "extension comment entries must be stripped:\n{filtered}"
    );
    assert!(
        !filtered.contains("COMMENT public EXTENSION"),
        "schema-qualified extension comment must be stripped:\n{filtered}"
    );
    assert!(
        filtered.contains("2; 3079 16385 EXTENSION - pgcrypto"),
        "non-plpgsql extension pgcrypto must be preserved:\n{filtered}"
    );
    assert!(
        filtered.contains("3; 3079 16422 EXTENSION - vector"),
        "non-plpgsql extension vector must be preserved:\n{filtered}"
    );
    assert!(
        filtered.contains("4; 3079 16425 EXTENSION - \"uuid-ossp\""),
        "quoted non-plpgsql extension uuid-ossp must be preserved:\n{filtered}"
    );
    assert!(filtered.contains("215; 1259 16500 TABLE public sessions agistack"));
}

#[tokio::test]
async fn restore_fails_closed_on_s3_key_prefix_mismatch_unless_overridden() {
    let tmp = tempfile::tempdir().unwrap();
    let term_log = tmp.path().join("term.json");
    let source_a = MemoryObjectTransferStore::default();
    let backup_store = MemoryObjectTransferStore::default();
    let target_b = MemoryObjectTransferStore::default();
    let pg = NoopPgRunner {
        restore_calls: std::sync::atomic::AtomicUsize::new(0),
    };
    let key = "42".repeat(32);
    let _ = compute_vault_key_fingerprint(&key).unwrap();

    source_a.seed("prod-a/artifacts/doc.txt", b"hello".to_vec());

    let bk_env = BackupExecEnv {
        backup_id: "bk-prefix-1".into(),
        cluster_name: "cluster-a".into(),
        cluster_namespace: "ns-a".into(),
        cluster_image: "ghcr.io/s1366560/agistack-host:v1.0.0".into(),
        include_s3_artifacts: true,
        database_url: "postgres://agi:pw@pg-a:5432/agistack".into(),
        pg_project_id: "default".into(),
        vault_master_key: Some(key.clone()),
        source_s3: Some(s3_cfg("bucket-a", Some("prod-a"))),
        backup_s3: s3_cfg("bucket-bk", Some("nightly")),
        max_dump_bytes: DEFAULT_TRANSFER_MAX_DUMP_BYTES,
        max_object_bytes: DEFAULT_TRANSFER_MAX_OBJECT_BYTES,
        scratch_dir: tmp.path().to_path_buf(),
        termination_log_path: term_log.clone(),
    };
    run_backup_with_deps(&bk_env, &pg, Some(&source_a), &backup_store)
        .await
        .expect("backup succeeds");

    // 1. --validate-only MUST reject keyPrefix mismatch when ignore_s3_prefix_mismatch == false
    let mut rs_env = RestoreExecEnv {
        restore_name: "rs-prefix-1".into(),
        cluster_name: "cluster-b".into(),
        cluster_namespace: "ns-b".into(),
        manifest_key: "nightly/bk-prefix-1/manifest.json".into(),
        restore_s3_artifacts: true,
        purge_s3_prefix_before_restore: false,
        ignore_vault_key_mismatch: false,
        ignore_s3_prefix_mismatch: false,
        validate_only: true,
        database_url: "postgres://agi:pw@pg-b:5432/agistack".into(),
        pg_project_id: "default".into(),
        vault_master_key: Some(key.clone()),
        source_s3: Some(s3_cfg("bucket-b", Some("prod-b"))),
        backup_s3: s3_cfg("bucket-bk", Some("nightly")),
        max_dump_bytes: DEFAULT_TRANSFER_MAX_DUMP_BYTES,
        max_object_bytes: DEFAULT_TRANSFER_MAX_OBJECT_BYTES,
        scratch_dir: tmp.path().to_path_buf(),
        termination_log_path: term_log.clone(),
    };
    let val_err = run_restore_with_deps(&rs_env, &pg, Some(&target_b), &backup_store)
        .await
        .expect_err("validate-only must fail closed on s3 keyPrefix mismatch");
    assert!(
        val_err.contains("keyPrefix") && val_err.contains("ignoreS3PrefixMismatch"),
        "expected actionable keyPrefix mismatch error, got: {val_err}"
    );
    assert_eq!(
        pg.restore_calls.load(std::sync::atomic::Ordering::SeqCst),
        0
    );

    // 2. Real restore MUST also fail closed in Phase 1 before touching PG
    rs_env.validate_only = false;
    let rs_err = run_restore_with_deps(&rs_env, &pg, Some(&target_b), &backup_store)
        .await
        .expect_err("restore must fail closed on s3 keyPrefix mismatch");
    assert!(rs_err.contains("keyPrefix"));
    assert_eq!(
        pg.restore_calls.load(std::sync::atomic::Ordering::SeqCst),
        0
    );

    // 3. Explicit ignore_s3_prefix_mismatch = true permits cross-prefix DR restore
    rs_env.ignore_s3_prefix_mismatch = true;
    let ok = run_restore_with_deps(&rs_env, &pg, Some(&target_b), &backup_store)
        .await
        .expect("override allows cross-prefix restore");
    assert!(ok.ok);
    assert_eq!(
        pg.restore_calls.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

#[cfg(unix)]
#[tokio::test]
async fn system_pg_tools_uses_single_transaction_cleanup_and_probes_extensions() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let capture_sql = tmp.path().join("psql-stdin.sql");
    let capture_args = tmp.path().join("psql-args.txt");
    let capture_toc = tmp.path().join("restore-toc.txt");
    let capture_create_ext = tmp.path().join("create-ext.txt");
    let installed_exts_file = tmp.path().join("installed-exts.txt");
    let create_ext_fail_file = tmp.path().join("create-ext-fail.txt");
    let fake_restore = tmp.path().join("fake-pg16-restore.sh");
    let fake_psql = tmp.path().join("fake-psql.sh");

    fs::write(&installed_exts_file, "plpgsql\nvector\n").unwrap();
    fs::write(&create_ext_fail_file, "no").unwrap();

    let restore_script = format!(
        "#!/bin/sh\nset -eu\n\
         if [ \"$1\" = \"--version\" ]; then\n\
           printf 'pg_restore (PostgreSQL) 16.16\\n'\n\
           exit 0\n\
         fi\n\
         if [ \"$1\" = \"--list\" ]; then\n\
           printf '; header\\n1; 3079 13500 EXTENSION - plpgsql\\n2; 3079 16422 EXTENSION - vector\\n3; 0 0 COMMENT - EXTENSION vector\\n10; 1259 16500 TABLE public sessions agistack\\n'\n\
           exit 0\n\
         fi\n\
         for a in \"$@\"; do\n\
           case \"$a\" in --use-list=*) cp \"${{a#--use-list=}}\" \"{}\" ;; esac\n\
         done\n\
         printf 'CREATE TABLE public.sessions (id text);\\n'\n",
        capture_toc.display()
    );
    fs::write(&fake_restore, restore_script).unwrap();
    fs::set_permissions(&fake_restore, fs::Permissions::from_mode(0o700)).unwrap();

    let psql_script = format!(
        "#!/bin/sh\nset -eu\n\
         for a in \"$@\"; do\n\
           case \"$a\" in\n\
             *pg_extension*)\n\
               cat \"{}\"\n\
               exit 0\n\
               ;;\n\
             *\"CREATE EXTENSION\"*)\n\
               printf '%s\\n' \"$a\" > \"{}\"\n\
               if [ \"$(cat \"{}\")\" = \"yes\" ]; then\n\
                 printf 'ERROR: extension \"vector\" is not available\\n' >&2\n\
                 exit 3\n\
               fi\n\
               exit 0\n\
               ;;\n\
           esac\n\
         done\n\
         printf '%s\\n' \"$*\" > \"{}\"\n\
         cat > \"{}\"\n",
        installed_exts_file.display(),
        capture_create_ext.display(),
        create_ext_fail_file.display(),
        capture_args.display(),
        capture_sql.display()
    );
    fs::write(&fake_psql, psql_script).unwrap();
    fs::set_permissions(&fake_psql, fs::Permissions::from_mode(0o700)).unwrap();

    let tools = SystemPgTools {
        pg_dump_bin: PathBuf::from("pg_dump"),
        pg_restore_bin: fake_restore,
        psql_bin: fake_psql,
    };
    let conn =
        PgConnectionConfig::parse_database_url("postgres://agi:pw@pg:5432/agistack").unwrap();
    let dump_path = tmp.path().join("postgres.dump");
    fs::write(&dump_path, b"PGDMP").unwrap();
    let scratch = tmp.path().join("scratch");
    fs::create_dir_all(&scratch).unwrap();

    // 1. vector already installed -> no CREATE EXTENSION run, vector stripped from TOC, atomic psql used!
    tools.restore(&conn, &dump_path, &scratch).await.unwrap();
    assert!(
        !capture_create_ext.exists(),
        "already-installed extension must not run CREATE EXTENSION"
    );
    let toc = fs::read_to_string(&capture_toc).unwrap();
    assert!(!toc.contains("EXTENSION - vector"));
    assert!(toc.contains("TABLE public sessions"));
    let psql_args = fs::read_to_string(&capture_args).unwrap();
    assert!(
        psql_args.contains("--single-transaction") && psql_args.contains("--set=ON_ERROR_STOP=1"),
        "restore must run inside single atomic psql transaction, got args: {psql_args}"
    );
    let sql = fs::read_to_string(&capture_sql).unwrap();
    assert!(
        sql.contains("pg_catalog.pg_depend") && sql.contains("deptype = 'e'"),
        "pre-restore cleanup SQL must preserve extension-owned objects:\n{sql}"
    );
    assert!(sql.contains("CREATE TABLE public.sessions (id text);"));

    // 2. vector NOT installed and CREATE EXTENSION fails -> fails closed BEFORE invoking restore psql!
    let _ = fs::remove_file(&capture_sql);
    fs::write(&installed_exts_file, "plpgsql\n").unwrap();
    fs::write(&create_ext_fail_file, "yes").unwrap();
    let err = tools
        .restore(&conn, &dump_path, &scratch)
        .await
        .expect_err("missing unavailable extension must fail closed");
    assert!(
        err.contains("vector") && err.contains("CREATE EXTENSION"),
        "expected actionable missing-extension error, got: {err}"
    );
    assert!(
        !capture_sql.exists(),
        "must not touch target schema when required extension cannot be installed"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn cancellation_kills_running_pg_subprocess_wipes_pgpass_and_writes_cancelled_summary() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    let tmp = tempfile::tempdir().unwrap();
    let started_flag = tmp.path().join("pg-dump-started");
    let released_flag = tmp.path().join("barrier-released");
    let fake_dump = tmp.path().join("slow-pg-dump.sh");
    let fake_psql = tmp.path().join("fake-psql.sh");
    let term_log = tmp.path().join("cancel-term.json");

    let script = format!(
        "#!/bin/sh\nset -eu\ntouch \"{}\"\nsleep 30\n",
        started_flag.display()
    );
    fs::write(&fake_dump, script).unwrap();
    fs::set_permissions(&fake_dump, fs::Permissions::from_mode(0o700)).unwrap();

    let psql_script = format!(
        "#!/bin/sh\nset -eu\ninput=\"$(cat)\"\ncase \"$input\" in\n  *DELETE*plugin_artifact_pins*)\n    touch \"{}\"\n    printf 'RELEASED=1\\n'\n    ;;\n  *)\n    printf 'ACQUIRED=0\\n'\n    ;;\nesac\n",
        released_flag.display()
    );
    fs::write(&fake_psql, psql_script).unwrap();
    fs::set_permissions(&fake_psql, fs::Permissions::from_mode(0o700)).unwrap();

    let tools = SystemPgTools {
        pg_dump_bin: fake_dump,
        pg_restore_bin: PathBuf::from("pg_restore"),
        psql_bin: fake_psql,
    };
    let backup_store = MemoryObjectTransferStore::default();
    let env = BackupExecEnv {
        backup_id: "bk-cancel".into(),
        cluster_name: "prod".into(),
        cluster_namespace: "ns".into(),
        cluster_image: "ghcr.io/s1366560/agistack-host:v1.0.0".into(),
        include_s3_artifacts: false,
        database_url: "postgres://agi:secret_cancel_pw@pg:5432/agistack".into(),
        pg_project_id: "default".into(),
        vault_master_key: None,
        source_s3: None,
        backup_s3: s3_cfg("backups", Some("nightly")),
        max_dump_bytes: DEFAULT_TRANSFER_MAX_DUMP_BYTES,
        max_object_bytes: DEFAULT_TRANSFER_MAX_OBJECT_BYTES,
        scratch_dir: tmp.path().to_path_buf(),
        termination_log_path: term_log.clone(),
    };

    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    let flag_wait = started_flag.clone();
    tokio::spawn(async move {
        for _ in 0..100 {
            if flag_wait.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        cancel_trigger.cancel();
    });

    let err = tokio::time::timeout(
        Duration::from_secs(5),
        super::run_backup_with_deps_cancellable(&env, &tools, None, &backup_store, cancel),
    )
    .await
    .expect("cancellation must terminate sleeping pg_dump promptly")
    .expect_err("cancelled backup must return Err");

    assert!(
        err.contains("cancelled"),
        "expected cancelled error, got: {err}"
    );
    assert!(!err.contains("secret_cancel_pw"));
    assert!(
        released_flag.exists(),
        "backup_snapshot barrier pin must be released even when pg_dump is cancelled"
    );

    // Verify no .pgpass file remains anywhere under scratch_dir and TerminationSummary is written.
    let mut stack = vec![tmp.path().to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                assert!(
                    !entry.file_name().to_string_lossy().contains("pgpass"),
                    "pgpass file leaked at {}",
                    path.display()
                );
            }
        }
    }

    let raw = fs::read_to_string(&term_log).expect("cancelled TerminationSummary written");
    let summary: super::TerminationSummary = serde_json::from_str(&raw).unwrap();
    assert!(!summary.ok);
    assert_eq!(summary.operation, "backup");
    assert!(summary.message.unwrap().contains("cancelled"));
}
