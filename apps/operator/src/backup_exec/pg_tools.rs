//! PostgreSQL `pg_dump`/`pg_restore` wrapper, `DATABASE_URL` credential handling,
//! and managed non-superuser TOC filtering.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroize;

use super::manifest::redact_secrets;
pub use super::pg_conn::PgConnectionConfig;
use super::pg_restore::run_command_cancellable;
pub use super::pg_restore::{
    extract_required_extensions, filter_pg_restore_toc, filter_pg_restore_toc_with_installed,
    validate_pg_extension_name, PRE_RESTORE_CLEANUP_SQL,
};
use super::plugin_pins::{
    PluginBackupBarrierAcquisition, ReferencedPluginArtifact, RestorePluginCleanupSummary,
    DEFAULT_GC_DRAIN_POLL_INTERVAL, DEFAULT_GC_DRAIN_TIMEOUT,
};
use crate::builders::{
    ENV_BACKUP_S3_ACCESS_KEY, ENV_BACKUP_S3_SECRET_KEY, ENV_BACKUP_S3_SESSION_TOKEN,
    ENV_DATABASE_URL, ENV_SOURCE_S3_ACCESS_KEY, ENV_SOURCE_S3_SECRET_KEY,
    ENV_SOURCE_S3_SESSION_TOKEN, ENV_VAULT_MASTER_KEY,
};

const MAX_STDERR_SNIPPET_BYTES: usize = 1024;
static PGPASS_SEQ: AtomicU64 = AtomicU64::new(1);

const SENSITIVE_SUBPROCESS_ENVS: &[&str] = &[
    ENV_DATABASE_URL,
    "PGPASSWORD",
    "PGPASSFILE",
    "PGHOST",
    "PGPORT",
    "PGUSER",
    "PGDATABASE",
    "PGSSLMODE",
    "PGSSLROOTCERT",
    "PGSSLCERT",
    "PGSSLKEY",
    "PGCHANNELBINDING",
    "PGTARGETSESSIONATTRS",
    "PGOPTIONS",
    "PGCONNECT_TIMEOUT",
    "PGAPPNAME",
    ENV_VAULT_MASTER_KEY,
    ENV_SOURCE_S3_ACCESS_KEY,
    ENV_SOURCE_S3_SECRET_KEY,
    ENV_SOURCE_S3_SESSION_TOKEN,
    ENV_BACKUP_S3_ACCESS_KEY,
    ENV_BACKUP_S3_SECRET_KEY,
    ENV_BACKUP_S3_SESSION_TOKEN,
];

/// RAII handle for a mode-`0600` temporary `PGPASSFILE` that wipes and unlinks itself on drop.
pub(super) struct PgPassGuard {
    path: PathBuf,
    written_len: usize,
}

impl PgPassGuard {
    pub(super) fn create(
        scratch_dir: &Path,
        conn: &PgConnectionConfig,
    ) -> Result<Option<Self>, String> {
        let Some(mut line) = conn.format_pgpass_line() else {
            return Ok(None);
        };
        line.push('\n');
        let seq = PGPASS_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = scratch_dir.join(format!(".pgpass-{}-{seq}", std::process::id()));

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }

        let mut file = opts
            .open(&path)
            .map_err(|err| format!("failed to create temporary PGPASSFILE: {err}"))?;
        let written_len = line.len();
        let write_res = file.write_all(line.as_bytes()).and_then(|()| file.flush());
        line.zeroize();
        if let Err(err) = write_res {
            let _ = fs::remove_file(&path);
            return Err(format!("failed to write temporary PGPASSFILE: {err}"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(err) = fs::set_permissions(&path, fs::Permissions::from_mode(0o600)) {
                let _ = fs::remove_file(&path);
                return Err(format!(
                    "failed to chmod temporary PGPASSFILE to 0600: {err}"
                ));
            }
        }
        Ok(Some(Self { path, written_len }))
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PgPassGuard {
    fn drop(&mut self) {
        if let Ok(mut file) = OpenOptions::new().write(true).open(&self.path) {
            let zeros = vec![0u8; self.written_len.max(64)];
            let _ = file.write_all(&zeros);
            let _ = file.flush();
        }
        let _ = fs::remove_file(&self.path);
    }
}

pub(super) fn clear_sensitive_env(cmd: &mut Command) {
    for key in SENSITIVE_SUBPROCESS_ENVS {
        cmd.env_remove(key);
    }
}

pub(super) fn apply_pg_env(
    cmd: &mut Command,
    conn: &PgConnectionConfig,
    pgpass_path: Option<&Path>,
) {
    clear_sensitive_env(cmd);
    cmd.env("PGHOST", conn.pg_host_env())
        .env("PGPORT", conn.pg_port_env())
        .env("PGUSER", &conn.user)
        .env("PGDATABASE", &conn.database);
    let optional_vars = [
        ("PGSSLMODE", conn.sslmode.as_deref()),
        ("PGSSLROOTCERT", conn.sslrootcert.as_deref()),
        ("PGSSLCERT", conn.sslcert.as_deref()),
        ("PGSSLKEY", conn.sslkey.as_deref()),
        ("PGCHANNELBINDING", conn.channel_binding.as_deref()),
        ("PGTARGETSESSIONATTRS", conn.target_session_attrs.as_deref()),
        ("PGOPTIONS", conn.options.as_deref()),
        ("PGCONNECT_TIMEOUT", conn.connect_timeout.as_deref()),
        ("PGAPPNAME", conn.application_name.as_deref()),
    ];
    for (key, value) in optional_vars {
        if let Some(v) = value {
            cmd.env(key, v);
        }
    }
    if let Some(path) = pgpass_path {
        cmd.env("PGPASSFILE", path);
    }
}

pub(super) fn format_stderr_snippet(stderr: &[u8], conn: &PgConnectionConfig) -> String {
    let raw = String::from_utf8_lossy(stderr);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "no stderr output".to_string();
    }
    let secrets: Vec<&str> = conn.password.as_deref().into_iter().collect();
    let redacted = redact_secrets(trimmed, &secrets);
    if redacted.len() <= MAX_STDERR_SNIPPET_BYTES {
        return redacted;
    }
    let mut end = MAX_STDERR_SNIPPET_BYTES;
    while end > 0 && !redacted.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &redacted[..end])
}

/// Abstraction over PostgreSQL dump/restore CLI execution for deterministic testing.
#[async_trait]
pub trait PgToolRunner: Send + Sync {
    async fn dump(
        &self,
        conn: &PgConnectionConfig,
        dump_path: &Path,
        scratch_dir: &Path,
    ) -> Result<(), String>;

    async fn dump_cancellable(
        &self,
        conn: &PgConnectionConfig,
        dump_path: &Path,
        scratch_dir: &Path,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        if cancel.is_cancelled() {
            return Err("pg_dump cancelled by termination signal".into());
        }
        self.dump(conn, dump_path, scratch_dir).await
    }

    async fn restore(
        &self,
        conn: &PgConnectionConfig,
        dump_path: &Path,
        scratch_dir: &Path,
    ) -> Result<(), String>;

    async fn restore_cancellable(
        &self,
        conn: &PgConnectionConfig,
        dump_path: &Path,
        scratch_dir: &Path,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        if cancel.is_cancelled() {
            return Err("pg_restore/psql cancelled by termination signal".into());
        }
        self.restore(conn, dump_path, scratch_dir).await
    }

    fn plugin_gc_drain_timeout(&self) -> Duration {
        DEFAULT_GC_DRAIN_TIMEOUT
    }

    fn plugin_gc_drain_poll_interval(&self) -> Duration {
        DEFAULT_GC_DRAIN_POLL_INTERVAL
    }

    async fn acquire_plugin_backup_barrier(
        &self,
        _conn: &PgConnectionConfig,
        _scratch_dir: &Path,
        _project_id: &str,
        _backup_id: &str,
        _ttl_ms: i64,
        cancel: &CancellationToken,
    ) -> Result<PluginBackupBarrierAcquisition, String> {
        if cancel.is_cancelled() {
            return Err("plugin backup barrier cancelled by termination signal".into());
        }
        Ok(PluginBackupBarrierAcquisition::NotInstalled)
    }

    async fn count_in_flight_plugin_gc_deletions(
        &self,
        _conn: &PgConnectionConfig,
        _scratch_dir: &Path,
        _project_id: &str,
        cancel: &CancellationToken,
    ) -> Result<u64, String> {
        if cancel.is_cancelled() {
            return Err("plugin GC drain check cancelled by termination signal".into());
        }
        Ok(0)
    }

    async fn release_plugin_backup_barrier(
        &self,
        _conn: &PgConnectionConfig,
        _scratch_dir: &Path,
        _project_id: &str,
        _backup_id: &str,
    ) -> Result<(), String> {
        Ok(())
    }

    async fn list_referenced_plugin_artifacts(
        &self,
        _conn: &PgConnectionConfig,
        _scratch_dir: &Path,
        _project_id: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<ReferencedPluginArtifact>, String> {
        if cancel.is_cancelled() {
            return Err("referenced plugin artifact query cancelled by termination signal".into());
        }
        Ok(Vec::new())
    }

    async fn cleanup_plugin_registry_after_restore(
        &self,
        _conn: &PgConnectionConfig,
        _scratch_dir: &Path,
        _project_id: &str,
        _reason: &str,
        cancel: &CancellationToken,
    ) -> Result<RestorePluginCleanupSummary, String> {
        if cancel.is_cancelled() {
            return Err("post-restore plugin cleanup cancelled by termination signal".into());
        }
        Ok(RestorePluginCleanupSummary::default())
    }
}

/// Production [`PgToolRunner`] invoking `pg_dump`, `pg_restore`, and `psql` with credentials
/// passed exclusively through environment variables and a mode-`0600` temporary `PGPASSFILE`.
#[derive(Clone, Debug)]
pub struct SystemPgTools {
    pub pg_dump_bin: PathBuf,
    pub pg_restore_bin: PathBuf,
    pub psql_bin: PathBuf,
}

impl Default for SystemPgTools {
    fn default() -> Self {
        Self {
            pg_dump_bin: PathBuf::from("pg_dump"),
            pg_restore_bin: PathBuf::from("pg_restore"),
            psql_bin: PathBuf::from("psql"),
        }
    }
}

#[async_trait]
impl PgToolRunner for SystemPgTools {
    async fn dump(
        &self,
        conn: &PgConnectionConfig,
        dump_path: &Path,
        scratch_dir: &Path,
    ) -> Result<(), String> {
        self.dump_cancellable(conn, dump_path, scratch_dir, &CancellationToken::new())
            .await
    }

    async fn dump_cancellable(
        &self,
        conn: &PgConnectionConfig,
        dump_path: &Path,
        scratch_dir: &Path,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        let pgpass = PgPassGuard::create(scratch_dir, conn)?;
        let mut file_arg = OsString::from("--file=");
        file_arg.push(dump_path.as_os_str());

        let mut cmd = Command::new(&self.pg_dump_bin);
        cmd.args([
            "--format=custom",
            "--no-owner",
            "--no-privileges",
            "--lock-wait-timeout=60000",
        ])
        .arg(file_arg);
        apply_pg_env(&mut cmd, conn, pgpass.as_ref().map(PgPassGuard::path));

        let output = run_command_cancellable(&mut cmd, cancel, "pg_dump").await?;
        drop(pgpass);

        if !output.status.success() {
            return Err(format!(
                "pg_dump failed with status {}: {}",
                output.status,
                format_stderr_snippet(&output.stderr, conn)
            ));
        }
        Ok(())
    }

    async fn restore(
        &self,
        conn: &PgConnectionConfig,
        dump_path: &Path,
        scratch_dir: &Path,
    ) -> Result<(), String> {
        self.restore_cancellable(conn, dump_path, scratch_dir, &CancellationToken::new())
            .await
    }

    async fn restore_cancellable(
        &self,
        conn: &PgConnectionConfig,
        dump_path: &Path,
        scratch_dir: &Path,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        self.execute_atomic_restore(conn, dump_path, scratch_dir, cancel)
            .await
    }

    async fn acquire_plugin_backup_barrier(
        &self,
        conn: &PgConnectionConfig,
        scratch_dir: &Path,
        project_id: &str,
        backup_id: &str,
        ttl_ms: i64,
        cancel: &CancellationToken,
    ) -> Result<PluginBackupBarrierAcquisition, String> {
        self.acquire_plugin_backup_barrier_psql(
            conn,
            scratch_dir,
            project_id,
            backup_id,
            ttl_ms,
            cancel,
        )
        .await
    }

    async fn count_in_flight_plugin_gc_deletions(
        &self,
        conn: &PgConnectionConfig,
        scratch_dir: &Path,
        project_id: &str,
        cancel: &CancellationToken,
    ) -> Result<u64, String> {
        self.count_in_flight_plugin_gc_deletions_psql(conn, scratch_dir, project_id, cancel)
            .await
    }

    async fn release_plugin_backup_barrier(
        &self,
        conn: &PgConnectionConfig,
        scratch_dir: &Path,
        project_id: &str,
        backup_id: &str,
    ) -> Result<(), String> {
        self.release_plugin_backup_barrier_psql(conn, scratch_dir, project_id, backup_id)
            .await
    }

    async fn list_referenced_plugin_artifacts(
        &self,
        conn: &PgConnectionConfig,
        scratch_dir: &Path,
        project_id: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<ReferencedPluginArtifact>, String> {
        self.list_referenced_plugin_artifacts_psql(conn, scratch_dir, project_id, cancel)
            .await
    }

    async fn cleanup_plugin_registry_after_restore(
        &self,
        conn: &PgConnectionConfig,
        scratch_dir: &Path,
        project_id: &str,
        reason: &str,
        cancel: &CancellationToken,
    ) -> Result<RestorePluginCleanupSummary, String> {
        self.cleanup_plugin_registry_after_restore_psql(
            conn,
            scratch_dir,
            project_id,
            reason,
            cancel,
        )
        .await
    }
}

#[cfg(test)]
#[path = "pg_tools_tests.rs"]
mod tests;
