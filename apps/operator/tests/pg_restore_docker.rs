//! Real PostgreSQL 16 integration tests for atomic cross-migration restore (`P0-O2`),
//! atomic rollback on mid-restore SQL error, and non-`plpgsql` extension handling (`P1-O5`).
//!
//! Run against a disposable PostgreSQL 16 container:
//! ```bash
//! TEST_DATABASE_URL="postgres://postgres:test@127.0.0.1:5432/postgres" \
//!   cargo test --locked -p agistack-operator --test pg_restore_docker -- --ignored --nocapture
//! ```

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use agistack_operator::backup_exec::{PgConnectionConfig, PgToolRunner, SystemPgTools};

fn test_database_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL must be set to run pg_restore_docker integration tests")
}

fn database_url_for_role(base_url: &str, user: &str, password: &str, db_name: &str) -> String {
    let mut url = url::Url::parse(base_url).expect("parse TEST_DATABASE_URL");
    url.set_username(user).expect("set username");
    url.set_password(Some(password)).expect("set password");
    url.set_path(&format!("/{db_name}"));
    url.to_string()
}

fn database_url_for_db(base_url: &str, db_name: &str) -> String {
    let mut url = url::Url::parse(base_url).expect("parse TEST_DATABASE_URL");
    url.set_path(&format!("/{db_name}"));
    url.to_string()
}

fn run_psql_sql(db_url: &str, sql: &str) -> String {
    let output = Command::new("psql")
        .args([
            "--no-psqlrc",
            "--tuples-only",
            "--no-align",
            "--set=ON_ERROR_STOP=1",
            "--dbname",
            db_url,
            "--command",
            sql,
        ])
        .output()
        .expect("execute psql");
    assert!(
        output.status.success(),
        "psql failed ({}):\nSQL:\n{sql}\nSTDERR:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn recreate_db(admin_url: &str, db_name: &str, owner: Option<&str>) {
    run_psql_sql(
        admin_url,
        &format!(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '{db_name}' AND pid <> pg_backend_pid();"
        ),
    );
    run_psql_sql(
        admin_url,
        &format!("DROP DATABASE IF EXISTS \"{db_name}\";"),
    );
    match owner {
        Some(role) => {
            run_psql_sql(
                admin_url,
                &format!("CREATE DATABASE \"{db_name}\" OWNER \"{role}\";"),
            );
            let db_url = database_url_for_db(admin_url, db_name);
            run_psql_sql(
                &db_url,
                &format!("ALTER SCHEMA public OWNER TO \"{role}\";"),
            );
        }
        None => {
            run_psql_sql(admin_url, &format!("CREATE DATABASE \"{db_name}\";"));
        }
    }
}

fn ensure_non_superuser_role(admin_url: &str, role: &str, password: &str) {
    run_psql_sql(
        admin_url,
        &format!(
            "DO $$ BEGIN \
               IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '{role}') THEN \
                 CREATE ROLE \"{role}\" LOGIN PASSWORD '{password}' NOSUPERUSER NOCREATEDB NOCREATEROLE; \
               END IF; \
             END $$;"
        ),
    );
}

const V1_SCHEMA_AND_DATA_SQL: &str = r#"
CREATE TYPE public.session_state AS ENUM ('active', 'archived');
CREATE SEQUENCE public.audit_seq START 100;

CREATE TABLE public._sqlx_migrations (
    version bigint PRIMARY KEY,
    description text NOT NULL
);
CREATE TABLE public.tenants (
    id text PRIMARY KEY,
    name text NOT NULL
);
CREATE TABLE public.users (
    id text PRIMARY KEY,
    tenant_id text NOT NULL REFERENCES public.tenants(id),
    email text NOT NULL
);
CREATE TABLE public.session_headers (
    id text PRIMARY KEY,
    tenant_id text NOT NULL REFERENCES public.tenants(id),
    user_id text NOT NULL REFERENCES public.users(id),
    state public.session_state NOT NULL DEFAULT 'active'
);

CREATE VIEW public.active_sessions AS
SELECT id, tenant_id, user_id FROM public.session_headers WHERE state = 'active';

CREATE FUNCTION public.session_label(sid text) RETURNS text
LANGUAGE sql STABLE AS $$ SELECT 'session:' || sid; $$;

INSERT INTO public._sqlx_migrations VALUES (1, 'v1_initial');
INSERT INTO public.tenants VALUES ('t-1', 'Acme V1');
INSERT INTO public.users VALUES ('u-1', 't-1', 'alice@v1.test');
INSERT INTO public.session_headers VALUES ('s-1', 't-1', 'u-1', 'active');
"#;

const V2_POST_BACKUP_MIGRATION_SQL: &str = r#"
CREATE TYPE public.v2_audit_kind AS ENUM ('login', 'export');
CREATE TABLE public.v2_post_backup_audit (
    id bigserial PRIMARY KEY,
    tenant_id text NOT NULL REFERENCES public.tenants(id),
    user_id text NOT NULL REFERENCES public.users(id),
    session_id text NOT NULL REFERENCES public.session_headers(id),
    kind public.v2_audit_kind NOT NULL,
    note text NOT NULL
);
CREATE VIEW public.v2_audit_summary AS SELECT tenant_id, note FROM public.v2_post_backup_audit;
CREATE FUNCTION public.v2_extra_fn() RETURNS integer LANGUAGE sql AS $$ SELECT 42; $$;

INSERT INTO public._sqlx_migrations VALUES (2, 'v2_audit_fk');
UPDATE public.tenants SET name = 'Acme V2 Mutated' WHERE id = 't-1';
INSERT INTO public.v2_post_backup_audit (tenant_id, user_id, session_id, kind, note)
VALUES ('t-1', 'u-1', 's-1', 'export', 'v2-must-survive');
"#;

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL pointing to a real PostgreSQL 16 server"]
async fn cross_migration_v1_backup_restores_atomically_over_v2_fk_schema_for_superuser_and_non_superuser(
) {
    let admin_url = test_database_url();
    ensure_non_superuser_role(&admin_url, "agistack_app_test", "app_test_pw_123");

    let cases: [(&str, Option<(&str, &str)>); 2] = [
        ("agistack_pr1c_v1v2_su", None),
        (
            "agistack_pr1c_v1v2_nonsu",
            Some(("agistack_app_test", "app_test_pw_123")),
        ),
    ];

    let tools = SystemPgTools::default();

    for (db_name, role_opt) in cases {
        recreate_db(&admin_url, db_name, role_opt.map(|(u, _)| u));
        let db_url = match role_opt {
            Some((u, p)) => database_url_for_role(&admin_url, u, p, db_name),
            None => database_url_for_db(&admin_url, db_name),
        };
        let conn = PgConnectionConfig::parse_database_url(&db_url).expect("parse db url");

        // 1. Apply v1 schema & data, then take real pg_dump.
        run_psql_sql(&db_url, V1_SCHEMA_AND_DATA_SQL);
        let tmp = tempfile::tempdir().expect("tempdir");
        let dump_path = tmp.path().join("v1.dump");
        tools
            .dump(&conn, &dump_path, tmp.path())
            .await
            .expect("real pg_dump of v1 schema succeeds");

        // 2. Apply v2 migration adding post-backup FK table referencing tenants/users/session_headers.
        run_psql_sql(&db_url, V2_POST_BACKUP_MIGRATION_SQL);
        assert_eq!(
            run_psql_sql(&db_url, "SELECT name FROM public.tenants WHERE id = 't-1';"),
            "Acme V2 Mutated"
        );
        assert_eq!(
            run_psql_sql(&db_url, "SELECT count(*) FROM public.v2_post_backup_audit;"),
            "1"
        );

        // 3. Run real atomic single-transaction restore of v1 dump over v2 schema!
        tools
            .restore(&conn, &dump_path, tmp.path())
            .await
            .unwrap_or_else(|err| panic!("cross-migration restore failed for {db_name}: {err}"));

        // 4. Verify v2 objects are cleanly gone and v1 rows/views/functions are restored verbatim!
        assert_eq!(
            run_psql_sql(
                &db_url,
                "SELECT to_regclass('public.v2_post_backup_audit');"
            ),
            "",
            "v2 FK table must be dropped during cross-migration restore ({db_name})"
        );
        assert_eq!(
            run_psql_sql(&db_url, "SELECT to_regclass('public.v2_audit_summary');"),
            ""
        );
        assert_eq!(
            run_psql_sql(
                &db_url,
                "SELECT count(*) FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = 'public' AND p.proname = 'v2_extra_fn';"
            ),
            "0"
        );
        assert_eq!(
            run_psql_sql(
                &db_url,
                "SELECT count(*) FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace WHERE n.nspname = 'public' AND t.typname = 'v2_audit_kind';"
            ),
            "0"
        );
        assert_eq!(
            run_psql_sql(&db_url, "SELECT name FROM public.tenants WHERE id = 't-1';"),
            "Acme V1"
        );
        assert_eq!(
            run_psql_sql(&db_url, "SELECT count(*) FROM public._sqlx_migrations;"),
            "1"
        );
        assert_eq!(
            run_psql_sql(&db_url, "SELECT public.session_label('s-1');"),
            "session:s-1"
        );
        assert_eq!(
            run_psql_sql(&db_url, "SELECT count(*) FROM public.active_sessions;"),
            "1"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL pointing to a real PostgreSQL 16 server"]
async fn mid_restore_sql_error_rolls_back_atomically_leaving_v2_tables_intact() {
    use std::os::unix::fs::PermissionsExt;

    let admin_url = test_database_url();
    let db_name = "agistack_pr1c_rollback";
    recreate_db(&admin_url, db_name, None);
    let db_url = database_url_for_db(&admin_url, db_name);
    let conn = PgConnectionConfig::parse_database_url(&db_url).expect("parse db url");

    // 1. Dump v1 schema.
    run_psql_sql(&db_url, V1_SCHEMA_AND_DATA_SQL);
    let tmp = tempfile::tempdir().expect("tempdir");
    let dump_path = tmp.path().join("v1.dump");
    SystemPgTools::default()
        .dump(&conn, &dump_path, tmp.path())
        .await
        .expect("pg_dump v1");

    // 2. Apply v2 migration with sentinel data that MUST survive an aborted restore.
    run_psql_sql(&db_url, V2_POST_BACKUP_MIGRATION_SQL);

    // 3. Wrap real pg_restore so --file=- injects a failing SQL statement AFTER real restore SQL.
    let wrapper = tmp.path().join("fault-pg-restore.sh");
    fs::write(
        &wrapper,
        "#!/bin/sh\nset -eu\n\
         if [ \"$1\" = \"--version\" ] || [ \"$1\" = \"--list\" ]; then\n\
           exec pg_restore \"$@\"\n\
         fi\n\
         pg_restore \"$@\"\n\
         printf '\\nINSERT INTO public.nonexistent_fault_injection_table VALUES (1);\\n'\n",
    )
    .expect("write wrapper");
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).expect("chmod wrapper");

    let faulty_tools = SystemPgTools {
        pg_dump_bin: PathBuf::from("pg_dump"),
        pg_restore_bin: wrapper,
        psql_bin: PathBuf::from("psql"),
    };

    let err = faulty_tools
        .restore(&conn, &dump_path, tmp.path())
        .await
        .expect_err("mid-restore SQL error must fail closed");
    assert!(
        err.contains("nonexistent_fault_injection_table"),
        "expected injected SQL error in stderr, got: {err}"
    );

    // 4. Verify atomic --single-transaction rollback preserved ALL v2 tables and rows!
    assert_eq!(
        run_psql_sql(&db_url, "SELECT name FROM public.tenants WHERE id = 't-1';"),
        "Acme V2 Mutated"
    );
    assert_eq!(
        run_psql_sql(&db_url, "SELECT note FROM public.v2_post_backup_audit;"),
        "v2-must-survive"
    );
    assert_eq!(
        run_psql_sql(&db_url, "SELECT count(*) FROM public._sqlx_migrations;"),
        "2"
    );
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL pointing to a real PostgreSQL 16 server"]
async fn pg_restore_exiting_nonzero_mid_stream_never_commits_partial_restore() {
    use std::os::unix::fs::PermissionsExt;

    let admin_url = test_database_url();
    let db_name = "agistack_pr1c_partial_exit";
    recreate_db(&admin_url, db_name, None);
    let db_url = database_url_for_db(&admin_url, db_name);
    let conn = PgConnectionConfig::parse_database_url(&db_url).expect("parse db url");

    // 1. Dump v1 schema so pg_restore --list produces a valid TOC.
    run_psql_sql(&db_url, V1_SCHEMA_AND_DATA_SQL);
    let tmp = tempfile::tempdir().expect("tempdir");
    let dump_path = tmp.path().join("v1.dump");
    SystemPgTools::default()
        .dump(&conn, &dump_path, tmp.path())
        .await
        .expect("pg_dump v1");

    // 2. Apply v2 migration with sentinel data that MUST survive if pg_restore dies mid-stream.
    run_psql_sql(&db_url, V2_POST_BACKUP_MIGRATION_SQL);

    // 3. Synthetic pg_restore wrapper emits 100% valid partial SQL at a statement boundary
    // (after PRE_RESTORE_CLEANUP_SQL has dropped v2 tables inside the open transaction) and then
    // exits non-zero (simulating OOM-kill / corrupt archive block mid-stream).
    let wrapper = tmp.path().join("partial-exit-pg-restore.sh");
    fs::write(
        &wrapper,
        "#!/bin/sh\nset -eu\n\
         if [ \"$1\" = \"--version\" ] || [ \"$1\" = \"--list\" ]; then\n\
           exec pg_restore \"$@\"\n\
         fi\n\
         printf 'CREATE TABLE public.partial_v1_table (id int PRIMARY KEY);\\n'\n\
         printf 'INSERT INTO public.partial_v1_table VALUES (1);\\n'\n\
         printf 'pg_restore: error: simulated mid-stream archive truncation\\n' >&2\n\
         exit 1\n",
    )
    .expect("write partial-exit wrapper");
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).expect("chmod wrapper");

    let faulty_tools = SystemPgTools {
        pg_dump_bin: PathBuf::from("pg_dump"),
        pg_restore_bin: wrapper,
        psql_bin: PathBuf::from("psql"),
    };

    let err = faulty_tools
        .restore(&conn, &dump_path, tmp.path())
        .await
        .expect_err("non-zero pg_restore exit mid-stream must fail closed");
    assert!(
        err.contains("pg_restore failed")
            && err.contains("simulated mid-stream archive truncation"),
        "expected pg_restore failure diagnostic, got: {err}"
    );

    // 4. Verify transaction was rolled back (NOT committed!) so ALL v2 tables & rows remain intact
    // and partial_v1_table was NEVER committed!
    assert_eq!(
        run_psql_sql(&db_url, "SELECT to_regclass('public.partial_v1_table');"),
        "",
        "partial table from failed pg_restore must never be committed"
    );
    assert_eq!(
        run_psql_sql(&db_url, "SELECT name FROM public.tenants WHERE id = 't-1';"),
        "Acme V2 Mutated"
    );
    assert_eq!(
        run_psql_sql(&db_url, "SELECT note FROM public.v2_post_backup_audit;"),
        "v2-must-survive"
    );
    assert_eq!(
        run_psql_sql(&db_url, "SELECT count(*) FROM public._sqlx_migrations;"),
        "2"
    );
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL pointing to a real PostgreSQL 16 server"]
async fn non_plpgsql_extension_preinstalled_auto_installed_and_missing_fail_closed() {
    use std::os::unix::fs::PermissionsExt;

    let admin_url = test_database_url();
    ensure_non_superuser_role(&admin_url, "agistack_ext_user", "ext_user_pw_456");

    // Sub-case A: Pre-installed extension (pg_trgm) + non-superuser role preserves extension objects
    // and strips CREATE EXTENSION from TOC cleanly.
    let db_a = "agistack_pr1c_ext_nonsu";
    recreate_db(&admin_url, db_a, Some("agistack_ext_user"));
    let db_a_admin = database_url_for_db(&admin_url, db_a);
    run_psql_sql(&db_a_admin, "CREATE EXTENSION pg_trgm;");

    let db_a_user = database_url_for_role(&admin_url, "agistack_ext_user", "ext_user_pw_456", db_a);
    run_psql_sql(
        &db_a_user,
        "CREATE TABLE public.docs (id int PRIMARY KEY, body text NOT NULL);\
         CREATE INDEX idx_docs_trgm ON public.docs USING gin (body gin_trgm_ops);\
         INSERT INTO public.docs VALUES (1, 'semantic vector search');",
    );

    let tmp = tempfile::tempdir().expect("tempdir");
    let ext_dump = tmp.path().join("with-trgm.dump");
    let conn_a = PgConnectionConfig::parse_database_url(&db_a_user).expect("parse db_a_user");
    let tools = SystemPgTools::default();
    tools
        .dump(&conn_a, &ext_dump, tmp.path())
        .await
        .expect("dump with pg_trgm");

    // Mutate DB and restore AS NON-SUPERUSER
    run_psql_sql(
        &db_a_user,
        "CREATE TABLE public.extra_after_backup (id int PRIMARY KEY);\
         UPDATE public.docs SET body = 'mutated' WHERE id = 1;",
    );
    tools
        .restore(&conn_a, &ext_dump, tmp.path())
        .await
        .expect("non-superuser restore with pre-installed pg_trgm succeeds");
    assert_eq!(
        run_psql_sql(&db_a_user, "SELECT body FROM public.docs WHERE id = 1;"),
        "semantic vector search"
    );
    assert_eq!(
        run_psql_sql(
            &db_a_user,
            "SELECT to_regclass('public.extra_after_backup');"
        ),
        ""
    );
    assert_eq!(
        run_psql_sql(
            &db_a_user,
            "SELECT count(*) FROM pg_extension WHERE extname = 'pg_trgm';"
        ),
        "1"
    );

    // Sub-case B: Fresh DB WITHOUT pg_trgm -> superuser restore auto-installs pg_trgm before restore!
    let db_b = "agistack_pr1c_ext_autoinstall";
    recreate_db(&admin_url, db_b, None);
    let db_b_url = database_url_for_db(&admin_url, db_b);
    let conn_b = PgConnectionConfig::parse_database_url(&db_b_url).expect("parse db_b");
    tools
        .restore(&conn_b, &ext_dump, tmp.path())
        .await
        .expect("superuser restore auto-installs absent pg_trgm");
    assert_eq!(
        run_psql_sql(
            &db_b_url,
            "SELECT count(*) FROM pg_extension WHERE extname = 'pg_trgm';"
        ),
        "1"
    );
    assert_eq!(
        run_psql_sql(&db_b_url, "SELECT body FROM public.docs WHERE id = 1;"),
        "semantic vector search"
    );

    // Sub-case C: Dump requiring an unavailable extension fails closed BEFORE dropping existing tables!
    run_psql_sql(
        &db_b_url,
        "CREATE TABLE public.sentinel_keep (val text PRIMARY KEY);\
         INSERT INTO public.sentinel_keep VALUES ('untouched');",
    );
    let missing_ext_wrapper = tmp.path().join("missing-ext-pg-restore.sh");
    fs::write(
        &missing_ext_wrapper,
        "#!/bin/sh\nset -eu\n\
         if [ \"$1\" = \"--list\" ]; then\n\
           pg_restore \"$@\"\n\
           printf '999; 3079 99999 EXTENSION - nonexistent_vector_ext \\n'\n\
           exit 0\n\
         fi\n\
         exec pg_restore \"$@\"\n",
    )
    .expect("write missing-ext wrapper");
    fs::set_permissions(&missing_ext_wrapper, fs::Permissions::from_mode(0o700)).expect("chmod");

    let missing_ext_tools = SystemPgTools {
        pg_dump_bin: PathBuf::from("pg_dump"),
        pg_restore_bin: missing_ext_wrapper,
        psql_bin: PathBuf::from("psql"),
    };
    let err = missing_ext_tools
        .restore(&conn_b, &ext_dump, tmp.path())
        .await
        .expect_err("unavailable extension must fail closed");
    assert!(
        err.contains("nonexistent_vector_ext") && err.contains("CREATE EXTENSION"),
        "expected clear missing-extension error, got: {err}"
    );
    assert_eq!(
        run_psql_sql(&db_b_url, "SELECT val FROM public.sentinel_keep;"),
        "untouched",
        "existing tables must remain untouched when required extension is unavailable"
    );
}
