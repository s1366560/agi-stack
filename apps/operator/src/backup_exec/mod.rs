//! Deterministic backup, restore, and cleanup execution engine (`backup-exec`, `restore-exec`, `cleanup-exec`).

pub mod cleanup_exec;
pub mod env;
pub mod manifest;
pub mod pg_compat;
pub mod pg_conn;
pub mod pg_restore;
pub mod pg_tools;
pub mod plugin_pins;
pub mod restore_exec;
mod s3_restore;
pub mod s3_sync;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_boundaries;
#[cfg(test)]
mod tests_connector;
#[cfg(test)]
mod tests_pg_atomic;
#[cfg(test)]
mod tests_plugin_pins;
#[cfg(test)]
mod tests_pr2c;

use std::fs;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;

use agistack_storage_s3::{connect_with_config, S3Config};
use async_trait::async_trait;
use chrono::Utc;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use crate::builders::TERMINATION_LOG_PATH;

pub use crate::crd::validate_disjoint_s3_prefixes;
pub use cleanup_exec::{
    load_cleanup_env_from_lookup, run_cleanup_exec, run_cleanup_exec_with_cancel,
    run_cleanup_with_connector_cancellable, CleanupExecEnv,
};
pub use env::{
    load_backup_env_from_lookup, load_restore_env_from_lookup, record_env_failure_from_lookup,
    BackupExecEnv, RestoreExecEnv,
};
pub use manifest::{
    compute_vault_key_fingerprint, is_valid_sha256_hex, redact_secrets, sha256_bytes_hex,
    sha256_file_hex, validate_relative_object_key, verify_vault_key_fingerprint,
    write_termination_summary, BackupManifest, BackupS3Object, TerminationSummary,
    MAX_TERMINATION_SUMMARY_BYTES,
};
pub use pg_compat::{
    filter_sql_stream_for_server, needs_legacy_server_sql_filter, parse_pg_tool_major_version,
    parse_server_version_num, PgSqlCompatFilter,
};
pub use pg_tools::{
    extract_required_extensions, filter_pg_restore_toc, filter_pg_restore_toc_with_installed,
    validate_pg_extension_name, PgConnectionConfig, PgToolRunner, SystemPgTools,
    PRE_RESTORE_CLEANUP_SQL,
};
pub use plugin_pins::{
    gc_barrier_lock_key, validate_pg_project_id, verify_referenced_plugin_artifacts_in_backup,
    PluginBackupBarrierAcquisition, ReferencedPluginArtifact, RestorePluginCleanupSummary,
    DEFAULT_BACKUP_PIN_TTL_MS, DEFAULT_GC_DRAIN_POLL_INTERVAL, DEFAULT_GC_DRAIN_TIMEOUT,
    DEFAULT_PG_PROJECT_ID,
};
pub use restore_exec::{
    run_restore_exec, run_restore_exec_with_cancel, run_restore_with_connector,
    run_restore_with_connector_cancellable, run_restore_with_deps,
    run_restore_with_deps_cancellable, verify_s3_source_prefix_match,
};
pub use s3_sync::{
    backup_root_prefix, backup_s3_objects, ensure_key_under_prefix, normalize_s3_prefix,
    object_parent_prefix, restore_s3_objects, validate_backup_s3_prefixes,
    validate_cleanup_prefix_scope, validate_remote_cleanup_prefix, validate_restore_purge_safety,
    verify_backup_s3_objects, ObjectTransferStore, S3RestoreOutcome, S3RestoreParams,
    S3TransferAdapter, TransferLimits, DEFAULT_TRANSFER_MAX_DUMP_BYTES,
    DEFAULT_TRANSFER_MAX_OBJECT_BYTES,
};

/// Clone an [`S3Config`] for strictly read-only operations (`ensure_bucket = false`) so
/// connecting performs `HeadBucket` rather than a mutating `CreateBucket` API call.
pub fn read_only_s3_config(cfg: &S3Config) -> S3Config {
    let mut ro = cfg.clone();
    ro.ensure_bucket = false;
    ro
}

/// Abstraction for establishing [`ObjectTransferStore`] connections from [`S3Config`].
///
/// Enables deferring target S3 connections until Phase 2 of restore and verifying read-only
/// `ensure_bucket` flags deterministically in unit tests.
#[async_trait]
pub trait ObjectStoreConnector: Send + Sync {
    async fn connect(&self, cfg: &S3Config) -> Result<Arc<dyn ObjectTransferStore>, String>;

    async fn connect_with_limits(
        &self,
        cfg: &S3Config,
        _limits: TransferLimits,
    ) -> Result<Arc<dyn ObjectTransferStore>, String> {
        self.connect(cfg).await
    }
}

/// Production [`ObjectStoreConnector`] backed by `agistack_storage_s3::connect_with_config`.
#[derive(Clone, Copy, Debug, Default)]
pub struct S3StoreConnector;

#[async_trait]
impl ObjectStoreConnector for S3StoreConnector {
    async fn connect(&self, cfg: &S3Config) -> Result<Arc<dyn ObjectTransferStore>, String> {
        self.connect_with_limits(cfg, TransferLimits::default())
            .await
    }

    async fn connect_with_limits(
        &self,
        cfg: &S3Config,
        limits: TransferLimits,
    ) -> Result<Arc<dyn ObjectTransferStore>, String> {
        let store = connect_with_config(cfg)
            .await
            .map_err(|err| format!("{err}"))?;
        Ok(Arc::new(S3TransferAdapter::with_limits(store, limits)))
    }
}

pub(crate) fn create_private_scratch_dir(base_dir: &Path, prefix: &str) -> Result<TempDir, String> {
    fs::create_dir_all(base_dir).map_err(|err| {
        format!(
            "failed to create scratch base directory '{}': {err}",
            base_dir.display()
        )
    })?;
    let dir = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(base_dir)
        .map_err(|err| {
            format!(
                "failed to create scratch working directory in '{}': {err}",
                base_dir.display()
            )
        })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))
            .map_err(|err| format!("failed to secure scratch working directory: {err}"))?;
    }
    Ok(dir)
}

pub(crate) fn record_termination_summary(
    path: &Path,
    summary: &TerminationSummary,
) -> Result<(), String> {
    match write_termination_summary(path, summary) {
        Ok(()) => Ok(()),
        Err(err) if path == Path::new(TERMINATION_LOG_PATH) => {
            tracing::warn!(error = %err, "default termination log path unavailable; continuing");
            Ok(())
        }
        Err(err) => Err(err),
    }
}

pub(crate) fn record_failure_summary(
    path: &Path,
    operation: &str,
    backup_id: Option<String>,
    manifest_key: Option<String>,
    validate_only: Option<bool>,
    redacted_error: &str,
) {
    let summary = TerminationSummary {
        operation: operation.to_string(),
        ok: false,
        backup_id,
        manifest_key,
        postgres_dump_sha256: None,
        postgres_dump_bytes: None,
        s3_object_count: None,
        s3_purged_count: None,
        vault_key_fingerprint: None,
        cluster_image: None,
        validate_only,
        message: Some(redacted_error.to_string()),
    };
    if let Err(err) = write_termination_summary(path, &summary) {
        tracing::warn!(error = %err, "failed to write failure termination summary");
    }
}

pub(crate) fn redact_with_strings(text: &str, secrets: &[String]) -> String {
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    redact_secrets(text, &refs)
}

pub(crate) fn check_cancelled(cancel: &CancellationToken, op: &str) -> Result<(), String> {
    if cancel.is_cancelled() {
        Err(format!("{op} cancelled by termination signal"))
    } else {
        Ok(())
    }
}

pub(crate) async fn run_cancellable<T, F>(
    cancel: &CancellationToken,
    op: &str,
    fut: F,
) -> Result<T, String>
where
    F: Future<Output = Result<T, String>>,
{
    check_cancelled(cancel, op)?;
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(format!("{op} cancelled by termination signal")),
        res = fut => res,
    }
}

/// Execute a backup using real `pg_dump` and S3 connections.
pub async fn run_backup_exec(env: BackupExecEnv) -> Result<TerminationSummary, String> {
    run_backup_exec_with_cancel(env, CancellationToken::new()).await
}

/// Execute a backup using real `pg_dump` and S3 connections with cooperative signal cancellation.
pub async fn run_backup_exec_with_cancel(
    env: BackupExecEnv,
    cancel: CancellationToken,
) -> Result<TerminationSummary, String> {
    run_backup_with_connector_cancellable(
        &env,
        &SystemPgTools::default(),
        &S3StoreConnector,
        cancel,
    )
    .await
}

async fn run_backup_with_connector_inner(
    env: &BackupExecEnv,
    pg_runner: &dyn PgToolRunner,
    connector: &dyn ObjectStoreConnector,
    cancel: &CancellationToken,
) -> Result<TerminationSummary, String> {
    check_cancelled(cancel, "backup")?;
    env.validate()?;
    let limits = env.transfer_limits();
    let backup_store = run_cancellable(cancel, "backup", async {
        connector
            .connect_with_limits(&env.backup_s3, limits)
            .await
            .map_err(|err| format!("failed to connect to backup S3 bucket: {err}"))
    })
    .await?;
    let source_store = if env.include_s3_artifacts {
        let src_cfg = env.source_s3.as_ref().ok_or_else(|| {
            "source S3 configuration is required when includeS3Artifacts is true".to_string()
        })?;
        // Backup only reads from source_s3; never issue a mutating CreateBucket on source.
        let ro_src = read_only_s3_config(src_cfg);
        let store = run_cancellable(cancel, "backup", async {
            connector
                .connect_with_limits(&ro_src, limits)
                .await
                .map_err(|err| format!("failed to connect to source S3 bucket: {err}"))
        })
        .await?;
        Some(store)
    } else {
        None
    };

    run_backup_inner(
        env,
        pg_runner,
        source_store.as_deref(),
        backup_store.as_ref(),
        cancel,
    )
    .await
}

/// Execute backup workflow against an injected PostgreSQL runner and S3 store connector.
pub async fn run_backup_with_connector(
    env: &BackupExecEnv,
    pg_runner: &dyn PgToolRunner,
    connector: &dyn ObjectStoreConnector,
) -> Result<TerminationSummary, String> {
    run_backup_with_connector_cancellable(env, pg_runner, connector, CancellationToken::new()).await
}

/// Execute backup workflow with cooperative cancellation against injected dependencies.
pub async fn run_backup_with_connector_cancellable(
    env: &BackupExecEnv,
    pg_runner: &dyn PgToolRunner,
    connector: &dyn ObjectStoreConnector,
    cancel: CancellationToken,
) -> Result<TerminationSummary, String> {
    let secrets = env.secret_values();
    match run_backup_with_connector_inner(env, pg_runner, connector, &cancel).await {
        Ok(summary) => {
            record_termination_summary(&env.termination_log_path, &summary)?;
            Ok(summary)
        }
        Err(err) => {
            let redacted = redact_with_strings(&err, &secrets);
            record_failure_summary(
                &env.termination_log_path,
                "backup",
                Some(env.backup_id.clone()),
                None,
                None,
                &redacted,
            );
            Err(redacted)
        }
    }
}

async fn wait_for_plugin_gc_drain(
    pg_runner: &dyn PgToolRunner,
    pg_conn: &PgConnectionConfig,
    scratch_dir: &Path,
    project_id: &str,
    in_flight: &mut u64,
    cancel: &CancellationToken,
) -> Result<(), String> {
    if *in_flight == 0 {
        return Ok(());
    }
    let timeout = pg_runner.plugin_gc_drain_timeout();
    let poll_interval = pg_runner
        .plugin_gc_drain_poll_interval()
        .max(std::time::Duration::from_millis(1));
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        check_cancelled(cancel, "backup")?;
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(format!(
                "timed out waiting for {} in-flight plugin S3 GC deletion(s) to drain before pg_dump",
                *in_flight
            ));
        }
        let sleep_for = poll_interval.min(deadline.saturating_duration_since(now));
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err("backup cancelled by termination signal".into());
            }
            () = tokio::time::sleep(sleep_for) => {}
        }
        *in_flight = pg_runner
            .count_in_flight_plugin_gc_deletions(pg_conn, scratch_dir, project_id, cancel)
            .await?;
        if *in_flight == 0 {
            return Ok(());
        }
    }
}

async fn run_backup_inner(
    env: &BackupExecEnv,
    pg_runner: &dyn PgToolRunner,
    source_store: Option<&dyn ObjectTransferStore>,
    backup_store: &dyn ObjectTransferStore,
    cancel: &CancellationToken,
) -> Result<TerminationSummary, String> {
    check_cancelled(cancel, "backup")?;
    env.validate()?;
    let pg_conn = PgConnectionConfig::parse_database_url(&env.database_url)?;
    let vault_key_fingerprint = match env.vault_master_key.as_deref() {
        Some(raw) => Some(compute_vault_key_fingerprint(raw)?),
        None => None,
    };
    let backup_root = backup_root_prefix(env.backup_s3.key_prefix.as_deref(), &env.backup_id)?;
    let scratch = create_private_scratch_dir(&env.scratch_dir, "agistack-backup-")?;
    let dump_path = scratch.path().join("postgres.dump");

    let barrier = pg_runner
        .acquire_plugin_backup_barrier(
            &pg_conn,
            scratch.path(),
            &env.pg_project_id,
            &env.backup_id,
            DEFAULT_BACKUP_PIN_TTL_MS,
            cancel,
        )
        .await?;
    let barrier_acquired = matches!(barrier, PluginBackupBarrierAcquisition::Acquired { .. });

    let body_res: Result<TerminationSummary, String> = async {
        if let PluginBackupBarrierAcquisition::Acquired {
            mut in_flight_gc_deletions,
        } = barrier
        {
            wait_for_plugin_gc_drain(
                pg_runner,
                &pg_conn,
                scratch.path(),
                &env.pg_project_id,
                &mut in_flight_gc_deletions,
                cancel,
            )
            .await?;
        }

        let referenced_before = if env.include_s3_artifacts && barrier_acquired {
            pg_runner
                .list_referenced_plugin_artifacts(
                    &pg_conn,
                    scratch.path(),
                    &env.pg_project_id,
                    cancel,
                )
                .await?
        } else {
            Vec::new()
        };

        pg_runner
            .dump_cancellable(&pg_conn, &dump_path, scratch.path(), cancel)
            .await?;
        check_cancelled(cancel, "backup")?;
        let (postgres_dump_sha256, postgres_dump_bytes) = sha256_file_hex(&dump_path)?;
        if postgres_dump_bytes == 0 {
            return Err("pg_dump produced an empty 0-byte dump file".into());
        }
        let effective_max_dump_bytes = env.max_dump_bytes.min(backup_store.max_dump_bytes());
        if postgres_dump_bytes > effective_max_dump_bytes {
            return Err(format!(
                "PostgreSQL dump size {postgres_dump_bytes} bytes exceeds backup/restore limit ({effective_max_dump_bytes} bytes); refusing to publish unrestorable backup (raise AGISTACK_BACKUP_MAX_DUMP_BYTES on both backup and restore if larger dumps are required)"
            ));
        }
        let postgres_dump_key = format!("{backup_root}/postgres.dump");
        backup_store
            .put_file_cancellable(
                &postgres_dump_key,
                &dump_path,
                Some("application/octet-stream"),
                cancel,
            )
            .await?;

        let referenced_union = if env.include_s3_artifacts && barrier_acquired {
            let referenced_after = pg_runner
                .list_referenced_plugin_artifacts(
                    &pg_conn,
                    scratch.path(),
                    &env.pg_project_id,
                    cancel,
                )
                .await?;
            let mut merged: std::collections::BTreeSet<(String, String)> =
                std::collections::BTreeSet::new();
            for art in referenced_before.into_iter().chain(referenced_after) {
                merged.insert((art.s3_object_key, art.archive_sha256));
            }
            merged
                .into_iter()
                .map(|(s3_object_key, archive_sha256)| ReferencedPluginArtifact {
                    s3_object_key,
                    archive_sha256,
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };

        let s3_source_prefix = match env.source_s3.as_ref() {
            Some(src) => normalize_s3_prefix(src.key_prefix.as_deref())?,
            None => None,
        };
        let s3_objects = if env.include_s3_artifacts {
            let src_store = source_store.ok_or_else(|| {
                "source S3 transfer store is required when includeS3Artifacts is true".to_string()
            })?;
            run_cancellable(
                cancel,
                "backup",
                backup_s3_objects(
                    src_store,
                    backup_store,
                    s3_source_prefix.as_deref(),
                    &backup_root,
                ),
            )
            .await?
        } else {
            Vec::new()
        };

        if env.include_s3_artifacts && barrier_acquired {
            verify_referenced_plugin_artifacts_in_backup(
                &referenced_union,
                &s3_objects,
                s3_source_prefix.as_deref(),
            )?;
        }

        let manifest = BackupManifest {
            backup_id: env.backup_id.clone(),
            cluster_name: env.cluster_name.clone(),
            cluster_namespace: env.cluster_namespace.clone(),
            agistack_image: env.cluster_image.clone(),
            created_at: Utc::now().to_rfc3339(),
            postgres_dump_key,
            postgres_dump_sha256: postgres_dump_sha256.clone(),
            postgres_dump_bytes,
            s3_source_prefix,
            s3_objects,
            vault_key_fingerprint: vault_key_fingerprint.clone(),
        };
        manifest.validate_structure()?;

        let manifest_bytes = serde_json::to_vec_pretty(&manifest)
            .map_err(|err| format!("failed to serialize backup manifest: {err}"))?;
        let manifest_key = format!("{backup_root}/manifest.json");
        run_cancellable(
            cancel,
            "backup",
            backup_store.put_bytes(&manifest_key, manifest_bytes, Some("application/json")),
        )
        .await?;

        Ok(TerminationSummary {
            operation: "backup".to_string(),
            ok: true,
            backup_id: Some(env.backup_id.clone()),
            manifest_key: Some(manifest_key),
            postgres_dump_sha256: Some(postgres_dump_sha256),
            postgres_dump_bytes: Some(postgres_dump_bytes),
            s3_object_count: Some(manifest.s3_objects.len() as u64),
            s3_purged_count: None,
            vault_key_fingerprint,
            cluster_image: Some(env.cluster_image.clone()),
            validate_only: None,
            message: Some("backup completed".to_string()),
        })
    }
    .await;

    if barrier_acquired {
        if let Err(release_err) = pg_runner
            .release_plugin_backup_barrier(
                &pg_conn,
                scratch.path(),
                &env.pg_project_id,
                &env.backup_id,
            )
            .await
        {
            tracing::warn!(
                backup_id = %env.backup_id,
                project_id = %env.pg_project_id,
                error = %release_err,
                "failed to release plugin backup_snapshot barrier pin; TTL will expire it automatically"
            );
        }
    }

    body_res
}

/// Execute backup workflow against injected PostgreSQL and S3 adapters (used by tests).
pub async fn run_backup_with_deps(
    env: &BackupExecEnv,
    pg_runner: &dyn PgToolRunner,
    source_store: Option<&dyn ObjectTransferStore>,
    backup_store: &dyn ObjectTransferStore,
) -> Result<TerminationSummary, String> {
    run_backup_with_deps_cancellable(
        env,
        pg_runner,
        source_store,
        backup_store,
        CancellationToken::new(),
    )
    .await
}

/// Execute backup workflow with cooperative cancellation against injected adapters (used by tests).
pub async fn run_backup_with_deps_cancellable(
    env: &BackupExecEnv,
    pg_runner: &dyn PgToolRunner,
    source_store: Option<&dyn ObjectTransferStore>,
    backup_store: &dyn ObjectTransferStore,
    cancel: CancellationToken,
) -> Result<TerminationSummary, String> {
    let secrets = env.secret_values();
    match run_backup_inner(env, pg_runner, source_store, backup_store, &cancel).await {
        Ok(summary) => {
            record_termination_summary(&env.termination_log_path, &summary)?;
            Ok(summary)
        }
        Err(err) => {
            let redacted = redact_with_strings(&err, &secrets);
            record_failure_summary(
                &env.termination_log_path,
                "backup",
                Some(env.backup_id.clone()),
                None,
                None,
                &redacted,
            );
            Err(redacted)
        }
    }
}
