//! Reconciler state machine for `AgiStackBackup`.
//!
//! Manages the `backup.agistack.io/s3-cleanup` finalizer, validates recursive self-backup safety,
//! orchestrates `agistack-operator backup-exec` Jobs, captures `TerminationSummary` metadata into
//! status, and cleans up remote S3 backup prefixes on deletion when `deleteRemoteOnDelete=true`.

use std::time::Duration;

use agistack_storage_s3::is_no_such_bucket_message;
use chrono::{DateTime, Utc};
use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::{ObjectReference, Pod};
use kube::{Resource, ResourceExt};

use crate::backup_exec::{
    backup_root_prefix, validate_backup_s3_prefixes, validate_remote_cleanup_prefix,
};
use crate::builders::{build_backup_job, build_cleanup_job};
use crate::crd::{
    upsert_condition, AgiStackBackup, AgiStackBackupStatus, BackupPhase, S3BackupDestination,
    BACKUP_CLEANUP_FINALIZER,
};

use super::{
    condition_at, is_job_failed, is_job_succeeded, job_failure_reason, make_k8s_name,
    parse_termination_summary, resolve_tools_image, ControllerConfig, ControllerError, K8sApiPort,
    K8sEventSpec, ReconcileDecision,
};

use crate::metrics::{ControllerKind, OperatorMetrics};

const REQUEUE_POLL: Duration = Duration::from_secs(5);
const CONDITION_COMPLETED: &str = "Completed";

/// Escape-hatch annotation on `AgiStackBackup` allowing an operator to skip remote S3 cleanup
/// and release the `backup.agistack.io/s3-cleanup` finalizer immediately.
pub const FORCE_FINALIZE_ANNOTATION: &str = "agistack.io/force-finalize";

struct BackupCtx<'a> {
    api: &'a dyn K8sApiPort,
    metrics: Option<&'a OperatorMetrics>,
    ns: String,
    name: String,
    gen: Option<i64>,
    obj_ref: ObjectReference,
    now: DateTime<Utc>,
}

fn backup_dedup_key(backup: &AgiStackBackup, ns: &str, name: &str) -> String {
    backup
        .metadata
        .uid
        .clone()
        .filter(|u| !u.trim().is_empty())
        .unwrap_or_else(|| format!("{ns}/{name}"))
}

fn parse_completed_unix_secs(raw: Option<&str>) -> Option<i64> {
    raw.and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp())
}

/// A legacy backup with an explicit destination and an unchanged spec can
/// still be located. An inherited destination cannot be reconstructed from
/// today's cluster defaults, even if the manifest prefix matches.
pub(super) fn recorded_destination(backup: &AgiStackBackup) -> Option<&S3BackupDestination> {
    backup
        .status
        .as_ref()
        .and_then(|s| s.resolved_destination.as_ref())
        .or_else(|| {
            if backup.metadata.generation == Some(1) {
                backup.spec.destination.as_ref()
            } else {
                None
            }
        })
}

/// Reconcile an `AgiStackBackup` CR.
pub async fn reconcile_backup(
    backup: &AgiStackBackup,
    api: &dyn K8sApiPort,
    config: &ControllerConfig,
    clock: &(dyn Fn() -> DateTime<Utc> + Sync),
) -> Result<ReconcileDecision, ControllerError> {
    let ctx = BackupCtx {
        api,
        metrics: config.metrics.as_deref(),
        ns: backup.namespace().unwrap_or_else(|| "default".to_string()),
        name: backup.name_any(),
        gen: backup.metadata.generation,
        obj_ref: backup.object_ref(&()),
        now: clock(),
    };

    // 1. Handle deletion / finalizer cleanup path.
    if backup.metadata.deletion_timestamp.is_some() {
        return reconcile_backup_deletion(&ctx, backup, config).await;
    }

    let existing_status = backup.status.clone().unwrap_or_default();
    if matches!(
        existing_status.phase,
        BackupPhase::Succeeded | BackupPhase::Failed
    ) {
        if let Some(m) = ctx.metrics {
            let dedup_key = backup_dedup_key(backup, &ctx.ns, &ctx.name);
            let succeeded = existing_status.phase == BackupPhase::Succeeded;
            m.hydrate_backup_terminal(
                &ctx.ns,
                backup.spec.cluster_ref.trim(),
                &dedup_key,
                succeeded,
                parse_completed_unix_secs(existing_status.completed_at.as_deref()),
                existing_status.postgres_dump_bytes,
            );
        }
        return Ok(ReconcileDecision::AwaitChange);
    }

    // 2. Validate backup spec before attaching finalizers so invalid CRs are never wedged.
    if let Err(err) = backup.spec.validate() {
        return fail_backup(&ctx, backup, existing_status, "InvalidSpec", err).await;
    }

    // 3. Ensure s3-cleanup finalizer is attached before creating Jobs.
    let mut current_backup = ensure_cleanup_finalizer(&ctx, backup).await?;
    let mut status = current_backup.status.clone().unwrap_or_default();

    // 4. Resolve cluster + destination and check recursive S3 guard.
    let Some(cluster) = ctx
        .api
        .get_cluster(&ctx.ns, current_backup.spec.cluster_ref.trim())
        .await?
    else {
        return fail_backup(
            &ctx,
            &current_backup,
            status,
            "ClusterNotFound",
            format!(
                "Referenced AgiStackCluster '{}' not found in namespace '{}'",
                current_backup.spec.cluster_ref, ctx.ns
            ),
        )
        .await;
    };

    let job_name = status
        .job_name
        .clone()
        .unwrap_or_else(|| make_k8s_name(&format!("backup-{}", ctx.name), &ctx.name));
    let existing_job = ctx.api.get_job(&ctx.ns, &job_name).await?;
    let new_backup = status.phase == BackupPhase::Pending
        && status.job_name.is_none()
        && existing_job.is_none()
        && status.manifest_key.is_none();
    let dest = recorded_destination(&current_backup).or_else(|| {
        if !new_backup {
            return None;
        }
        current_backup
            .spec
            .destination
            .as_ref()
            .or_else(|| cluster.spec.backup.as_ref().map(|b| &b.destination))
    });
    let Some(dest) = dest.cloned() else {
        return fail_backup(
            &ctx,
            &current_backup,
            status,
            "BackupDestinationMissing",
            if new_backup {
                "No backup S3 destination configured on AgiStackBackup or AgiStackCluster"
            } else {
                "Unknown backup destination. Verify the original bucket and prefix before using spec.externalSource to restore."
            }.to_string(),
        )
        .await;
    };

    if let Err(err) = dest.validate("backup destination") {
        return fail_backup(&ctx, &current_backup, status, "BackupValidationFailed", err).await;
    }

    if let Err(err) = validate_backup_s3_prefixes(
        &cluster.spec.storage.s3.bucket,
        cluster.spec.storage.s3.key_prefix.as_deref(),
        &dest.bucket,
        dest.prefix.as_deref(),
        current_backup.spec.include_s3_artifacts,
    ) {
        return fail_backup(&ctx, &current_backup, status, "BackupValidationFailed", err).await;
    }

    let tools_image = resolve_tools_image(
        current_backup.spec.tools_image.as_deref(),
        cluster
            .spec
            .backup
            .as_ref()
            .and_then(|b| b.tools_image.as_deref()),
        config,
    );

    // Store the target before any Job is created. Verify it survived the
    // status round trip: an outdated CRD can prune an unrecognized field.
    if status.resolved_destination.is_none() {
        status.resolved_destination = Some(dest.clone());
        current_backup = api
            .update_backup_status(&current_backup, status.clone())
            .await?;
        if current_backup
            .status
            .as_ref()
            .and_then(|s| s.resolved_destination.as_ref())
            != Some(&dest)
        {
            let message = "Update the AgiStackBackup CRD to persist status.resolvedDestination. No new backup Job was started.";
            api.emit_event(
                &ctx.obj_ref,
                K8sEventSpec::warning(
                    "BackupDestinationNotRecorded",
                    "RecordBackupDestination",
                    message,
                ),
            )
            .await?;
            return Err(ControllerError::Validation(message.into()));
        }
        if current_backup.metadata.deletion_timestamp.is_some() {
            return reconcile_backup_deletion(&ctx, &current_backup, config).await;
        }
    }

    // 5. Observe existing Job or launch a new backup Job.
    if let Some(job) = existing_job {
        if is_job_succeeded(&job) {
            return handle_backup_job_succeeded(&ctx, &current_backup, &dest, &job_name, status)
                .await;
        }
        if is_job_failed(&job) {
            let raw_term = ctx
                .api
                .get_job_termination_message(&ctx.ns, &job_name)
                .await?;
            let msg = parse_termination_summary(raw_term.as_deref())
                .and_then(|s| s.message)
                .or_else(|| job_failure_reason(&job))
                .unwrap_or_else(|| format!("Backup job '{job_name}' failed"));
            return fail_backup(&ctx, &current_backup, status, "BackupFailed", msg).await;
        }

        if status.phase != BackupPhase::Running || status.job_name.is_none() {
            status.phase = BackupPhase::Running;
            status.job_name = Some(job_name);
            status
                .started_at
                .get_or_insert_with(|| ctx.now.to_rfc3339());
            ctx.api
                .update_backup_status(&current_backup, status)
                .await?;
        }
        return Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL));
    }

    let cluster_image = cluster
        .status
        .as_ref()
        .and_then(|s| s.current_image.clone())
        .unwrap_or_else(|| cluster.spec.image.resolved_image());
    let job = build_backup_job(&cluster, &current_backup, &dest, &tools_image, &job_name);
    ctx.api.create_job(&ctx.ns, &job).await?;

    status.phase = BackupPhase::Running;
    status.job_name = Some(job_name.clone());
    status.cluster_image = Some(cluster_image);
    status
        .started_at
        .get_or_insert_with(|| ctx.now.to_rfc3339());
    status.message = Some(format!("Backup job '{job_name}' running"));
    upsert_condition(
        &mut status.conditions,
        condition_at(
            CONDITION_COMPLETED,
            "False",
            "Running",
            format!("Backup job '{job_name}' is running"),
            ctx.gen,
            ctx.now,
        ),
    );
    ctx.api
        .emit_event(
            &ctx.obj_ref,
            K8sEventSpec::normal(
                "BackupJobCreated",
                "CreateBackupJob",
                format!("Created backup Job '{job_name}'"),
            ),
        )
        .await?;
    ctx.api
        .update_backup_status(&current_backup, status)
        .await?;
    Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL))
}

async fn ensure_cleanup_finalizer(
    ctx: &BackupCtx<'_>,
    backup: &AgiStackBackup,
) -> Result<AgiStackBackup, ControllerError> {
    let mut finalizers = backup.metadata.finalizers.clone().unwrap_or_default();
    if finalizers.iter().any(|f| f == BACKUP_CLEANUP_FINALIZER) {
        return Ok(backup.clone());
    }
    finalizers.push(BACKUP_CLEANUP_FINALIZER.to_string());
    ctx.api.patch_backup_finalizers(backup, finalizers).await
}

fn has_force_finalize_annotation(backup: &AgiStackBackup) -> bool {
    backup
        .metadata
        .annotations
        .as_ref()
        .and_then(|anns| anns.get(FORCE_FINALIZE_ANNOTATION))
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
}

fn is_job_terminal(job: &Job) -> bool {
    is_job_succeeded(job) || is_job_failed(job)
}

fn detect_missing_secret_config_error(pods: &[Pod]) -> Option<String> {
    for pod in pods {
        let Some(status) = pod.status.as_ref() else {
            continue;
        };
        let all_statuses = status
            .init_container_statuses
            .iter()
            .flatten()
            .chain(status.container_statuses.iter().flatten());
        for cs in all_statuses {
            let Some(waiting) = cs.state.as_ref().and_then(|st| st.waiting.as_ref()) else {
                continue;
            };
            if waiting.reason.as_deref() != Some("CreateContainerConfigError") {
                continue;
            }
            let msg = waiting.message.as_deref().unwrap_or("").trim();
            let lower = msg.to_ascii_lowercase();
            if lower.contains("secret") && lower.contains("not found") {
                return Some(msg.to_string());
            }
        }
    }
    None
}

fn detect_blocked_cleanup_pod_error(pods: &[Pod]) -> Option<String> {
    for pod in pods {
        let Some(status) = pod.status.as_ref() else {
            continue;
        };
        let all_statuses = status
            .init_container_statuses
            .iter()
            .flatten()
            .chain(status.container_statuses.iter().flatten());
        for cs in all_statuses {
            let Some(waiting) = cs.state.as_ref().and_then(|st| st.waiting.as_ref()) else {
                continue;
            };
            let reason = waiting.reason.as_deref().unwrap_or("");
            if matches!(
                reason,
                "ImagePullBackOff"
                    | "ErrImagePull"
                    | "CreateContainerConfigError"
                    | "InvalidImageName"
            ) {
                let msg = waiting.message.as_deref().unwrap_or("").trim();
                return Some(if msg.is_empty() {
                    reason.to_string()
                } else {
                    format!("{reason}: {msg}")
                });
            }
        }
    }
    None
}

async fn release_cleanup_finalizer(
    ctx: &BackupCtx<'_>,
    backup: &AgiStackBackup,
    finalizers: Vec<String>,
) -> Result<ReconcileDecision, ControllerError> {
    let remaining: Vec<String> = finalizers
        .into_iter()
        .filter(|f| f != BACKUP_CLEANUP_FINALIZER)
        .collect();
    ctx.api.patch_backup_finalizers(backup, remaining).await?;
    Ok(ReconcileDecision::AwaitChange)
}

async fn reconcile_backup_deletion(
    ctx: &BackupCtx<'_>,
    backup: &AgiStackBackup,
    config: &ControllerConfig,
) -> Result<ReconcileDecision, ControllerError> {
    let finalizers = backup.metadata.finalizers.clone().unwrap_or_default();
    if !finalizers.iter().any(|f| f == BACKUP_CLEANUP_FINALIZER) {
        return Ok(ReconcileDecision::AwaitChange);
    }

    if has_force_finalize_annotation(backup) {
        ctx.api
            .emit_event(
                &ctx.obj_ref,
                K8sEventSpec::warning(
                    "RemoteCleanupSkippedForceFinalize",
                    "CleanupRemoteBackup",
                    format!(
                        "Skipping remote S3 cleanup because annotation '{FORCE_FINALIZE_ANNOTATION}=true' is set"
                    ),
                ),
            )
            .await?;
        return release_cleanup_finalizer(ctx, backup, finalizers).await;
    }

    if !backup.spec.delete_remote_on_delete {
        return release_cleanup_finalizer(ctx, backup, finalizers).await;
    }

    let backup_job_name = backup
        .status
        .as_ref()
        .and_then(|s| s.job_name.clone())
        .unwrap_or_else(|| make_k8s_name(&format!("backup-{}", ctx.name), &ctx.name));
    let existing_backup_job = ctx.api.get_job(&ctx.ns, &backup_job_name).await?;
    if existing_backup_job
        .as_ref()
        .is_some_and(|job| !is_job_terminal(job))
    {
        return Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL));
    }

    let may_have_remote_objects = existing_backup_job.is_some()
        || backup
            .status
            .as_ref()
            .is_some_and(|s| s.job_name.is_some() || s.manifest_key.is_some());
    if !may_have_remote_objects {
        return release_cleanup_finalizer(ctx, backup, finalizers).await;
    }

    let Some(dest) = recorded_destination(backup) else {
        ctx.api
            .emit_event(
                &ctx.obj_ref,
                K8sEventSpec::warning(
                    "RemoteCleanupSkipped",
                    "CleanupRemoteBackup",
                    "Remote objects were kept. Verify the original bucket and prefix in the backup Job before manual cleanup.",
                ),
            )
            .await?;
        return release_cleanup_finalizer(ctx, backup, finalizers).await;
    };

    let prefix = match resolve_cleanup_prefix(dest, &ctx.name) {
        Ok(prefix) => prefix,
        Err(err) => {
            ctx.api
                .emit_event(
                    &ctx.obj_ref,
                    K8sEventSpec::warning(
                        "RemoteCleanupSkipped",
                        "CleanupRemoteBackup",
                        format!("Skipping remote S3 cleanup due to invalid prefix: {err}"),
                    ),
                )
                .await?;
            return release_cleanup_finalizer(ctx, backup, finalizers).await;
        }
    };

    let mut status = backup.status.clone().unwrap_or_default();
    let cleanup_job_name = status
        .cleanup_job_name
        .clone()
        .unwrap_or_else(|| make_k8s_name(&format!("cleanup-{}", ctx.name), &ctx.name));

    if let Some(cleanup_job) = ctx.api.get_job(&ctx.ns, &cleanup_job_name).await? {
        let mut active_backup = backup.clone();
        if status.cleanup_job_name.is_none() {
            status.cleanup_job_name = Some(cleanup_job_name.clone());
            active_backup = ctx.api.update_backup_status(backup, status).await?;
        }
        if is_job_succeeded(&cleanup_job) {
            let raw_term = ctx
                .api
                .get_job_termination_message(&ctx.ns, &cleanup_job_name)
                .await?;
            let summary_msg = parse_termination_summary(raw_term.as_deref())
                .and_then(|s| s.message)
                .unwrap_or_else(|| format!("Deleted remote S3 backup prefix '{prefix}'"));
            ctx.api
                .emit_event(
                    &ctx.obj_ref,
                    K8sEventSpec::normal(
                        "RemoteCleanupSucceeded",
                        "CleanupRemoteBackup",
                        summary_msg,
                    ),
                )
                .await?;
            return release_cleanup_finalizer(ctx, &active_backup, finalizers).await;
        }
        if is_job_failed(&cleanup_job) {
            let raw_term = ctx
                .api
                .get_job_termination_message(&ctx.ns, &cleanup_job_name)
                .await?;
            let err_msg = parse_termination_summary(raw_term.as_deref())
                .and_then(|s| s.message)
                .or(raw_term)
                .or_else(|| job_failure_reason(&cleanup_job))
                .unwrap_or_else(|| format!("Remote cleanup job '{cleanup_job_name}' failed"));
            if is_no_such_bucket_message(&err_msg) {
                ctx.api
                    .emit_event(
                        &ctx.obj_ref,
                        K8sEventSpec::normal(
                            "RemoteCleanupSucceeded",
                            "CleanupRemoteBackup",
                            format!(
                                "Backup bucket no longer exists while cleaning '{prefix}'; releasing finalizer"
                            ),
                        ),
                    )
                    .await?;
                return release_cleanup_finalizer(ctx, &active_backup, finalizers).await;
            }
            ctx.api
                .emit_event(
                    &ctx.obj_ref,
                    K8sEventSpec::warning(
                        "RemoteCleanupFailed",
                        "CleanupRemoteBackup",
                        format!(
                            "Remote S3 cleanup job '{cleanup_job_name}' failed; retaining finalizer (annotate {FORCE_FINALIZE_ANNOTATION}=true to force release): {err_msg}"
                        ),
                    ),
                )
                .await?;
            return Err(ControllerError::S3Cleanup(err_msg));
        }

        let pods = ctx.api.list_job_pods(&ctx.ns, &cleanup_job_name).await?;
        if let Some(missing_msg) = detect_missing_secret_config_error(&pods) {
            ctx.api
                .emit_event(
                    &ctx.obj_ref,
                    K8sEventSpec::warning(
                        "RemoteCleanupSkippedMissingSecret",
                        "CleanupRemoteBackup",
                        format!(
                            "Skipping remote S3 cleanup because credentials Secret is missing ({missing_msg}); releasing finalizer"
                        ),
                    ),
                )
                .await?;
            return release_cleanup_finalizer(ctx, &active_backup, finalizers).await;
        }
        if let Some(blocked_msg) = detect_blocked_cleanup_pod_error(&pods) {
            ctx.api
                .emit_event(
                    &ctx.obj_ref,
                    K8sEventSpec::warning(
                        "RemoteCleanupBlocked",
                        "CleanupRemoteBackup",
                        format!(
                            "Cleanup job '{cleanup_job_name}' pod is blocked ({blocked_msg}); fix the issue or annotate {FORCE_FINALIZE_ANNOTATION}=true to release finalizer"
                        ),
                    ),
                )
                .await?;
            return Ok(ReconcileDecision::RequeueAfter(Duration::from_secs(30)));
        }
        return Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL));
    }

    let cluster = ctx
        .api
        .get_cluster(&ctx.ns, backup.spec.cluster_ref.trim())
        .await?;
    let tools_image = resolve_tools_image(
        backup.spec.tools_image.as_deref(),
        cluster
            .as_ref()
            .and_then(|c| c.spec.backup.as_ref())
            .and_then(|b| b.tools_image.as_deref()),
        config,
    );
    let cleanup_job = build_cleanup_job(
        cluster.as_ref(),
        backup,
        dest,
        &prefix,
        &tools_image,
        &cleanup_job_name,
    );
    ctx.api.create_job(&ctx.ns, &cleanup_job).await?;
    status.cleanup_job_name = Some(cleanup_job_name.clone());
    ctx.api.update_backup_status(backup, status).await?;
    ctx.api
        .emit_event(
            &ctx.obj_ref,
            K8sEventSpec::normal(
                "CleanupJobCreated",
                "CleanupRemoteBackup",
                format!("Created remote S3 cleanup Job '{cleanup_job_name}' for prefix '{prefix}'"),
            ),
        )
        .await?;
    Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL))
}

fn resolve_cleanup_prefix(
    dest: &S3BackupDestination,
    backup_name: &str,
) -> Result<String, ControllerError> {
    // The runner owns exactly <recorded prefix>/<backup name>. A manifest
    // key can never expand or redirect deletion to a sibling backup.
    dest.validate("backup destination")
        .map_err(ControllerError::Validation)?;
    let root = backup_root_prefix(dest.prefix.as_deref(), backup_name)
        .map_err(ControllerError::Validation)?;
    validate_remote_cleanup_prefix(dest, &root).map_err(ControllerError::Validation)
}

async fn handle_backup_job_succeeded(
    ctx: &BackupCtx<'_>,
    backup: &AgiStackBackup,
    dest: &S3BackupDestination,
    job_name: &str,
    mut status: AgiStackBackupStatus,
) -> Result<ReconcileDecision, ControllerError> {
    let raw_term = ctx
        .api
        .get_job_termination_message(&ctx.ns, job_name)
        .await?;

    if let Some(summary) = parse_termination_summary(raw_term.as_deref()) {
        if !summary.ok {
            let msg = summary
                .message
                .unwrap_or_else(|| "Backup runner reported ok=false".to_string());
            return fail_backup(ctx, backup, status, "BackupFailed", msg).await;
        }
        status.manifest_key = summary.manifest_key;
        status.postgres_dump_sha256 = summary.postgres_dump_sha256;
        status.postgres_dump_bytes = summary.postgres_dump_bytes;
        status.s3_object_count = summary.s3_object_count;
        status.vault_key_fingerprint = summary.vault_key_fingerprint;
        if let Some(img) = summary.cluster_image {
            status.cluster_image = Some(img);
        }
        status.message = summary
            .message
            .or_else(|| Some("Backup completed".to_string()));
    } else {
        let root = backup_root_prefix(dest.prefix.as_deref(), &ctx.name)
            .map_err(ControllerError::Validation)?;
        status.manifest_key = Some(format!("{root}/manifest.json"));
        status.message = Some("Backup job succeeded (termination summary unavailable)".to_string());
        ctx.api
            .emit_event(
                &ctx.obj_ref,
                K8sEventSpec::warning(
                    "TerminationSummaryUnavailable",
                    "ParseTerminationLog",
                    "Backup job succeeded without a parseable TerminationSummary; inferred manifestKey",
                ),
            )
            .await?;
    }

    status.phase = BackupPhase::Succeeded;
    status.completed_at = Some(ctx.now.to_rfc3339());
    upsert_condition(
        &mut status.conditions,
        condition_at(
            CONDITION_COMPLETED,
            "True",
            "Succeeded",
            status.message.as_deref().unwrap_or("Backup succeeded"),
            ctx.gen,
            ctx.now,
        ),
    );
    ctx.api
        .emit_event(
            &ctx.obj_ref,
            K8sEventSpec::normal(
                "BackupSucceeded",
                "CompleteBackup",
                format!(
                    "Backup succeeded (manifest: {})",
                    status.manifest_key.as_deref().unwrap_or("unknown")
                ),
            ),
        )
        .await?;
    let dump_bytes = status.postgres_dump_bytes;
    ctx.api.update_backup_status(backup, status).await?;
    if let Some(m) = ctx.metrics {
        let dedup_key = backup_dedup_key(backup, &ctx.ns, &ctx.name);
        m.record_backup_terminal(
            &ctx.ns,
            backup.spec.cluster_ref.trim(),
            &dedup_key,
            true,
            Some(ctx.now.timestamp()),
            dump_bytes,
        );
    }
    Ok(ReconcileDecision::AwaitChange)
}

async fn fail_backup(
    ctx: &BackupCtx<'_>,
    backup: &AgiStackBackup,
    mut status: AgiStackBackupStatus,
    reason: &str,
    message: String,
) -> Result<ReconcileDecision, ControllerError> {
    status.phase = BackupPhase::Failed;
    status.completed_at = Some(ctx.now.to_rfc3339());
    status.message = Some(message.clone());
    upsert_condition(
        &mut status.conditions,
        condition_at(
            CONDITION_COMPLETED,
            "False",
            reason,
            &message,
            ctx.gen,
            ctx.now,
        ),
    );
    ctx.api
        .emit_event(
            &ctx.obj_ref,
            K8sEventSpec::warning(reason, "Backup", message),
        )
        .await?;
    ctx.api.update_backup_status(backup, status).await?;
    if let Some(m) = ctx.metrics {
        let dedup_key = backup_dedup_key(backup, &ctx.ns, &ctx.name);
        if m.record_backup_terminal(
            &ctx.ns,
            backup.spec.cluster_ref.trim(),
            &dedup_key,
            false,
            None,
            None,
        ) {
            m.record_error(ControllerKind::Backup);
        }
    }
    Ok(ReconcileDecision::AwaitChange)
}
