//! Deterministic restore and validation execution engine (`agistack-operator restore-exec`).

use tokio_util::sync::CancellationToken;

use super::env::RestoreExecEnv;
use super::manifest::{
    compute_vault_key_fingerprint, sha256_file_hex, verify_vault_key_fingerprint, BackupManifest,
    TerminationSummary,
};
use super::pg_tools::{PgConnectionConfig, PgToolRunner, SystemPgTools};
use super::s3_sync::{
    ensure_key_under_prefix, normalize_s3_prefix, validate_restore_purge_safety,
    verify_backup_s3_objects, ObjectTransferStore, S3RestoreOutcome, S3RestoreParams,
};
use super::{
    check_cancelled, create_private_scratch_dir, read_only_s3_config, record_failure_summary,
    record_termination_summary, redact_with_strings, run_cancellable, ObjectStoreConnector,
    S3StoreConnector,
};

/// Fail closed when the source S3 `keyPrefix` recorded in a backup manifest differs from the
/// target cluster's `storage.s3.keyPrefix`, unless `ignore_mismatch` is explicitly enabled.
pub fn verify_s3_source_prefix_match(
    manifest_prefix: Option<&str>,
    target_prefix: Option<&str>,
    ignore_mismatch: bool,
) -> Result<(), String> {
    let norm_manifest = normalize_s3_prefix(manifest_prefix)?;
    let norm_target = normalize_s3_prefix(target_prefix)?;
    if norm_manifest == norm_target || ignore_mismatch {
        return Ok(());
    }
    let src_label = norm_manifest.as_deref().unwrap_or("<empty>");
    let dst_label = norm_target.as_deref().unwrap_or("<empty>");
    Err(format!(
        "backup S3 source keyPrefix '{src_label}' does not match target cluster storage.s3.keyPrefix '{dst_label}': PostgreSQL stores full S3 object keys including keyPrefix, so restoring across different keyPrefixes can break stored artifact lookups (set spec.ignoreS3PrefixMismatch=true to override)"
    ))
}

/// Execute a backup validation/restore using real `pg_restore`/`psql` and S3 connections.
pub async fn run_restore_exec(env: RestoreExecEnv) -> Result<TerminationSummary, String> {
    run_restore_exec_with_cancel(env, CancellationToken::new()).await
}

/// Execute a backup validation/restore with cooperative signal cancellation.
pub async fn run_restore_exec_with_cancel(
    env: RestoreExecEnv,
    cancel: CancellationToken,
) -> Result<TerminationSummary, String> {
    run_restore_with_connector_cancellable(
        &env,
        &SystemPgTools::default(),
        &S3StoreConnector,
        cancel,
    )
    .await
}

enum RestoreSourceStore<'a> {
    Preconnected(Option<&'a dyn ObjectTransferStore>),
    Deferred(&'a dyn ObjectStoreConnector),
}

async fn run_restore_with_connector_inner(
    env: &RestoreExecEnv,
    pg_runner: &dyn PgToolRunner,
    connector: &dyn ObjectStoreConnector,
    cancel: &CancellationToken,
) -> Result<TerminationSummary, String> {
    check_cancelled(cancel, "restore")?;
    env.validate()?;
    let limits = env.transfer_limits();
    // Restore only reads from backup_s3; never issue a mutating CreateBucket on backup bucket.
    let ro_backup = read_only_s3_config(&env.backup_s3);
    let backup_store = run_cancellable(cancel, "restore", async {
        connector
            .connect_with_limits(&ro_backup, limits)
            .await
            .map_err(|err| format!("failed to connect to backup S3 bucket: {err}"))
    })
    .await?;
    run_restore_inner(
        env,
        pg_runner,
        RestoreSourceStore::Deferred(connector),
        backup_store.as_ref(),
        cancel,
    )
    .await
}

/// Execute restore/validate workflow against an injected PostgreSQL runner and S3 connector.
pub async fn run_restore_with_connector(
    env: &RestoreExecEnv,
    pg_runner: &dyn PgToolRunner,
    connector: &dyn ObjectStoreConnector,
) -> Result<TerminationSummary, String> {
    run_restore_with_connector_cancellable(env, pg_runner, connector, CancellationToken::new())
        .await
}

/// Execute restore/validate workflow with cooperative cancellation against an injected connector.
pub async fn run_restore_with_connector_cancellable(
    env: &RestoreExecEnv,
    pg_runner: &dyn PgToolRunner,
    connector: &dyn ObjectStoreConnector,
    cancel: CancellationToken,
) -> Result<TerminationSummary, String> {
    let secrets = env.secret_values();
    let op = if env.validate_only {
        "restore-validate"
    } else {
        "restore"
    };
    match run_restore_with_connector_inner(env, pg_runner, connector, &cancel).await {
        Ok(summary) => {
            record_termination_summary(&env.termination_log_path, &summary)?;
            Ok(summary)
        }
        Err(err) => {
            let redacted = redact_with_strings(&err, &secrets);
            record_failure_summary(
                &env.termination_log_path,
                op,
                None,
                Some(env.manifest_key.clone()),
                Some(env.validate_only),
                &redacted,
            );
            Err(redacted)
        }
    }
}

async fn run_restore_inner(
    env: &RestoreExecEnv,
    pg_runner: &dyn PgToolRunner,
    source_store: RestoreSourceStore<'_>,
    backup_store: &dyn ObjectTransferStore,
    cancel: &CancellationToken,
) -> Result<TerminationSummary, String> {
    let op = if env.validate_only {
        "restore-validate"
    } else {
        "restore"
    };
    check_cancelled(cancel, op)?;
    env.validate()?;
    let pg_conn = PgConnectionConfig::parse_database_url(&env.database_url)?;
    let target_vault_fp = match env.vault_master_key.as_deref() {
        Some(raw) => Some(compute_vault_key_fingerprint(raw)?),
        None => None,
    };

    // Phase 1: Download & validate manifest, vault fingerprint, purge/keyPrefix guards, and ALL
    // SHA-256 checksums BEFORE connecting target S3 or mutating PostgreSQL / S3.
    let manifest_bytes = run_cancellable(cancel, op, backup_store.get_bytes(&env.manifest_key))
        .await?
        .ok_or_else(|| format!("backup manifest '{}' not found", env.manifest_key))?;
    let manifest: BackupManifest = serde_json::from_slice(&manifest_bytes).map_err(|err| {
        format!(
            "failed to parse backup manifest '{}': {err}",
            env.manifest_key
        )
    })?;
    manifest.validate_structure()?;

    ensure_key_under_prefix(
        &manifest.postgres_dump_key,
        env.backup_s3.key_prefix.as_deref(),
        "manifest.postgresDumpKey",
    )?;
    for obj in &manifest.s3_objects {
        ensure_key_under_prefix(
            &obj.backup_key,
            env.backup_s3.key_prefix.as_deref(),
            "manifest.s3Objects[].backupKey",
        )?;
    }

    verify_vault_key_fingerprint(
        manifest.vault_key_fingerprint.as_deref(),
        target_vault_fp.as_deref(),
        env.ignore_vault_key_mismatch,
    )?;

    if env.restore_s3_artifacts {
        let src_cfg = env.source_s3.as_ref().ok_or_else(|| {
            "source S3 configuration is required when restoreS3Artifacts is true".to_string()
        })?;
        validate_restore_purge_safety(
            &src_cfg.bucket,
            src_cfg.key_prefix.as_deref(),
            &env.backup_s3.bucket,
            env.backup_s3.key_prefix.as_deref(),
            &env.manifest_key,
            &manifest,
            env.purge_s3_prefix_before_restore,
        )?;
    }

    verify_s3_source_prefix_match(
        manifest.s3_source_prefix.as_deref(),
        env.source_s3.as_ref().and_then(|s| s.key_prefix.as_deref()),
        env.ignore_s3_prefix_mismatch,
    )?;

    let effective_max_dump_bytes = env.max_dump_bytes.min(backup_store.max_dump_bytes());
    if manifest.postgres_dump_bytes > effective_max_dump_bytes {
        return Err(format!(
            "backup PostgreSQL dump '{}' declares {} bytes, exceeding restore limit ({effective_max_dump_bytes} bytes); raise AGISTACK_BACKUP_MAX_DUMP_BYTES to restore",
            manifest.postgres_dump_key, manifest.postgres_dump_bytes
        ));
    }

    let scratch = create_private_scratch_dir(&env.scratch_dir, "agistack-restore-")?;
    let dump_path = scratch.path().join("postgres.dump");
    let downloaded_bytes = run_cancellable(
        cancel,
        op,
        backup_store.get_file(&manifest.postgres_dump_key, &dump_path),
    )
    .await?
    .ok_or_else(|| {
        format!(
            "backup PostgreSQL dump '{}' is missing",
            manifest.postgres_dump_key
        )
    })?;
    if downloaded_bytes != manifest.postgres_dump_bytes {
        return Err(format!(
            "checksum size mismatch for '{}': expected {} bytes, got {downloaded_bytes}",
            manifest.postgres_dump_key, manifest.postgres_dump_bytes
        ));
    }
    let (actual_dump_sha, actual_dump_bytes) = sha256_file_hex(&dump_path)?;
    if actual_dump_bytes != manifest.postgres_dump_bytes {
        return Err(format!(
            "checksum size mismatch for '{}': expected {} bytes, got {actual_dump_bytes}",
            manifest.postgres_dump_key, manifest.postgres_dump_bytes
        ));
    }
    if !actual_dump_sha.eq_ignore_ascii_case(&manifest.postgres_dump_sha256) {
        return Err(format!(
            "SHA-256 checksum mismatch for '{}': expected {}, got {actual_dump_sha}",
            manifest.postgres_dump_key, manifest.postgres_dump_sha256
        ));
    }

    let mut staged_s3 = None;
    if env.restore_s3_artifacts {
        let effective_max_object_bytes =
            env.max_object_bytes.min(backup_store.max_object_bytes()) as u64;
        for obj in &manifest.s3_objects {
            if obj.bytes > effective_max_object_bytes {
                return Err(format!(
                    "backup S3 object '{}' declares {} bytes, exceeding restore limit ({effective_max_object_bytes} bytes); raise AGISTACK_BACKUP_MAX_OBJECT_BYTES to restore",
                    obj.backup_key, obj.bytes
                ));
            }
        }
        if env.validate_only {
            run_cancellable(
                cancel,
                op,
                verify_backup_s3_objects(backup_store, &manifest.s3_objects),
            )
            .await?;
        } else {
            let staging_dir = scratch.path().join("s3-stage");
            staged_s3 = run_cancellable(
                cancel,
                op,
                super::s3_restore::stage_and_verify_backup_s3_objects(
                    backup_store,
                    &manifest.s3_objects,
                    &staging_dir,
                    super::s3_restore::DEFAULT_RESTORE_STAGING_BUDGET_BYTES,
                ),
            )
            .await?;
        }
    }

    if env.validate_only {
        let validated_s3_count = if env.restore_s3_artifacts {
            manifest.s3_objects.len() as u64
        } else {
            0
        };
        return Ok(TerminationSummary {
            operation: "restore-validate".to_string(),
            ok: true,
            backup_id: Some(manifest.backup_id.clone()),
            manifest_key: Some(env.manifest_key.clone()),
            postgres_dump_sha256: Some(manifest.postgres_dump_sha256.clone()),
            postgres_dump_bytes: Some(manifest.postgres_dump_bytes),
            s3_object_count: Some(validated_s3_count),
            s3_purged_count: Some(0),
            vault_key_fingerprint: manifest.vault_key_fingerprint.clone(),
            cluster_image: Some(manifest.agistack_image.clone()),
            validate_only: Some(true),
            message: Some("backup manifest and checksums validated".to_string()),
        });
    }

    // Phase 2: All integrity & safety checks passed -> atomically restore PostgreSQL from verified
    // scratch file, clean stale cluster plugin registry runtime state, then connect & restore S3.
    pg_runner
        .restore_cancellable(&pg_conn, &dump_path, scratch.path(), cancel)
        .await?;

    let cleanup_reason = format!("interrupted by AgiStackRestore {}", env.restore_name.trim());
    let plugin_cleanup = pg_runner
        .cleanup_plugin_registry_after_restore(
            &pg_conn,
            scratch.path(),
            &env.pg_project_id,
            &cleanup_reason,
            cancel,
        )
        .await?;
    if plugin_cleanup.installed {
        tracing::info!(
            project_id = %env.pg_project_id,
            cleared_replicas = plugin_cleanup.cleared_replicas,
            cleared_backup_pins = plugin_cleanup.cleared_backup_pins,
            failed_interrupted_tasks = plugin_cleanup.failed_interrupted_tasks,
            "completed post-restore plugin registry cleanup"
        );
    }

    let s3_outcome = if env.restore_s3_artifacts {
        let src_cfg = env.source_s3.as_ref().ok_or_else(|| {
            "source S3 configuration is required when restoreS3Artifacts is true".to_string()
        })?;
        let deferred_store;
        let src_store: &dyn ObjectTransferStore = match source_store {
            RestoreSourceStore::Preconnected(Some(store)) => store,
            RestoreSourceStore::Preconnected(None) => {
                return Err(
                    "source S3 transfer store is required when restoreS3Artifacts is true"
                        .to_string(),
                );
            }
            RestoreSourceStore::Deferred(connector) => {
                deferred_store = run_cancellable(cancel, op, async {
                    connector
                        .connect_with_limits(src_cfg, env.transfer_limits())
                        .await
                        .map_err(|err| format!("failed to connect to source S3 bucket: {err}"))
                })
                .await?;
                deferred_store.as_ref()
            }
        };
        run_cancellable(
            cancel,
            op,
            super::s3_restore::restore_s3_objects_with_staged(
                src_store,
                backup_store,
                &S3RestoreParams {
                    source_bucket: &src_cfg.bucket,
                    source_prefix: src_cfg.key_prefix.as_deref(),
                    backup_bucket: &env.backup_s3.bucket,
                    backup_prefix: env.backup_s3.key_prefix.as_deref(),
                    manifest_key: &env.manifest_key,
                    manifest: &manifest,
                    purge_before_restore: env.purge_s3_prefix_before_restore,
                },
                staged_s3.as_ref(),
            ),
        )
        .await?
    } else {
        S3RestoreOutcome {
            restored_count: 0,
            purged_count: 0,
        }
    };

    Ok(TerminationSummary {
        operation: "restore".to_string(),
        ok: true,
        backup_id: Some(manifest.backup_id.clone()),
        manifest_key: Some(env.manifest_key.clone()),
        postgres_dump_sha256: Some(manifest.postgres_dump_sha256.clone()),
        postgres_dump_bytes: Some(manifest.postgres_dump_bytes),
        s3_object_count: Some(s3_outcome.restored_count),
        s3_purged_count: Some(s3_outcome.purged_count),
        vault_key_fingerprint: manifest.vault_key_fingerprint.clone(),
        cluster_image: Some(manifest.agistack_image.clone()),
        validate_only: Some(false),
        message: Some("restore completed".to_string()),
    })
}

/// Execute restore/validate workflow against injected PostgreSQL and S3 adapters (used by tests).
pub async fn run_restore_with_deps(
    env: &RestoreExecEnv,
    pg_runner: &dyn PgToolRunner,
    source_store: Option<&dyn ObjectTransferStore>,
    backup_store: &dyn ObjectTransferStore,
) -> Result<TerminationSummary, String> {
    run_restore_with_deps_cancellable(
        env,
        pg_runner,
        source_store,
        backup_store,
        CancellationToken::new(),
    )
    .await
}

/// Execute restore/validate workflow with cooperative cancellation against injected adapters.
pub async fn run_restore_with_deps_cancellable(
    env: &RestoreExecEnv,
    pg_runner: &dyn PgToolRunner,
    source_store: Option<&dyn ObjectTransferStore>,
    backup_store: &dyn ObjectTransferStore,
    cancel: CancellationToken,
) -> Result<TerminationSummary, String> {
    let secrets = env.secret_values();
    let op = if env.validate_only {
        "restore-validate"
    } else {
        "restore"
    };
    match run_restore_inner(
        env,
        pg_runner,
        RestoreSourceStore::Preconnected(source_store),
        backup_store,
        &cancel,
    )
    .await
    {
        Ok(summary) => {
            record_termination_summary(&env.termination_log_path, &summary)?;
            Ok(summary)
        }
        Err(err) => {
            let redacted = redact_with_strings(&err, &secrets);
            record_failure_summary(
                &env.termination_log_path,
                op,
                None,
                Some(env.manifest_key.clone()),
                Some(env.validate_only),
                &redacted,
            );
            Err(redacted)
        }
    }
}
