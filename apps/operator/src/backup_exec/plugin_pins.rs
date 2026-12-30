//! RFC 0001 Phase 5 backup strong-reference pin barrier, pre-manifest plugin artifact
//! completeness verification, and post-restore plugin registry cleanup executed via `psql`.

use std::collections::HashMap;
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use super::manifest::{is_valid_sha256_hex, BackupS3Object};
use super::pg_tools::{
    apply_pg_env, format_stderr_snippet, PgConnectionConfig, PgPassGuard, SystemPgTools,
};

pub const DEFAULT_PG_PROJECT_ID: &str = "default";
/// Default TTL (1 hour) for `backup_snapshot` pins so an abruptly killed Job cannot block GC forever.
pub const DEFAULT_BACKUP_PIN_TTL_MS: i64 = 60 * 60 * 1000;
/// Bounded wait for already-claimed Stage 2 S3 GC deletions to finish before running `pg_dump`.
pub const DEFAULT_GC_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_GC_DRAIN_POLL_INTERVAL: Duration = Duration::from_millis(250);

const RELEASE_BARRIER_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PG_PROJECT_ID_LEN: usize = 128;
const MAX_BACKUP_ID_LEN: usize = 256;
const MAX_REASON_LEN: usize = 512;
const MAX_CAPTURED_STDERR_BYTES: usize = 16 * 1024;

/// Outcome of acquiring a project-wide `backup_snapshot` barrier in `plugin_artifact_pins`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginBackupBarrierAcquisition {
    /// Target database predates migration `0016_cloud_plugin_registry.sql`.
    NotInstalled,
    /// Barrier pin committed under `pg_advisory_xact_lock`; caller must drain until 0 before `pg_dump`.
    Acquired { in_flight_gc_deletions: u64 },
}

/// Active plugin artifact referenced by `plugin_desired_packages` or live `plugin_artifact_pins`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReferencedPluginArtifact {
    pub s3_object_key: String,
    pub archive_sha256: String,
}

/// Summary of post-restore plugin registry cleanup (`AgiStackRestore` Phase 2).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct RestorePluginCleanupSummary {
    pub installed: bool,
    pub cleared_replicas: u64,
    pub cleared_backup_pins: u64,
    pub failed_interrupted_tasks: u64,
}

/// Validate `AGISTACK_PG_PROJECT_ID` strictly as `[A-Za-z0-9_-]{1..=128}`.
pub fn validate_pg_project_id(project_id: &str) -> Result<(), String> {
    if project_id.is_empty() || project_id.len() > MAX_PG_PROJECT_ID_LEN {
        return Err(format!(
            "invalid PostgreSQL project_id '{project_id}': length must be 1..={MAX_PG_PROJECT_ID_LEN}"
        ));
    }
    if !project_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(format!(
            "invalid PostgreSQL project_id '{project_id}': only ASCII letters, digits, '_', and '-' are allowed"
        ));
    }
    Ok(())
}

/// Deterministic 64-bit FNV-1a advisory transaction lock key matching
/// `agistack_storage_pg::sql_util::advisory_lock_key("plugin_gc_barrier", project_id)`.
pub fn gc_barrier_lock_key(project_id: &str) -> i64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0100_0000_01b3;
    let mut hash = FNV_OFFSET;
    for byte in b"plugin_gc_barrier" {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash ^= 0xff;
    hash = hash.wrapping_mul(FNV_PRIME);
    for byte in project_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash as i64
}

fn quote_sql_ascii(raw: &str, field: &str, max_len: usize) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > max_len {
        return Err(format!(
            "invalid {field}: length must be 1..={max_len} bytes"
        ));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii() && !b.is_ascii_control() && b != b'\\')
    {
        return Err(format!(
            "invalid {field}: must contain only printable ASCII characters without backslashes"
        ));
    }
    Ok(format!("'{}'", trimmed.replace('\'', "''")))
}

fn quote_project_id(project_id: &str) -> Result<String, String> {
    validate_pg_project_id(project_id)?;
    Ok(format!("'{project_id}'"))
}

fn backup_pin_id(backup_id: &str) -> Result<(String, String), String> {
    let holder_lit = quote_sql_ascii(backup_id, "backup_id", MAX_BACKUP_ID_LEN)?;
    let pin_raw = format!("backup:{}", backup_id.trim());
    let pin_lit = quote_sql_ascii(&pin_raw, "pin_id", MAX_BACKUP_ID_LEN + 7)?;
    Ok((pin_lit, holder_lit))
}

pub(crate) fn build_acquire_backup_barrier_sql(
    project_id: &str,
    backup_id: &str,
    ttl_ms: i64,
) -> Result<String, String> {
    if ttl_ms <= 0 {
        return Err("backup pin ttl_ms must be positive".into());
    }
    let proj = quote_project_id(project_id)?;
    let (pin_id, holder_id) = backup_pin_id(backup_id)?;
    let lock_key = gc_barrier_lock_key(project_id);
    Ok(format!(
        "SELECT (COALESCE(to_regclass('public.plugin_artifact_pins'), to_regclass('plugin_artifact_pins')) IS NOT NULL) AS installed \\gset\n\
         \\if :installed\n\
         BEGIN;\n\
         SELECT pg_advisory_xact_lock({lock_key});\n\
         INSERT INTO plugin_artifact_pins\n\
             (project_id, pin_id, pin_kind, required_gc_state, archive_sha256, holder_id, expires_at_ms, created_at_ms)\n\
         VALUES ({proj}, {pin_id}, 'backup_snapshot', 'active', NULL, {holder_id},\n\
                 (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT + {ttl_ms},\n\
                 (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT)\n\
         ON CONFLICT (project_id, pin_id) DO UPDATE SET\n\
             pin_kind = EXCLUDED.pin_kind,\n\
             archive_sha256 = EXCLUDED.archive_sha256,\n\
             holder_id = EXCLUDED.holder_id,\n\
             expires_at_ms = EXCLUDED.expires_at_ms;\n\
         SELECT 'ACQUIRED=' || COUNT(*)\n\
         FROM plugin_s3_gc_queue\n\
         WHERE project_id = {proj}\n\
           AND lease_expires_at_ms IS NOT NULL\n\
           AND lease_expires_at_ms > (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT;\n\
         COMMIT;\n\
         \\else\n\
         SELECT 'NOT_INSTALLED=1';\n\
         \\endif\n"
    ))
}

pub(crate) fn build_count_in_flight_gc_sql(project_id: &str) -> Result<String, String> {
    let proj = quote_project_id(project_id)?;
    Ok(format!(
        "SELECT (COALESCE(to_regclass('public.plugin_s3_gc_queue'), to_regclass('plugin_s3_gc_queue')) IS NOT NULL) AS installed \\gset\n\
         \\if :installed\n\
         SELECT 'IN_FLIGHT=' || COUNT(*)\n\
         FROM plugin_s3_gc_queue\n\
         WHERE project_id = {proj}\n\
           AND lease_expires_at_ms IS NOT NULL\n\
           AND lease_expires_at_ms > (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT;\n\
         \\else\n\
         SELECT 'IN_FLIGHT=0';\n\
         \\endif\n"
    ))
}

pub(crate) fn build_release_backup_barrier_sql(
    project_id: &str,
    backup_id: &str,
) -> Result<String, String> {
    let proj = quote_project_id(project_id)?;
    let (pin_id, _) = backup_pin_id(backup_id)?;
    Ok(format!(
        "SELECT (COALESCE(to_regclass('public.plugin_artifact_pins'), to_regclass('plugin_artifact_pins')) IS NOT NULL) AS installed \\gset\n\
         \\if :installed\n\
         DELETE FROM plugin_artifact_pins\n\
         WHERE project_id = {proj}\n\
           AND pin_id = {pin_id}\n\
           AND pin_kind = 'backup_snapshot';\n\
         SELECT 'RELEASED=1';\n\
         \\else\n\
         SELECT 'NOT_INSTALLED=1';\n\
         \\endif\n"
    ))
}

pub(crate) fn build_list_referenced_artifacts_sql(project_id: &str) -> Result<String, String> {
    let proj = quote_project_id(project_id)?;
    Ok(format!(
        "SELECT (COALESCE(to_regclass('public.plugin_artifacts'), to_regclass('plugin_artifacts')) IS NOT NULL) AS installed \\gset\n\
         \\if :installed\n\
         SELECT DISTINCT 'ARTIFACT=' || a.archive_sha256 || E'\\t' || a.s3_object_key\n\
         FROM plugin_artifacts a\n\
         WHERE a.project_id = {proj}\n\
           AND (\n\
               EXISTS (\n\
                   SELECT 1 FROM plugin_desired_packages p\n\
                   WHERE p.project_id = a.project_id\n\
                     AND (p.current_archive_sha256 = a.archive_sha256\n\
                          OR p.previous_archive_sha256 = a.archive_sha256)\n\
               )\n\
               OR EXISTS (\n\
                   SELECT 1 FROM plugin_artifact_pins pin\n\
                   WHERE pin.project_id = a.project_id\n\
                     AND pin.archive_sha256 = a.archive_sha256\n\
                     AND pin.expires_at_ms > (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT\n\
               )\n\
           )\n\
         ORDER BY 1 ASC;\n\
         SELECT 'LIST_OK=1';\n\
         \\else\n\
         SELECT 'NOT_INSTALLED=1';\n\
         \\endif\n"
    ))
}

pub(crate) fn build_restore_cleanup_sql(project_id: &str, reason: &str) -> Result<String, String> {
    let proj = quote_project_id(project_id)?;
    let reason_lit = quote_sql_ascii(reason, "restore cleanup reason", MAX_REASON_LEN)?;
    let lock_key = gc_barrier_lock_key(project_id);
    Ok(format!(
        "SELECT (COALESCE(to_regclass('public.plugin_replica_state'), to_regclass('plugin_replica_state')) IS NOT NULL) AS installed \\gset\n\
         \\if :installed\n\
         BEGIN;\n\
         SELECT pg_advisory_xact_lock({lock_key});\n\
         WITH d AS (\n\
             DELETE FROM plugin_replica_state\n\
             WHERE project_id = {proj}\n\
             RETURNING 1\n\
         )\n\
         SELECT 'CLEARED_REPLICAS=' || COUNT(*) FROM d;\n\
         WITH d AS (\n\
             DELETE FROM plugin_artifact_pins\n\
             WHERE project_id = {proj}\n\
               AND pin_kind = 'backup_snapshot'\n\
             RETURNING 1\n\
         )\n\
         SELECT 'CLEARED_BACKUP_PINS=' || COUNT(*) FROM d;\n\
         UPDATE plugin_s3_gc_queue\n\
         SET lease_owner = NULL,\n\
             lease_expires_at_ms = NULL\n\
         WHERE project_id = {proj};\n\
         WITH u AS (\n\
             UPDATE plugin_tasks\n\
             SET status = 'failed',\n\
                 error_message = {reason_lit},\n\
                 finished_at_ms = (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT,\n\
                 lease_expires_at_ms = NULL\n\
             WHERE project_id = {proj}\n\
               AND status = 'running'\n\
             RETURNING 1\n\
         )\n\
         SELECT 'FAILED_INTERRUPTED_TASKS=' || COUNT(*) FROM u;\n\
         COMMIT;\n\
         \\else\n\
         SELECT 'NOT_INSTALLED=1';\n\
         \\endif\n"
    ))
}

pub(crate) fn parse_acquire_barrier_output(
    stdout: &str,
) -> Result<PluginBackupBarrierAcquisition, String> {
    for line in stdout.lines().map(str::trim) {
        if line == "NOT_INSTALLED=1" {
            return Ok(PluginBackupBarrierAcquisition::NotInstalled);
        }
        if let Some(raw) = line.strip_prefix("ACQUIRED=") {
            let count = raw.trim().parse::<u64>().map_err(|_| {
                format!("unexpected psql output for plugin backup barrier count: '{line}'")
            })?;
            return Ok(PluginBackupBarrierAcquisition::Acquired {
                in_flight_gc_deletions: count,
            });
        }
    }
    Err("psql did not report plugin backup barrier acquisition status".into())
}

pub(crate) fn parse_in_flight_gc_output(stdout: &str) -> Result<u64, String> {
    for line in stdout.lines().map(str::trim) {
        if let Some(raw) = line.strip_prefix("IN_FLIGHT=") {
            return raw.trim().parse::<u64>().map_err(|_| {
                format!("unexpected psql output for in-flight plugin GC count: '{line}'")
            });
        }
    }
    Err("psql did not report in-flight plugin GC deletion count".into())
}

pub(crate) fn parse_referenced_artifacts_output(
    stdout: &str,
) -> Result<Vec<ReferencedPluginArtifact>, String> {
    let mut artifacts = Vec::new();
    let mut completed = false;
    for line in stdout.lines().map(str::trim) {
        if line == "NOT_INSTALLED=1" {
            return Ok(Vec::new());
        }
        if line == "LIST_OK=1" {
            completed = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("ARTIFACT=") {
            let (sha, key) = rest.split_once('\t').ok_or_else(|| {
                format!("malformed referenced plugin artifact row from psql: '{line}'")
            })?;
            let sha = sha.trim();
            let key = key.trim();
            if !is_valid_sha256_hex(sha) || key.is_empty() {
                return Err(format!(
                    "invalid referenced plugin artifact metadata from psql: '{line}'"
                ));
            }
            artifacts.push(ReferencedPluginArtifact {
                s3_object_key: key.to_string(),
                archive_sha256: sha.to_ascii_lowercase(),
            });
        }
    }
    if !completed {
        return Err(
            "psql output truncated before completing referenced plugin artifact list".into(),
        );
    }
    Ok(artifacts)
}

pub(crate) fn parse_restore_cleanup_output(
    stdout: &str,
) -> Result<RestorePluginCleanupSummary, String> {
    let mut cleared_replicas = None;
    let mut cleared_backup_pins = None;
    let mut failed_interrupted_tasks = None;
    for line in stdout.lines().map(str::trim) {
        if line == "NOT_INSTALLED=1" {
            return Ok(RestorePluginCleanupSummary::default());
        }
        if let Some(raw) = line.strip_prefix("CLEARED_REPLICAS=") {
            cleared_replicas = Some(
                raw.trim()
                    .parse::<u64>()
                    .map_err(|_| format!("invalid CLEARED_REPLICAS count: '{line}'"))?,
            );
        } else if let Some(raw) = line.strip_prefix("CLEARED_BACKUP_PINS=") {
            cleared_backup_pins = Some(
                raw.trim()
                    .parse::<u64>()
                    .map_err(|_| format!("invalid CLEARED_BACKUP_PINS count: '{line}'"))?,
            );
        } else if let Some(raw) = line.strip_prefix("FAILED_INTERRUPTED_TASKS=") {
            failed_interrupted_tasks = Some(
                raw.trim()
                    .parse::<u64>()
                    .map_err(|_| format!("invalid FAILED_INTERRUPTED_TASKS count: '{line}'"))?,
            );
        }
    }
    match (
        cleared_replicas,
        cleared_backup_pins,
        failed_interrupted_tasks,
    ) {
        (Some(replicas), Some(pins), Some(tasks)) => Ok(RestorePluginCleanupSummary {
            installed: true,
            cleared_replicas: replicas,
            cleared_backup_pins: pins,
            failed_interrupted_tasks: tasks,
        }),
        _ => Err("psql output truncated before completing post-restore plugin cleanup".into()),
    }
}

fn full_source_key(s3_source_prefix: Option<&str>, relative_key: &str) -> String {
    match s3_source_prefix
        .map(str::trim)
        .map(|s| s.trim_matches('/'))
        .filter(|s| !s.is_empty())
    {
        Some(prefix) => format!("{prefix}/{relative_key}"),
        None => relative_key.to_string(),
    }
}

/// Fail closed before writing `manifest.json` if any referenced plugin artifact recorded in
/// PostgreSQL is missing from the backed-up S3 object set or has a mismatched SHA-256 digest.
pub fn verify_referenced_plugin_artifacts_in_backup(
    referenced: &[ReferencedPluginArtifact],
    s3_objects: &[BackupS3Object],
    s3_source_prefix: Option<&str>,
) -> Result<(), String> {
    if referenced.is_empty() {
        return Ok(());
    }
    let mut by_source_key: HashMap<String, &BackupS3Object> =
        HashMap::with_capacity(s3_objects.len());
    for obj in s3_objects {
        by_source_key.insert(full_source_key(s3_source_prefix, &obj.relative_key), obj);
    }
    for art in referenced {
        let lookup_key = art.s3_object_key.trim_start_matches('/');
        let Some(copied) = by_source_key.get(lookup_key) else {
            return Err(format!(
                "backup is missing referenced plugin artifact '{}' (expected sha256={}); refusing to publish incomplete backup manifest",
                art.s3_object_key, art.archive_sha256
            ));
        };
        if !copied.sha256.eq_ignore_ascii_case(&art.archive_sha256) {
            return Err(format!(
                "backup SHA-256 mismatch for referenced plugin artifact '{}': expected {}, copied {}; refusing to publish corrupted backup manifest",
                art.s3_object_key, art.archive_sha256, copied.sha256
            ));
        }
    }
    Ok(())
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

async fn run_command_with_stdin_cancellable(
    cmd: &mut Command,
    stdin_payload: &[u8],
    cancel: &CancellationToken,
    label: &str,
) -> Result<Output, String> {
    if cancel.is_cancelled() {
        return Err(format!("{label} cancelled by termination signal"));
    }
    cmd.kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|err| format!("failed to execute {label}: {err}"))?;
    let mut stdin_pipe = child
        .stdin
        .take()
        .ok_or_else(|| format!("{label} stdin pipe unavailable"))?;
    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| format!("{label} stdout pipe unavailable"))?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| format!("{label} stderr pipe unavailable"))?;

    let payload = stdin_payload.to_vec();
    let stdin_task = tokio::spawn(async move {
        let _ = stdin_pipe.write_all(&payload).await;
        let _ = stdin_pipe.shutdown().await;
    });
    let stdout_task = tokio::spawn(read_all_pipe(stdout_pipe));
    let stderr_task = tokio::spawn(read_bounded_stderr(stderr_pipe));

    let status = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            stdin_task.abort();
            stdout_task.abort();
            stderr_task.abort();
            return Err(format!("{label} cancelled by termination signal"));
        }
        res = child.wait() => {
            res.map_err(|err| format!("failed waiting for {label}: {err}"))?
        }
    };

    let _ = stdin_task.await;
    let stdout = stdout_task.await.unwrap_or_default();
    let stderr = stderr_task.await.unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

impl SystemPgTools {
    async fn run_psql_script_cancellable(
        &self,
        conn: &PgConnectionConfig,
        scratch_dir: &Path,
        sql: &str,
        cancel: &CancellationToken,
        label: &str,
    ) -> Result<String, String> {
        let pgpass = PgPassGuard::create(scratch_dir, conn)?;
        let mut cmd = Command::new(&self.psql_bin);
        cmd.args([
            "--no-psqlrc",
            "--tuples-only",
            "--no-align",
            "--quiet",
            "--set=ON_ERROR_STOP=1",
            "--file=-",
        ]);
        apply_pg_env(&mut cmd, conn, pgpass.as_ref().map(PgPassGuard::path));

        let hardened_sql = format!("SET standard_conforming_strings = on;\n{sql}");
        let output =
            run_command_with_stdin_cancellable(&mut cmd, hardened_sql.as_bytes(), cancel, label)
                .await?;
        drop(pgpass);

        if !output.status.success() {
            return Err(format!(
                "{label} failed with status {}: {}",
                output.status,
                format_stderr_snippet(&output.stderr, conn)
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    pub(super) async fn acquire_plugin_backup_barrier_psql(
        &self,
        conn: &PgConnectionConfig,
        scratch_dir: &Path,
        project_id: &str,
        backup_id: &str,
        ttl_ms: i64,
        cancel: &CancellationToken,
    ) -> Result<PluginBackupBarrierAcquisition, String> {
        let sql = build_acquire_backup_barrier_sql(project_id, backup_id, ttl_ms)?;
        let stdout = self
            .run_psql_script_cancellable(
                conn,
                scratch_dir,
                &sql,
                cancel,
                "psql acquire plugin backup barrier",
            )
            .await?;
        parse_acquire_barrier_output(&stdout)
    }

    pub(super) async fn count_in_flight_plugin_gc_deletions_psql(
        &self,
        conn: &PgConnectionConfig,
        scratch_dir: &Path,
        project_id: &str,
        cancel: &CancellationToken,
    ) -> Result<u64, String> {
        let sql = build_count_in_flight_gc_sql(project_id)?;
        let stdout = self
            .run_psql_script_cancellable(
                conn,
                scratch_dir,
                &sql,
                cancel,
                "psql count in-flight plugin GC deletions",
            )
            .await?;
        parse_in_flight_gc_output(&stdout)
    }

    pub(super) async fn release_plugin_backup_barrier_psql(
        &self,
        conn: &PgConnectionConfig,
        scratch_dir: &Path,
        project_id: &str,
        backup_id: &str,
    ) -> Result<(), String> {
        let sql = build_release_backup_barrier_sql(project_id, backup_id)?;
        let cleanup_cancel = CancellationToken::new();
        tokio::time::timeout(
            RELEASE_BARRIER_TIMEOUT,
            self.run_psql_script_cancellable(
                conn,
                scratch_dir,
                &sql,
                &cleanup_cancel,
                "psql release plugin backup barrier",
            ),
        )
        .await
        .map_err(|_| "timed out releasing plugin backup barrier pin".to_string())??;
        Ok(())
    }

    pub(super) async fn list_referenced_plugin_artifacts_psql(
        &self,
        conn: &PgConnectionConfig,
        scratch_dir: &Path,
        project_id: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<ReferencedPluginArtifact>, String> {
        let sql = build_list_referenced_artifacts_sql(project_id)?;
        let stdout = self
            .run_psql_script_cancellable(
                conn,
                scratch_dir,
                &sql,
                cancel,
                "psql list referenced plugin artifacts",
            )
            .await?;
        parse_referenced_artifacts_output(&stdout)
    }

    pub(super) async fn cleanup_plugin_registry_after_restore_psql(
        &self,
        conn: &PgConnectionConfig,
        scratch_dir: &Path,
        project_id: &str,
        reason: &str,
        cancel: &CancellationToken,
    ) -> Result<RestorePluginCleanupSummary, String> {
        let sql = build_restore_cleanup_sql(project_id, reason)?;
        let stdout = self
            .run_psql_script_cancellable(
                conn,
                scratch_dir,
                &sql,
                cancel,
                "psql post-restore plugin registry cleanup",
            )
            .await?;
        parse_restore_cleanup_output(&stdout)
    }
}
