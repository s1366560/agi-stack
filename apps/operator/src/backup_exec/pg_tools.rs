//! PostgreSQL `pg_dump`/`pg_restore` wrapper, `DATABASE_URL` credential handling,
//! and managed non-superuser TOC filtering.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use url::{Host, Url};
use zeroize::Zeroize;

use super::manifest::redact_secrets;
use super::pg_restore::run_command_cancellable;
pub use super::pg_restore::{
    extract_required_extensions, filter_pg_restore_toc, filter_pg_restore_toc_with_installed,
    validate_pg_extension_name, PRE_RESTORE_CLEANUP_SQL,
};
use crate::builders::{
    ENV_BACKUP_S3_ACCESS_KEY, ENV_BACKUP_S3_SECRET_KEY, ENV_BACKUP_S3_SESSION_TOKEN,
    ENV_DATABASE_URL, ENV_SOURCE_S3_ACCESS_KEY, ENV_SOURCE_S3_SECRET_KEY,
    ENV_SOURCE_S3_SESSION_TOKEN, ENV_VAULT_MASTER_KEY,
};

const DEFAULT_PG_PORT: u16 = 5432;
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

/// Parsed PostgreSQL connection parameters derived strictly from `DATABASE_URL`.
///
/// Never exposes passwords in [`fmt::Debug`] and zeroizes password bytes on drop.
#[derive(Clone, PartialEq, Eq)]
pub struct PgConnectionConfig {
    pub host: String,
    pub port: u16,
    pub database: String,
    pub user: String,
    pub password: Option<String>,
    pub sslmode: Option<String>,
    pub sslrootcert: Option<String>,
    pub sslcert: Option<String>,
    pub sslkey: Option<String>,
    pub connect_timeout: Option<String>,
    pub application_name: Option<String>,
}

impl Drop for PgConnectionConfig {
    fn drop(&mut self) {
        if let Some(ref mut pw) = self.password {
            pw.zeroize();
        }
    }
}

impl fmt::Debug for PgConnectionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PgConnectionConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("database", &self.database)
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field("sslmode", &self.sslmode)
            .finish()
    }
}

fn reject_control_chars(value: &str, field: &str) -> Result<(), String> {
    if value.chars().any(char::is_control) {
        return Err(format!(
            "DATABASE_URL {field} must not contain control characters"
        ));
    }
    Ok(())
}

fn percent_decode_str(raw: &str, field: &str) -> Result<String, String> {
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            if idx + 2 >= bytes.len() {
                return Err(format!("DATABASE_URL {field} has truncated percent-escape"));
            }
            let hi = decode_hex_nibble(bytes[idx + 1])
                .ok_or_else(|| format!("DATABASE_URL {field} has invalid percent-escape"))?;
            let lo = decode_hex_nibble(bytes[idx + 2])
                .ok_or_else(|| format!("DATABASE_URL {field} has invalid percent-escape"))?;
            decoded.push((hi << 4) | lo);
            idx += 3;
        } else {
            decoded.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(decoded).map_err(|err| {
        let mut invalid = err.into_bytes();
        invalid.zeroize();
        format!("DATABASE_URL {field} is not valid UTF-8")
    })
}

fn decode_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn escape_pgpass_field(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch == '\\' || ch == ':' {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

impl PgConnectionConfig {
    /// Parse a `postgres://` or `postgresql://` connection URL into discrete libpq fields.
    pub fn parse_database_url(raw_url: &str) -> Result<Self, String> {
        let trimmed = raw_url.trim();
        if trimmed.is_empty() {
            return Err("DATABASE_URL must be non-empty".into());
        }
        reject_control_chars(trimmed, "value")?;
        let parsed =
            Url::parse(trimmed).map_err(|_| "DATABASE_URL is not a valid URL".to_string())?;
        if !matches!(parsed.scheme(), "postgres" | "postgresql") {
            return Err("DATABASE_URL scheme must be postgres:// or postgresql://".into());
        }

        let mut query = BTreeMap::new();
        for (k, v) in parsed.query_pairs() {
            let val = v.into_owned();
            reject_control_chars(&val, &format!("query parameter '{k}'"))?;
            query.insert(k.into_owned(), val);
        }

        let host = match parsed.host() {
            Some(Host::Domain(domain)) => percent_decode_str(domain, "host")?,
            Some(Host::Ipv4(v4)) => v4.to_string(),
            Some(Host::Ipv6(v6)) => v6.to_string(),
            None => query
                .get("host")
                .filter(|s| !s.trim().is_empty())
                .cloned()
                .ok_or_else(|| "DATABASE_URL missing host".to_string())?,
        };
        if host.trim().is_empty() {
            return Err("DATABASE_URL host must be non-empty".into());
        }
        reject_control_chars(&host, "host")?;

        let port = match parsed.port() {
            Some(p) => p,
            None => match query.get("port") {
                Some(raw_port) => raw_port
                    .parse::<u16>()
                    .map_err(|_| "DATABASE_URL port must be a valid 16-bit integer".to_string())?,
                None => DEFAULT_PG_PORT,
            },
        };

        let user = if !parsed.username().is_empty() {
            percent_decode_str(parsed.username(), "user")?
        } else if let Some(u) = query.get("user").filter(|s| !s.is_empty()) {
            u.clone()
        } else {
            "postgres".to_string()
        };
        reject_control_chars(&user, "user")?;

        let password = match parsed.password() {
            Some(raw_pw) => {
                let decoded = percent_decode_str(raw_pw, "password")?;
                reject_control_chars(&decoded, "password")?;
                Some(decoded)
            }
            None => query.get("password").cloned(),
        };

        let path_db = parsed.path().trim_start_matches('/');
        let database = if !path_db.is_empty() {
            percent_decode_str(path_db, "database")?
        } else if let Some(db) = query.get("dbname").filter(|s| !s.is_empty()) {
            db.clone()
        } else {
            return Err("DATABASE_URL missing database name".into());
        };
        if database.is_empty()
            || database.starts_with('-')
            || database.contains('/')
            || database.contains('=')
            || database
                .chars()
                .any(|c| c.is_control() || c.is_whitespace())
        {
            return Err("DATABASE_URL database name is invalid".into());
        }

        let opt_param = |key: &str| {
            query
                .get(key)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };

        Ok(Self {
            host,
            port,
            database,
            user,
            password,
            sslmode: opt_param("sslmode"),
            sslrootcert: opt_param("sslrootcert"),
            sslcert: opt_param("sslcert"),
            sslkey: opt_param("sslkey"),
            connect_timeout: opt_param("connect_timeout"),
            application_name: opt_param("application_name"),
        })
    }

    /// Format a single PostgreSQL `.pgpass` line (`host:port:database:user:password`) with
    /// standard libpq backslash escaping for `:` and `\`.
    pub fn format_pgpass_line(&self) -> Option<String> {
        let pw = self.password.as_deref()?;
        Some(format!(
            "{}:{}:{}:{}:{}",
            escape_pgpass_field(&self.host),
            self.port,
            escape_pgpass_field(&self.database),
            escape_pgpass_field(&self.user),
            escape_pgpass_field(pw),
        ))
    }
}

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
    cmd.env("PGHOST", &conn.host)
        .env("PGPORT", conn.port.to_string())
        .env("PGUSER", &conn.user)
        .env("PGDATABASE", &conn.database);
    let optional_vars = [
        ("PGSSLMODE", conn.sslmode.as_deref()),
        ("PGSSLROOTCERT", conn.sslrootcert.as_deref()),
        ("PGSSLCERT", conn.sslcert.as_deref()),
        ("PGSSLKEY", conn.sslkey.as_deref()),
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
        cmd.args(["--format=custom", "--no-owner", "--no-privileges"])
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
}

#[cfg(test)]
#[path = "pg_tools_tests.rs"]
mod tests;
