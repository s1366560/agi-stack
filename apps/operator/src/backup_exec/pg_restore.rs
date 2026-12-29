//! Atomic single-transaction PostgreSQL restore pipeline, non-`plpgsql` extension handling,
//! pre-restore schema cleanup SQL, and cancellable subprocess execution.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::process::{Output, Stdio};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use super::pg_compat::{
    needs_legacy_server_sql_filter, parse_pg_tool_major_version, parse_server_version_num,
    stream_filtered_sql, PG_TRANSACTION_TIMEOUT_CLIENT_MAJOR,
};
use super::pg_tools::{
    apply_pg_env, clear_sensitive_env, format_stderr_snippet, PgConnectionConfig, PgPassGuard,
    SystemPgTools,
};

const MAX_CAPTURED_STDERR_BYTES: usize = 16 * 1024;
const MAX_PG_IDENT_BYTES: usize = 63;

/// Pre-restore schema cleanup block executed at the start of the atomic `--single-transaction`
/// restore session.
///
/// Drops every application-owned object in `COALESCE(current_schema(), 'public')` that does NOT
/// belong to any installed extension (`pg_depend.deptype = 'e'`), enabling clean cross-migration
/// restores (for example restoring a `v1` backup over a `v2` database containing new tables with
/// foreign keys referencing `tenants`/`users`/`session_headers`) for both superusers and managed
/// non-superuser database roles, while rolling back atomically on any subsequent restore error.
pub const PRE_RESTORE_CLEANUP_SQL: &str = r#"DO $$
DECLARE
    target_schema text := COALESCE(pg_catalog.current_schema(), 'public');
    rec record;
BEGIN
    FOR rec IN
        SELECT c.relname AS obj_name
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = target_schema
          AND c.relkind = 'm'
          AND pg_catalog.pg_has_role(current_user, c.relowner, 'MEMBER')
          AND NOT EXISTS (
              SELECT 1 FROM pg_catalog.pg_depend d
              WHERE d.classid = 'pg_catalog.pg_class'::regclass
                AND d.objid = c.oid
                AND d.deptype = 'e'
          )
        ORDER BY c.relname
    LOOP
        EXECUTE format('DROP MATERIALIZED VIEW IF EXISTS %I.%I CASCADE', target_schema, rec.obj_name);
    END LOOP;

    FOR rec IN
        SELECT c.relname AS obj_name
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = target_schema
          AND c.relkind = 'v'
          AND pg_catalog.pg_has_role(current_user, c.relowner, 'MEMBER')
          AND NOT EXISTS (
              SELECT 1 FROM pg_catalog.pg_depend d
              WHERE d.classid = 'pg_catalog.pg_class'::regclass
                AND d.objid = c.oid
                AND d.deptype = 'e'
          )
        ORDER BY c.relname
    LOOP
        EXECUTE format('DROP VIEW IF EXISTS %I.%I CASCADE', target_schema, rec.obj_name);
    END LOOP;

    FOR rec IN
        SELECT c.relname AS obj_name
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = target_schema
          AND c.relkind = 'f'
          AND pg_catalog.pg_has_role(current_user, c.relowner, 'MEMBER')
          AND NOT EXISTS (
              SELECT 1 FROM pg_catalog.pg_depend d
              WHERE d.classid = 'pg_catalog.pg_class'::regclass
                AND d.objid = c.oid
                AND d.deptype = 'e'
          )
        ORDER BY c.relname
    LOOP
        EXECUTE format('DROP FOREIGN TABLE IF EXISTS %I.%I CASCADE', target_schema, rec.obj_name);
    END LOOP;

    FOR rec IN
        SELECT c.relname AS obj_name
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = target_schema
          AND c.relkind IN ('r', 'p')
          AND pg_catalog.pg_has_role(current_user, c.relowner, 'MEMBER')
          AND NOT EXISTS (
              SELECT 1 FROM pg_catalog.pg_depend d
              WHERE d.classid = 'pg_catalog.pg_class'::regclass
                AND d.objid = c.oid
                AND d.deptype = 'e'
          )
        ORDER BY c.relname
    LOOP
        EXECUTE format('DROP TABLE IF EXISTS %I.%I CASCADE', target_schema, rec.obj_name);
    END LOOP;

    FOR rec IN
        SELECT c.relname AS obj_name
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = target_schema
          AND c.relkind = 'S'
          AND pg_catalog.pg_has_role(current_user, c.relowner, 'MEMBER')
          AND NOT EXISTS (
              SELECT 1 FROM pg_catalog.pg_depend d
              WHERE d.classid = 'pg_catalog.pg_class'::regclass
                AND d.objid = c.oid
                AND d.deptype = 'e'
          )
        ORDER BY c.relname
    LOOP
        EXECUTE format('DROP SEQUENCE IF EXISTS %I.%I CASCADE', target_schema, rec.obj_name);
    END LOOP;

    FOR rec IN
        SELECT p.proname AS obj_name,
               p.prokind AS kind,
               pg_catalog.pg_get_function_identity_arguments(p.oid) AS identity_args
        FROM pg_catalog.pg_proc p
        JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
        WHERE n.nspname = target_schema
          AND p.prokind IN ('f', 'p', 'a', 'w')
          AND pg_catalog.pg_has_role(current_user, p.proowner, 'MEMBER')
          AND NOT EXISTS (
              SELECT 1 FROM pg_catalog.pg_depend d
              WHERE d.classid = 'pg_catalog.pg_proc'::regclass
                AND d.objid = p.oid
                AND d.deptype = 'e'
          )
        ORDER BY p.proname, p.oid
    LOOP
        IF rec.kind = 'p' THEN
            EXECUTE format('DROP PROCEDURE IF EXISTS %I.%I(%s) CASCADE', target_schema, rec.obj_name, rec.identity_args);
        ELSIF rec.kind = 'a' THEN
            EXECUTE format('DROP AGGREGATE IF EXISTS %I.%I(%s) CASCADE', target_schema, rec.obj_name, rec.identity_args);
        ELSE
            EXECUTE format('DROP FUNCTION IF EXISTS %I.%I(%s) CASCADE', target_schema, rec.obj_name, rec.identity_args);
        END IF;
    END LOOP;

    FOR rec IN
        SELECT t.typname AS obj_name
        FROM pg_catalog.pg_type t
        JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace
        WHERE n.nspname = target_schema
          AND t.typtype = 'd'
          AND pg_catalog.pg_has_role(current_user, t.typowner, 'MEMBER')
          AND NOT EXISTS (
              SELECT 1 FROM pg_catalog.pg_depend d
              WHERE d.classid = 'pg_catalog.pg_type'::regclass
                AND d.objid = t.oid
                AND d.deptype = 'e'
          )
        ORDER BY t.typname
    LOOP
        EXECUTE format('DROP DOMAIN IF EXISTS %I.%I CASCADE', target_schema, rec.obj_name);
    END LOOP;

    FOR rec IN
        SELECT t.typname AS obj_name
        FROM pg_catalog.pg_type t
        JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace
        WHERE n.nspname = target_schema
          AND (
              t.typtype IN ('e', 'r', 'm')
              OR (
                  t.typtype = 'c'
                  AND EXISTS (
                      SELECT 1 FROM pg_catalog.pg_class c
                      WHERE c.oid = t.typrelid AND c.relkind = 'c'
                  )
              )
          )
          AND pg_catalog.pg_has_role(current_user, t.typowner, 'MEMBER')
          AND NOT EXISTS (
              SELECT 1 FROM pg_catalog.pg_depend d
              WHERE d.classid = 'pg_catalog.pg_type'::regclass
                AND d.objid = t.oid
                AND d.deptype = 'e'
          )
        ORDER BY t.typname
    LOOP
        EXECUTE format('DROP TYPE IF EXISTS %I.%I CASCADE', target_schema, rec.obj_name);
    END LOOP;
END $$;
"#;

#[derive(Debug, PartialEq, Eq)]
enum ExtensionTocEntry {
    Extension(String),
    ExtensionComment,
}

fn unquote_pg_toc_ident(raw: &str) -> String {
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        raw[1..raw.len() - 1].replace("\"\"", "\"")
    } else {
        raw.to_string()
    }
}

fn parse_extension_toc_entry(line: &str) -> Option<ExtensionTocEntry> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with(';') {
        return None;
    }
    let (dump_id, rest) = trimmed.split_once(';')?;
    let dump_id = dump_id.trim();
    if dump_id.is_empty() || !dump_id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut parts = rest.split_whitespace();
    let (_table_oid, _oid, desc) = (parts.next()?, parts.next()?, parts.next()?);
    if desc == "EXTENSION" {
        let _schema = parts.next()?;
        let name = parts.next()?;
        return Some(ExtensionTocEntry::Extension(unquote_pg_toc_ident(name)));
    }
    if desc == "COMMENT" {
        let tok1 = parts.next();
        let tok2 = parts.next();
        if tok1 == Some("EXTENSION") || tok2 == Some("EXTENSION") {
            return Some(ExtensionTocEntry::ExtensionComment);
        }
    }
    None
}

/// Validate a PostgreSQL extension identifier strictly before interpolating into SQL.
pub fn validate_pg_extension_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > MAX_PG_IDENT_BYTES {
        return Err(format!(
            "invalid PostgreSQL extension name '{name}': length must be 1..={MAX_PG_IDENT_BYTES}"
        ));
    }
    let mut chars = name.chars();
    let first = chars.next().unwrap();
    if !(first.is_ascii_alphabetic() || first == '_') {
        return Err(format!(
            "invalid PostgreSQL extension name '{name}': must start with an ASCII letter or '_'"
        ));
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')) {
        return Err(format!(
            "invalid PostgreSQL extension name '{name}': contains disallowed characters"
        ));
    }
    Ok(())
}

/// Extract all unique non-`plpgsql` extension names referenced in `pg_restore --list` output.
pub fn extract_required_extensions(toc_list: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut ordered = Vec::new();
    for line in toc_list.lines() {
        if let Some(ExtensionTocEntry::Extension(name)) = parse_extension_toc_entry(line) {
            if name != "plpgsql" && seen.insert(name.clone()) {
                ordered.push(name);
            }
        }
    }
    ordered
}

/// Filter `pg_restore --list` output, unconditionally stripping `EXTENSION - plpgsql` and
/// `COMMENT ... EXTENSION ...`, plus any extension already present in `installed_extensions`.
pub fn filter_pg_restore_toc_with_installed(
    toc_list: &str,
    installed_extensions: &BTreeSet<String>,
) -> String {
    let mut out = String::with_capacity(toc_list.len());
    for line in toc_list.lines() {
        let strip = match parse_extension_toc_entry(line) {
            Some(ExtensionTocEntry::ExtensionComment) => true,
            Some(ExtensionTocEntry::Extension(name)) => {
                name == "plpgsql" || installed_extensions.contains(&name)
            }
            None => false,
        };
        if !strip {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Filter `pg_restore --list` output to strip `EXTENSION - plpgsql` and `COMMENT` on `EXTENSION`
/// entries while preserving non-`plpgsql` extensions (such as `vector`, `pgcrypto`, `uuid-ossp`).
pub fn filter_pg_restore_toc(toc_list: &str) -> String {
    filter_pg_restore_toc_with_installed(toc_list, &BTreeSet::new())
}

async fn read_all_pipe<R: AsyncRead + Unpin>(mut reader: R) -> Vec<u8> {
    let mut out = Vec::new();
    let _ = reader.read_to_end(&mut out).await;
    out
}

async fn read_bounded_stderr<R: AsyncRead + Unpin>(mut reader: R) -> Vec<u8> {
    let mut captured = Vec::new();
    let mut scratch = [0u8; 4096];
    loop {
        match reader.read(&mut scratch).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let remaining = MAX_CAPTURED_STDERR_BYTES.saturating_sub(captured.len());
                if remaining > 0 {
                    captured.extend_from_slice(&scratch[..n.min(remaining)]);
                }
            }
        }
    }
    captured
}

/// Spawn a subprocess with `.kill_on_drop(true)`, capture stdout/stderr concurrently, and kill+reap
/// it immediately if `cancel` is triggered.
pub(super) async fn run_command_cancellable(
    cmd: &mut Command,
    cancel: &CancellationToken,
    label: &str,
) -> Result<Output, String> {
    if cancel.is_cancelled() {
        return Err(format!("{label} cancelled by termination signal"));
    }
    cmd.kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|err| format!("failed to execute {label}: {err}"))?;
    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| format!("{label} stdout pipe unavailable"))?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| format!("{label} stderr pipe unavailable"))?;

    let stdout_task = tokio::spawn(read_all_pipe(stdout_pipe));
    let stderr_task = tokio::spawn(read_bounded_stderr(stderr_pipe));

    let status = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            stdout_task.abort();
            stderr_task.abort();
            return Err(format!("{label} cancelled by termination signal"));
        }
        res = child.wait() => {
            res.map_err(|err| format!("failed waiting for {label}: {err}"))?
        }
    };

    let stdout = stdout_task.await.unwrap_or_default();
    let stderr = stderr_task.await.unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

impl SystemPgTools {
    async fn detect_pg_restore_major_cancellable(&self, cancel: &CancellationToken) -> Option<u32> {
        let mut cmd = Command::new(&self.pg_restore_bin);
        clear_sensitive_env(&mut cmd);
        cmd.arg("--version");
        let output = run_command_cancellable(&mut cmd, cancel, "pg_restore --version")
            .await
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        parse_pg_tool_major_version(&stdout)
    }

    async fn query_server_version_num_cancellable(
        &self,
        conn: &PgConnectionConfig,
        pgpass_path: Option<&Path>,
        cancel: &CancellationToken,
    ) -> Result<u32, String> {
        let mut cmd = Command::new(&self.psql_bin);
        cmd.args([
            "--no-psqlrc",
            "--tuples-only",
            "--no-align",
            "--command",
            "SHOW server_version_num;",
        ])
        .arg(format!("--dbname={}", conn.database));
        apply_pg_env(&mut cmd, conn, pgpass_path);

        let output = run_command_cancellable(&mut cmd, cancel, "psql server version check").await?;
        if !output.status.success() {
            return Err(format!(
                "psql server version check failed with status {}: {}",
                output.status,
                format_stderr_snippet(&output.stderr, conn)
            ));
        }
        let stdout = String::from_utf8(output.stdout)
            .map_err(|_| "psql server version check returned non-UTF-8 output".to_string())?;
        parse_server_version_num(&stdout)
    }

    async fn query_installed_extensions_cancellable(
        &self,
        conn: &PgConnectionConfig,
        pgpass_path: Option<&Path>,
        cancel: &CancellationToken,
    ) -> Result<BTreeSet<String>, String> {
        let mut cmd = Command::new(&self.psql_bin);
        cmd.args([
            "--no-psqlrc",
            "--tuples-only",
            "--no-align",
            "--set=ON_ERROR_STOP=1",
            "--command",
            "SELECT extname FROM pg_catalog.pg_extension;",
        ])
        .arg(format!("--dbname={}", conn.database));
        apply_pg_env(&mut cmd, conn, pgpass_path);

        let output = run_command_cancellable(&mut cmd, cancel, "psql extension probe").await?;
        if !output.status.success() {
            return Err(format!(
                "psql extension probe failed with status {}: {}",
                output.status,
                format_stderr_snippet(&output.stderr, conn)
            ));
        }
        let stdout = String::from_utf8(output.stdout)
            .map_err(|_| "psql extension probe returned non-UTF-8 output".to_string())?;
        Ok(stdout
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect())
    }

    async fn ensure_required_extensions_cancellable(
        &self,
        conn: &PgConnectionConfig,
        pgpass_path: Option<&Path>,
        required_exts: &[String],
        cancel: &CancellationToken,
    ) -> Result<BTreeSet<String>, String> {
        if required_exts.is_empty() {
            return Ok(BTreeSet::new());
        }
        let mut installed = self
            .query_installed_extensions_cancellable(conn, pgpass_path, cancel)
            .await?;

        for ext in required_exts {
            validate_pg_extension_name(ext)?;
            if installed.contains(ext) {
                continue;
            }
            let sql = format!("CREATE EXTENSION IF NOT EXISTS \"{ext}\";");
            let mut cmd = Command::new(&self.psql_bin);
            cmd.args(["--no-psqlrc", "--set=ON_ERROR_STOP=1", "--command", &sql])
                .arg(format!("--dbname={}", conn.database));
            apply_pg_env(&mut cmd, conn, pgpass_path);

            let output =
                run_command_cancellable(&mut cmd, cancel, &format!("CREATE EXTENSION {ext}"))
                    .await?;
            if !output.status.success() {
                return Err(format!(
                    "required PostgreSQL extension '{ext}' is not installed on target database and CREATE EXTENSION failed (install '{ext}' on the server or pre-create it before restoring): {}",
                    format_stderr_snippet(&output.stderr, conn)
                ));
            }
            installed.insert(ext.clone());
        }
        Ok(installed)
    }

    async fn restore_via_atomic_psql_cancellable(
        &self,
        conn: &PgConnectionConfig,
        dump_path: &Path,
        toc_path: &Path,
        pgpass_path: Option<&Path>,
        filter_server_version_num: u32,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        if cancel.is_cancelled() {
            return Err("pg_restore/psql cancelled by termination signal".into());
        }

        let mut use_list_arg = OsString::from("--use-list=");
        use_list_arg.push(toc_path.as_os_str());

        let mut restore_cmd = Command::new(&self.pg_restore_bin);
        clear_sensitive_env(&mut restore_cmd);
        restore_cmd
            .kill_on_drop(true)
            .args(["--no-owner", "--no-privileges", "--file=-"])
            .arg(use_list_arg)
            .arg(dump_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut psql_cmd = Command::new(&self.psql_bin);
        psql_cmd
            .kill_on_drop(true)
            .args([
                "--no-psqlrc",
                "--set=ON_ERROR_STOP=1",
                "--single-transaction",
            ])
            .arg(format!("--dbname={}", conn.database))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        apply_pg_env(&mut psql_cmd, conn, pgpass_path);

        let mut restore_child = restore_cmd
            .spawn()
            .map_err(|err| format!("failed to spawn pg_restore: {err}"))?;
        let mut psql_child = match psql_cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                let _ = restore_child.kill().await;
                let _ = restore_child.wait().await;
                return Err(format!("failed to spawn psql for atomic restore: {err}"));
            }
        };

        let restore_stdout = restore_child
            .stdout
            .take()
            .ok_or_else(|| "pg_restore stdout pipe unavailable".to_string())?;
        let restore_stderr = restore_child
            .stderr
            .take()
            .ok_or_else(|| "pg_restore stderr pipe unavailable".to_string())?;
        let psql_stdin = psql_child
            .stdin
            .take()
            .ok_or_else(|| "psql stdin pipe unavailable".to_string())?;
        let psql_stderr = psql_child
            .stderr
            .take()
            .ok_or_else(|| "psql stderr pipe unavailable".to_string())?;

        let pump_fut = async move {
            let mut writer = BufWriter::new(psql_stdin);
            if let Err(err) = writer.write_all(PRE_RESTORE_CLEANUP_SQL.as_bytes()).await {
                if err.kind() == std::io::ErrorKind::BrokenPipe {
                    return Ok(super::pg_compat::StreamFilterOutcome {
                        stripped_lines: 0,
                        broken_pipe: true,
                    });
                }
                return Err(format!(
                    "failed writing pre-restore cleanup SQL to psql: {err}"
                ));
            }
            stream_filtered_sql(
                BufReader::new(restore_stdout),
                writer,
                filter_server_version_num,
            )
            .await
        };
        let read_restore_err = read_bounded_stderr(restore_stderr);
        let read_psql_err = read_bounded_stderr(psql_stderr);

        let joined = async { tokio::join!(pump_fut, read_restore_err, read_psql_err) };
        let (pump_res, restore_err_bytes, psql_err_bytes) = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                let _ = restore_child.kill().await;
                let _ = psql_child.kill().await;
                let _ = tokio::join!(restore_child.wait(), psql_child.wait());
                return Err("pg_restore/psql cancelled by termination signal".into());
            }
            out = joined => out,
        };

        let (restore_wait, psql_wait) = tokio::join!(restore_child.wait(), psql_child.wait());
        let psql_status =
            psql_wait.map_err(|err| format!("failed waiting for psql restore process: {err}"))?;
        let restore_status =
            restore_wait.map_err(|err| format!("failed waiting for pg_restore process: {err}"))?;

        if !psql_status.success() {
            let mut msg = format!(
                "psql restore failed with status {psql_status}: {}",
                format_stderr_snippet(&psql_err_bytes, conn)
            );
            if !restore_status.success() && !restore_err_bytes.is_empty() {
                msg.push_str(&format!(
                    "; pg_restore also exited {restore_status}: {}",
                    format_stderr_snippet(&restore_err_bytes, conn)
                ));
            }
            return Err(msg);
        }
        if !restore_status.success() {
            return Err(format!(
                "pg_restore failed with status {restore_status}: {}",
                format_stderr_snippet(&restore_err_bytes, conn)
            ));
        }
        let outcome = pump_res?;
        if outcome.broken_pipe {
            return Err("psql closed stdin prematurely while streaming pg_restore SQL".into());
        }
        Ok(())
    }

    pub(super) async fn execute_atomic_restore(
        &self,
        conn: &PgConnectionConfig,
        dump_path: &Path,
        scratch_dir: &Path,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        let mut list_cmd = Command::new(&self.pg_restore_bin);
        clear_sensitive_env(&mut list_cmd);
        list_cmd.arg("--list").arg(dump_path);
        let list_output =
            run_command_cancellable(&mut list_cmd, cancel, "pg_restore --list").await?;
        if !list_output.status.success() {
            return Err(format!(
                "pg_restore --list failed with status {}: {}",
                list_output.status,
                format_stderr_snippet(&list_output.stderr, conn)
            ));
        }

        let raw_toc = String::from_utf8(list_output.stdout)
            .map_err(|_| "pg_restore --list produced non-UTF-8 TOC output".to_string())?;
        let required_exts = extract_required_extensions(&raw_toc);
        let client_major = self.detect_pg_restore_major_cancellable(cancel).await;

        let pgpass = PgPassGuard::create(scratch_dir, conn)?;
        let pgpass_path = pgpass.as_ref().map(PgPassGuard::path);

        let installed_exts = self
            .ensure_required_extensions_cancellable(conn, pgpass_path, &required_exts, cancel)
            .await?;

        let filtered_toc = filter_pg_restore_toc_with_installed(&raw_toc, &installed_exts);
        let toc_path = scratch_dir.join("restore.toc");
        fs::write(&toc_path, filtered_toc.as_bytes())
            .map_err(|err| format!("failed to write filtered pg_restore TOC: {err}"))?;

        let filter_server_version_num =
            if client_major.is_some_and(|m| m >= PG_TRANSACTION_TIMEOUT_CLIENT_MAJOR) {
                let server_ver = self
                    .query_server_version_num_cancellable(conn, pgpass_path, cancel)
                    .await?;
                if needs_legacy_server_sql_filter(client_major, server_ver) {
                    server_ver
                } else {
                    u32::MAX
                }
            } else {
                u32::MAX
            };

        let res = self
            .restore_via_atomic_psql_cancellable(
                conn,
                dump_path,
                &toc_path,
                pgpass_path,
                filter_server_version_num,
                cancel,
            )
            .await;
        drop(pgpass);
        res
    }
}
