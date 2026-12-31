//! Reconciler state machine for `AgiStackRestore`.
//!
//! Enforces disjoint S3 purge validation before locking/quiescing (Review Focus #4), strict
//! mutual exclusion with active upgrades and active restores, preemption of dead/failed
//! maintenance locks, validation-before-quiesce, and delegates post-validation phases to
//! `restore_phases`.

use std::time::Duration;

use chrono::{DateTime, Utc};
use k8s_openapi::api::core::v1::ObjectReference;
use kube::{Resource, ResourceExt};

use crate::backup_exec::{
    ensure_key_under_prefix, object_parent_prefix, validate_disjoint_s3_prefixes,
};
use crate::builders::build_restore_job;
use crate::crd::{
    upsert_condition, AgiStackCluster, AgiStackRestore, AgiStackRestoreStatus, BackupPhase,
    RestorePhase, S3BackupDestination, UpgradePhase,
};

use super::restore_phases::{
    active_lock_blocker, reconcile_post_migrate, reconcile_quiescing, reconcile_restoring,
    reconcile_resuming, reconcile_verifying, stale_validation, start_restore_job,
    validation_matches,
};
use super::{
    condition_at, is_job_failed, is_job_succeeded, make_k8s_name, parse_termination_summary,
    resolve_tools_image, ControllerConfig, ControllerError, K8sApiPort, K8sEventSpec,
    ReconcileDecision,
};

use crate::metrics::{ControllerKind, OperatorMetrics};

pub(crate) const REQUEUE_FAST: Duration = Duration::from_secs(1);
pub(crate) const REQUEUE_POLL: Duration = Duration::from_secs(5);
pub(crate) const CONDITION_READY: &str = "Ready";
pub(crate) const CONDITION_VERIFYING: &str = "Verifying";

pub(crate) fn restore_dedup_key(restore: &AgiStackRestore, ns: &str, name: &str) -> String {
    restore
        .metadata
        .uid
        .clone()
        .filter(|u| !u.trim().is_empty())
        .unwrap_or_else(|| format!("{ns}/{name}"))
}

pub(crate) struct ResolvedRestoreSource {
    pub(crate) destination: S3BackupDestination,
    pub(crate) manifest_key: String,
    pub(crate) tools_image: String,
}

enum SourceResolution {
    Ready(Box<ResolvedRestoreSource>),
    Waiting(String),
    Failed {
        reason: &'static str,
        message: String,
    },
}

pub(crate) struct RestoreCtx<'a> {
    pub(crate) restore: &'a AgiStackRestore,
    pub(crate) cluster: &'a AgiStackCluster,
    pub(crate) source: Option<&'a ResolvedRestoreSource>,
    pub(crate) api: &'a dyn K8sApiPort,
    pub(crate) metrics: Option<&'a OperatorMetrics>,
    pub(crate) ns: String,
    pub(crate) name: String,
    pub(crate) gen: Option<i64>,
    pub(crate) obj_ref: ObjectReference,
    pub(crate) now: DateTime<Utc>,
}

impl<'a> RestoreCtx<'a> {
    pub(crate) fn require_source(&self) -> Result<&'a ResolvedRestoreSource, ControllerError> {
        self.source.ok_or_else(|| {
            ControllerError::Validation(
                "restore source destination and manifestKey are required in this phase".into(),
            )
        })
    }
}

/// Reconcile an `AgiStackRestore` CR.
pub async fn reconcile_restore(
    restore: &AgiStackRestore,
    api: &dyn K8sApiPort,
    config: &ControllerConfig,
    clock: &(dyn Fn() -> DateTime<Utc> + Sync),
) -> Result<ReconcileDecision, ControllerError> {
    // Deleting a Failed restore MUST NOT auto-unquiesce the cluster (Review Focus #2).
    if restore.metadata.deletion_timestamp.is_some() {
        return Ok(ReconcileDecision::AwaitChange);
    }

    let now = clock();
    let ns = restore.namespace().unwrap_or_else(|| "default".to_string());
    let name = restore.name_any();
    let gen = restore.metadata.generation;
    let obj_ref = restore.object_ref(&());
    let mut status = restore.status.clone().unwrap_or_default();
    let metrics = config.metrics.as_deref();

    if matches!(status.phase, RestorePhase::Succeeded | RestorePhase::Failed) {
        if let Some(m) = metrics {
            let dedup_key = restore_dedup_key(restore, &ns, &name);
            m.hydrate_restore_terminal(
                &ns,
                restore.spec.cluster_ref.trim(),
                &dedup_key,
                status.phase == RestorePhase::Succeeded,
            );
        }
        return Ok(ReconcileDecision::AwaitChange);
    }

    // 1. Self-contained validation BEFORE reading/touching cluster locks.
    if let Err(err) = restore.spec.validate() {
        let detail = if err.starts_with("spec.externalSource.") {
            "Check spec.externalSource.destination and ensure manifestKey is under its prefix."
                .into()
        } else {
            err
        };
        return fail_restore_early(
            restore,
            status,
            "RestoreValidationFailed",
            detail,
            api,
            metrics,
            now,
        )
        .await;
    }

    let Some(cluster) = api
        .get_cluster(&ns, restore.spec.cluster_ref.trim())
        .await?
    else {
        return fail_restore_early(
            restore,
            status,
            "ClusterNotFound",
            "Cluster unavailable. Check spec.clusterRef in this namespace.".into(),
            api,
            metrics,
            now,
        )
        .await;
    };

    // Once a write Job has been submitted, losing it does not authorize another
    // attempt. Do not resolve a replacement backup or rewind to Pending.
    let needs_source = matches!(
        status.phase,
        RestorePhase::Pending | RestorePhase::Validating | RestorePhase::QuiescingCluster
    );
    let resolved_source = if needs_source {
        match resolve_and_validate_source(restore, &cluster, &ns, config, api).await? {
            SourceResolution::Ready(src) => Some(*src),
            SourceResolution::Waiting(msg) => {
                status.phase = RestorePhase::Pending;
                status.message = Some(format!("No restore writes requested. {msg}"));
                upsert_condition(
                    &mut status.conditions,
                    condition_at(
                        CONDITION_READY,
                        "False",
                        "WaitingForBackupCompletion",
                        &msg,
                        gen,
                        now,
                    ),
                );
                api.update_restore_status(restore, status).await?;
                return Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL));
            }
            SourceResolution::Failed { reason, message } => {
                return fail_restore_early(restore, status, reason, message, api, metrics, now)
                    .await;
            }
        }
    } else {
        None
    };

    let ctx = RestoreCtx {
        restore,
        cluster: &cluster,
        source: resolved_source.as_ref(),
        api,
        metrics,
        ns,
        name,
        gen,
        obj_ref,
        now,
    };

    // A backupRef may have been deleted and recreated between reconciliations.
    // Once a restore Job exists, completion no longer depends on the source CR.
    if status.phase == RestorePhase::QuiescingCluster {
        let validation = match status.validation_job_name.as_deref() {
            Some(name) => ctx.api.get_job(&ctx.ns, name).await?,
            None => None,
        };
        if !validation
            .as_ref()
            .is_some_and(|job| is_job_succeeded(job) && validation_matches(&ctx, job))
        {
            return stale_validation(&ctx, status).await;
        }
    }

    // 3. Drive the 8-phase restore state machine.
    match status.phase {
        RestorePhase::Pending => reconcile_pending(&ctx, status).await,
        RestorePhase::Validating => reconcile_validating(&ctx, status).await,
        RestorePhase::QuiescingCluster => reconcile_quiescing(&ctx, status).await,
        RestorePhase::Restoring => reconcile_restoring(&ctx, status).await,
        RestorePhase::PostRestoreMigrate => reconcile_post_migrate(&ctx, status).await,
        RestorePhase::ResumingCluster => reconcile_resuming(&ctx, status).await,
        RestorePhase::Verifying => reconcile_verifying(&ctx, status).await,
        RestorePhase::Succeeded | RestorePhase::Failed => Ok(ReconcileDecision::AwaitChange),
    }
}

async fn resolve_and_validate_source(
    restore: &AgiStackRestore,
    cluster: &AgiStackCluster,
    ns: &str,
    config: &ControllerConfig,
    api: &dyn K8sApiPort,
) -> Result<SourceResolution, ControllerError> {
    let (destination, manifest_key) = if let Some(ref ext) = restore.spec.external_source {
        (ext.destination.clone(), ext.manifest_key.clone())
    } else if let Some(ref backup_name) = restore.spec.backup_ref {
        let Some(backup) = api.get_backup(ns, backup_name.trim()).await? else {
            return Ok(SourceResolution::Failed {
                reason: "BackupNotFound",
                message: "Backup unavailable. Check spec.backupRef in this namespace.".into(),
            });
        };
        let phase = backup
            .status
            .as_ref()
            .map(|s| s.phase)
            .unwrap_or(BackupPhase::Pending);
        match phase {
            BackupPhase::Pending | BackupPhase::Running => {
                return Ok(SourceResolution::Waiting(format!(
                    "Waiting for AgiStackBackup '{backup_name}' to complete"
                )));
            }
            BackupPhase::Failed => {
                return Ok(SourceResolution::Failed {
                    reason: "BackupFailed",
                    message: format!(
                        "Referenced AgiStackBackup '{backup_name}' is in Failed phase"
                    ),
                });
            }
            BackupPhase::Succeeded => {}
        }
        let Some(dest) = super::backup::recorded_destination(&backup).cloned() else {
            return Ok(SourceResolution::Failed {
                reason: "BackupDestinationMissing",
                message: format!(
                    "AgiStackBackup '{backup_name}' has no recorded destination. Verify the original bucket and prefix in the backup Job, then use spec.externalSource with the original manifestKey."
                ),
            });
        };
        let Some(mk) = backup
            .status
            .as_ref()
            .and_then(|s| s.manifest_key.clone())
            .filter(|s| !s.trim().is_empty())
        else {
            return Ok(SourceResolution::Failed {
                reason: "BackupManifestMissing",
                message: format!(
                    "AgiStackBackup '{backup_name}' succeeded without recording status.manifestKey"
                ),
            });
        };
        (dest, mk)
    } else {
        return Ok(SourceResolution::Failed {
            reason: "RestoreValidationFailed",
            message: "Restore must specify backupRef or externalSource".to_string(),
        });
    };

    // Review Focus #4: validate disjoint S3 prefixes BEFORE locking or quiescing cluster!
    if restore
        .spec
        .validate_with_cluster(&cluster.spec, Some(&destination))
        .is_err()
    {
        return Ok(SourceResolution::Failed {
            reason: "RestoreValidationFailed",
            message: "Purge blocked. Verify a nonempty storage.s3.keyPrefix separate from the backup prefix.".into(),
        });
    }
    if ensure_key_under_prefix(&manifest_key, destination.prefix.as_deref(), "manifestKey").is_err()
    {
        return Ok(SourceResolution::Failed {
            reason: "RestoreValidationFailed",
            message: "Check that manifestKey resides under the recorded backup prefix.".into(),
        });
    }
    if restore.spec.purge_s3_prefix_before_restore
        && validate_disjoint_s3_prefixes(
            &cluster.spec.storage.s3.bucket,
            cluster.spec.storage.s3.key_prefix.as_deref(),
            &destination.bucket,
            object_parent_prefix(&manifest_key),
            true,
        )
        .is_err()
    {
        return Ok(SourceResolution::Failed {
                reason: "RestoreValidationFailed",
                message: "Purge blocked. Verify that storage.s3.keyPrefix does not overlap the manifest location.".into(),
            });
    }

    let tools_image = resolve_tools_image(
        restore.spec.tools_image.as_deref(),
        cluster
            .spec
            .backup
            .as_ref()
            .and_then(|b| b.tools_image.as_deref()),
        config,
    );

    Ok(SourceResolution::Ready(Box::new(ResolvedRestoreSource {
        destination,
        manifest_key,
        tools_image,
    })))
}

async fn reconcile_pending(
    ctx: &RestoreCtx<'_>,
    mut status: AgiStackRestoreStatus,
) -> Result<ReconcileDecision, ControllerError> {
    let source = ctx.require_source()?;
    let cluster_status = ctx.cluster.status.clone().unwrap_or_default();

    // Mutual exclusion: wait while cluster upgrade is active.
    if cluster_status.upgrade_phase != UpgradePhase::Idle {
        let msg = format!(
            "Waiting for active cluster upgrade ({:?}) to complete before restore",
            cluster_status.upgrade_phase
        );
        status.phase = RestorePhase::Pending;
        status.message = Some(format!("No restore writes requested. {msg}"));
        upsert_condition(
            &mut status.conditions,
            condition_at(
                CONDITION_READY,
                "False",
                "WaitingForUpgradeCompletion",
                &msg,
                ctx.gen,
                ctx.now,
            ),
        );
        ctx.api
            .emit_event(
                &ctx.obj_ref,
                K8sEventSpec::normal("WaitingForUpgradeCompletion", "QueueRestore", msg),
            )
            .await?;
        ctx.api.update_restore_status(ctx.restore, status).await?;
        return Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL));
    }

    // Mutual exclusion against both suspended (`maintenance_owner`) and non-suspended
    // (`active_restore_owner`) active restores, with preemption of dead/Failed owners.
    if let Some(active_other) = active_lock_blocker(ctx, &cluster_status).await? {
        let msg =
            format!("Waiting for active AgiStackRestore '{active_other}' holding restore lock");
        status.phase = RestorePhase::Pending;
        status.message = Some(format!("No restore writes requested. {msg}"));
        upsert_condition(
            &mut status.conditions,
            condition_at(
                CONDITION_READY,
                "False",
                "WaitingForActiveRestore",
                &msg,
                ctx.gen,
                ctx.now,
            ),
        );
        ctx.api.update_restore_status(ctx.restore, status).await?;
        return Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL));
    }

    if let Some(existing_owner) = cluster_status
        .maintenance_owner
        .clone()
        .filter(|o| o != &ctx.name)
    {
        // Preempt dead/deleted/Failed maintenance owner immediately so cluster stays quiesced
        // under this restore CR's ownership while validating.
        let mut next_cluster_status = cluster_status;
        next_cluster_status.maintenance_owner = Some(ctx.name.clone());
        if next_cluster_status.active_restore_owner.as_deref() != Some(ctx.name.as_str()) {
            next_cluster_status.active_restore_owner = None;
        }
        ctx.api
            .update_cluster_status(ctx.cluster, next_cluster_status.clone())
            .await?;
        if let Some(m) = ctx.metrics {
            m.observe_cluster_status(&ctx.ns, &ctx.cluster.name_any(), &next_cluster_status);
        }
        ctx.api
            .emit_event(
                &ctx.obj_ref,
                K8sEventSpec::normal(
                    "MaintenanceLockPreempted",
                    "PreemptLock",
                    format!(
                        "Preempted inactive maintenance lock from '{existing_owner}' for restore '{}'",
                        ctx.name
                    ),
                ),
            )
            .await?;
    } else if let Some(existing_owner) = cluster_status
        .active_restore_owner
        .clone()
        .filter(|o| o != &ctx.name)
    {
        // Preempt dead/deleted/Failed non-suspended restore lock so upgrades remain blocked
        // while the replacement restore validates.
        let mut next_cluster_status = cluster_status;
        next_cluster_status.active_restore_owner = Some(ctx.name.clone());
        ctx.api
            .update_cluster_status(ctx.cluster, next_cluster_status.clone())
            .await?;
        if let Some(m) = ctx.metrics {
            m.observe_cluster_status(&ctx.ns, &ctx.cluster.name_any(), &next_cluster_status);
        }
        ctx.api
            .emit_event(
                &ctx.obj_ref,
                K8sEventSpec::normal(
                    "RestoreLockPreempted",
                    "PreemptLock",
                    format!(
                        "Preempted inactive activeRestoreOwner lock from '{existing_owner}' for restore '{}'",
                        ctx.name
                    ),
                ),
            )
            .await?;
    }

    // Notice: if no prior lock was held (healthy cluster), we DO NOT acquire
    // maintenance_owner or active_restore_owner yet so validation failures never wedge a healthy cluster!
    let val_job_name = status.validation_job_name.clone().unwrap_or_else(|| {
        make_k8s_name(
            &format!("{}-validate", ctx.name),
            &format!("validate:{}:{:?}", ctx.name, ctx.gen),
        )
    });
    if ctx.api.get_job(&ctx.ns, &val_job_name).await?.is_none() {
        let job = build_restore_job(
            ctx.cluster,
            ctx.restore,
            &source.destination,
            &source.manifest_key,
            &source.tools_image,
            true,
            &val_job_name,
        );
        ctx.api.create_job(&ctx.ns, &job).await?;
    }

    status.phase = RestorePhase::Validating;
    status.validation_job_name = Some(val_job_name.clone());
    status
        .started_at
        .get_or_insert_with(|| ctx.now.to_rfc3339());
    status.message = Some("Checking backup only. No restore writes requested. Wait for validation before taking action.".into());
    upsert_condition(
        &mut status.conditions,
        condition_at(
            CONDITION_READY,
            "False",
            "Validating",
            format!("Validation job '{val_job_name}' running"),
            ctx.gen,
            ctx.now,
        ),
    );
    ctx.api
        .emit_event(
            &ctx.obj_ref,
            K8sEventSpec::normal(
                "ValidationJobCreated",
                "ValidateBackup",
                format!("Created restore validation Job '{val_job_name}'"),
            ),
        )
        .await?;
    ctx.api.update_restore_status(ctx.restore, status).await?;
    Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL))
}

async fn reconcile_validating(
    ctx: &RestoreCtx<'_>,
    mut status: AgiStackRestoreStatus,
) -> Result<ReconcileDecision, ControllerError> {
    let source = ctx.require_source()?;
    let val_job_name = status.validation_job_name.clone().unwrap_or_else(|| {
        make_k8s_name(
            &format!("{}-validate", ctx.name),
            &format!("validate:{}:{:?}", ctx.name, ctx.gen),
        )
    });

    let Some(job) = ctx.api.get_job(&ctx.ns, &val_job_name).await? else {
        let job = build_restore_job(
            ctx.cluster,
            ctx.restore,
            &source.destination,
            &source.manifest_key,
            &source.tools_image,
            true,
            &val_job_name,
        );
        ctx.api.create_job(&ctx.ns, &job).await?;
        status.validation_job_name = Some(val_job_name);
        ctx.api.update_restore_status(ctx.restore, status).await?;
        return Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL));
    };

    if is_job_failed(&job) {
        let raw_term = ctx
            .api
            .get_job_termination_message(&ctx.ns, &val_job_name)
            .await?;
        let summary = parse_termination_summary(raw_term.as_deref());
        return fail_restore(
            ctx,
            status,
            "RestoreValidationFailed",
            validation_issue(summary.as_ref().and_then(|s| s.message.as_deref())),
        )
        .await;
    }

    if !is_job_succeeded(&job) {
        return Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL));
    }

    let raw_term = ctx
        .api
        .get_job_termination_message(&ctx.ns, &val_job_name)
        .await?;
    if let Some(summary) = parse_termination_summary(raw_term.as_deref()) {
        if !summary.ok {
            let msg = validation_issue(summary.message.as_deref());
            return fail_restore(ctx, status, "RestoreValidationFailed", msg).await;
        }
    }

    if !validation_matches(ctx, &job) {
        return stale_validation(ctx, status).await;
    }

    // Enforce mutual exclusion against active upgrades and active restores BEFORE either
    // quiescing or launching a non-suspended restore Job, and emit ValidationSucceeded once.
    let mut cluster_status = ctx.cluster.status.clone().unwrap_or_default();
    if cluster_status.upgrade_phase != UpgradePhase::Idle {
        let msg = "Validation succeeded; waiting for cluster upgrade to finish".to_string();
        status.message = Some(msg.clone());
        upsert_condition(
            &mut status.conditions,
            condition_at(
                CONDITION_READY,
                "False",
                "WaitingForUpgradeCompletion",
                &msg,
                ctx.gen,
                ctx.now,
            ),
        );
        ctx.api.update_restore_status(ctx.restore, status).await?;
        return Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL));
    }

    if let Some(other) = active_lock_blocker(ctx, &cluster_status).await? {
        let msg = format!("Waiting for active restore '{other}' to release lock");
        status.message = Some(msg.clone());
        upsert_condition(
            &mut status.conditions,
            condition_at(
                CONDITION_READY,
                "False",
                "WaitingForActiveRestore",
                &msg,
                ctx.gen,
                ctx.now,
            ),
        );
        ctx.api.update_restore_status(ctx.restore, status).await?;
        return Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL));
    }

    ctx.api
        .emit_event(
            &ctx.obj_ref,
            K8sEventSpec::normal(
                "ValidationSucceeded",
                "ValidateBackup",
                format!("Validation job '{val_job_name}' succeeded"),
            ),
        )
        .await?;

    if !ctx.restore.spec.suspend_cluster_during_restore {
        if cluster_status.maintenance_owner.as_deref() != Some(ctx.name.as_str())
            && cluster_status.active_restore_owner.as_deref() != Some(ctx.name.as_str())
        {
            cluster_status.active_restore_owner = Some(ctx.name.clone());
            ctx.api
                .update_cluster_status(ctx.cluster, cluster_status.clone())
                .await?;
            if let Some(m) = ctx.metrics {
                m.observe_cluster_status(&ctx.ns, &ctx.cluster.name_any(), &cluster_status);
            }
            ctx.api
                .emit_event(
                    &ctx.obj_ref,
                    K8sEventSpec::normal(
                        "RestoreLockAcquired",
                        "AcquireRestoreLock",
                        format!(
                            "Acquired activeRestoreOwner lock on cluster '{}' for non-suspended restore '{}'",
                            ctx.cluster.name_any(),
                            ctx.name
                        ),
                    ),
                )
                .await?;
        }
        return start_restore_job(ctx, status).await;
    }

    if cluster_status.maintenance_owner.as_deref() != Some(ctx.name.as_str())
        || cluster_status.active_restore_owner.is_some()
    {
        cluster_status.maintenance_owner = Some(ctx.name.clone());
        cluster_status.active_restore_owner = None;
        ctx.api
            .update_cluster_status(ctx.cluster, cluster_status.clone())
            .await?;
        if let Some(m) = ctx.metrics {
            m.observe_cluster_status(&ctx.ns, &ctx.cluster.name_any(), &cluster_status);
        }
    }

    status.phase = RestorePhase::QuiescingCluster;
    status.message = Some("Stop requested. No restore writes requested. Waiting for autoscaling to stop and all replicas to drain.".into());
    upsert_condition(
        &mut status.conditions,
        condition_at(
            CONDITION_READY,
            "False",
            "QuiescingCluster",
            "Waiting for cluster HPA deletion and Deployment scale-down to 0",
            ctx.gen,
            ctx.now,
        ),
    );
    ctx.api
        .emit_event(
            &ctx.obj_ref,
            K8sEventSpec::normal(
                "ClusterQuiesceRequested",
                "QuiesceCluster",
                format!(
                    "Acquired maintenance lock on cluster '{}' for restore '{}'",
                    ctx.cluster.name_any(),
                    ctx.name
                ),
            ),
        )
        .await?;
    ctx.api.update_restore_status(ctx.restore, status).await?;
    Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL))
}

// Job diagnostics may carry credentials, URLs and runner arguments. Only
// recognized, static explanations may reach status, conditions and events.
fn validation_issue(message: Option<&str>) -> String {
    match message {
        Some(text) if text.starts_with("vault key fingerprint mismatch") => "Backup validation failed due to a vault key fingerprint mismatch. Verify the original vault key.",
        _ => "Backup validation failed. Verify the manifest, checksums and vault key in the validation Job.",
    }.into()
}

pub(crate) async fn fail_restore(
    ctx: &RestoreCtx<'_>,
    status: AgiStackRestoreStatus,
    reason: &str,
    message: String,
) -> Result<ReconcileDecision, ControllerError> {
    fail_restore_early(
        ctx.restore,
        status,
        reason,
        message,
        ctx.api,
        ctx.metrics,
        ctx.now,
    )
    .await
}

async fn fail_restore_early(
    restore: &AgiStackRestore,
    mut status: AgiStackRestoreStatus,
    reason: &str,
    message: String,
    api: &dyn K8sApiPort,
    metrics: Option<&OperatorMetrics>,
    now: DateTime<Utc>,
) -> Result<ReconcileDecision, ControllerError> {
    let obj_ref = restore.object_ref(&());
    let stop = if restore.spec.suspend_cluster_during_restore {
        "Stop requested. Check the maintenance lock and replica count."
    } else {
        "No stop requested by this restore."
    };
    let message = match status.phase {
        RestorePhase::Pending | RestorePhase::Validating => format!(
            "No new stop or restore writes requested. {message} Check the backup and restore settings."
        ),
        RestorePhase::QuiescingCluster => format!("{stop} No restore writes requested. {message}"),
        RestorePhase::Restoring | RestorePhase::PostRestoreMigrate => format!(
            "{stop} Data may be partial. {message} Verify storage and maintenance state before retrying or resuming."
        ),
        _ => format!("Restore writes completed. Service readiness unconfirmed. {message} Check cluster readiness before allowing traffic."),
    };
    status.phase = RestorePhase::Failed;
    status.completed_at = Some(now.to_rfc3339());
    status.message = Some(message.clone());
    upsert_condition(
        &mut status.conditions,
        condition_at(
            CONDITION_READY,
            "False",
            reason,
            &message,
            restore.metadata.generation,
            now,
        ),
    );
    api.emit_event(&obj_ref, K8sEventSpec::warning(reason, "Restore", message))
        .await?;
    api.update_restore_status(restore, status).await?;
    if let Some(m) = metrics {
        let ns = restore.namespace().unwrap_or_else(|| "default".to_string());
        let name = restore.name_any();
        let dedup_key = restore_dedup_key(restore, &ns, &name);
        if m.record_restore_terminal(&ns, restore.spec.cluster_ref.trim(), &dedup_key, false) {
            m.record_error(ControllerKind::Restore);
        }
    }
    Ok(ReconcileDecision::AwaitChange)
}
