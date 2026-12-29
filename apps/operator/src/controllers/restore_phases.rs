//! Post-validation phases for `AgiStackRestore`: QuiescingCluster, Restoring,
//! PostRestoreMigrate, ResumingCluster, and Verifying.

use chrono::{DateTime, Utc};
use k8s_openapi::api::{batch::v1::Job, core::v1::Container};
use kube::ResourceExt;

use crate::builders::{
    build_post_restore_migration_job, build_restore_job, cluster_resource_name,
    RESTORE_ROLLOUT_ANNOTATION,
};
use crate::crd::{
    upsert_condition, AgiStackClusterStatus, AgiStackRestoreStatus, ClusterPhase, RestorePhase,
    UpgradePhase,
};

use super::cluster::effective_desired_replicas;
use super::restore::{
    fail_restore, RestoreCtx, CONDITION_READY, CONDITION_VERIFYING, REQUEUE_FAST, REQUEUE_POLL,
};
use super::{
    condition_at, is_job_failed, is_job_succeeded, is_restore_active, job_failure_reason,
    make_k8s_name, parse_termination_summary, ControllerError, K8sEventSpec, ReconcileDecision,
};

pub(crate) async fn active_lock_blocker(
    ctx: &RestoreCtx<'_>,
    cluster_status: &AgiStackClusterStatus,
) -> Result<Option<String>, ControllerError> {
    for owner in [
        cluster_status.maintenance_owner.as_deref(),
        cluster_status.active_restore_owner.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if owner == ctx.name {
            continue;
        }
        if let Some(owner_cr) = ctx.api.get_restore(&ctx.ns, owner).await? {
            if is_restore_active(&owner_cr) {
                return Ok(Some(owner.to_string()));
            }
        }
    }
    Ok(None)
}

// Compare actual Job inputs, including Secret references, without reading or
// exposing their contents. Unrelated injected containers do not affect this check.
pub(crate) fn validation_matches(ctx: &RestoreCtx<'_>, job: &Job) -> bool {
    fn validator(job: &Job) -> Option<&Container> {
        job.spec
            .as_ref()?
            .template
            .spec
            .as_ref()?
            .containers
            .iter()
            .find(|c| c.name == "restore-validate")
    }
    let Some(source) = ctx.source else {
        return false;
    };
    let expected = build_restore_job(
        ctx.cluster,
        ctx.restore,
        &source.destination,
        &source.manifest_key,
        &source.tools_image,
        true,
        &job.name_any(),
    );
    if let Some(uid) = ctx.restore.metadata.uid.as_ref() {
        if !job
            .metadata
            .owner_references
            .iter()
            .flatten()
            .any(|o| o.controller == Some(true) && &o.uid == uid)
        {
            return false;
        }
    }
    let (Some(actual), Some(wanted)) = (validator(job), validator(&expected)) else {
        return false;
    };
    let (Some(input), Some(params)) = (&actual.env, &wanted.env) else {
        return false;
    };
    params.iter().all(|p| {
        input
            .iter()
            .filter(|e| e.name == p.name)
            .eq(std::iter::once(p))
    }) && input
        .iter()
        .filter(|e| {
            e.name.starts_with("AGISTACK_BACKUP_S3_")
                || e.name.starts_with("AGISTACK_S3_")
                || e.name == "SSL_CERT_FILE"
                || e.name == crate::builders::ENV_PG_PROJECT_ID
        })
        .all(|e| params.contains(e))
}

pub(crate) async fn stale_validation(
    ctx: &RestoreCtx<'_>,
    status: AgiStackRestoreStatus,
) -> Result<ReconcileDecision, ControllerError> {
    fail_restore(ctx, status, "RestoreValidationChanged",
        "The validated backup location or restore inputs changed, or the validation Job is unavailable. No new restore Job was started. Verify the intended backup and start a new restore.".into()
    ).await
}

pub(crate) async fn reconcile_quiescing(
    ctx: &RestoreCtx<'_>,
    mut status: AgiStackRestoreStatus,
) -> Result<ReconcileDecision, ControllerError> {
    let mut cluster_status = ctx.cluster.status.clone().unwrap_or_default();
    if cluster_status.maintenance_owner.as_deref() != Some(ctx.name.as_str()) {
        if cluster_status.upgrade_phase != UpgradePhase::Idle {
            return Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL));
        }
        if active_lock_blocker(ctx, &cluster_status).await?.is_some() {
            return Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL));
        }
        cluster_status.maintenance_owner = Some(ctx.name.clone());
        cluster_status.active_restore_owner = None;
        ctx.api
            .update_cluster_status(ctx.cluster, cluster_status.clone())
            .await?;
        if let Some(m) = ctx.metrics {
            m.observe_cluster_status(&ctx.ns, &ctx.cluster.name_any(), &cluster_status);
        }
        return Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL));
    }

    let res_name = cluster_resource_name(ctx.cluster);
    if ctx.api.get_hpa(&ctx.ns, &res_name).await?.is_some() {
        return Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL));
    }
    if let Some(dep) = ctx.api.get_deployment(&ctx.ns, &res_name).await? {
        let spec_replicas = dep.spec.as_ref().and_then(|s| s.replicas);
        let ready = dep
            .status
            .as_ref()
            .and_then(|s| s.ready_replicas)
            .unwrap_or(0);
        let available = dep
            .status
            .as_ref()
            .and_then(|s| s.available_replicas)
            .unwrap_or(0);
        let total = dep.status.as_ref().and_then(|s| s.replicas).unwrap_or(0);
        if spec_replicas != Some(0) || ready != 0 || available != 0 || total != 0 {
            status.message = Some(format!(
                "Waiting for Deployment '{res_name}' to drain (spec.replicas={spec_replicas:?}, total={total}, ready={ready})"
            ));
            ctx.api.update_restore_status(ctx.restore, status).await?;
            return Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL));
        }
    }

    ctx.api
        .emit_event(
            &ctx.obj_ref,
            K8sEventSpec::normal(
                "ClusterQuiesced",
                "QuiesceCluster",
                format!(
                    "Cluster '{}' is safely quiesced (HPA absent, 0 pods)",
                    ctx.cluster.name_any()
                ),
            ),
        )
        .await?;

    start_restore_job(ctx, status).await
}

pub(crate) async fn start_restore_job(
    ctx: &RestoreCtx<'_>,
    mut status: AgiStackRestoreStatus,
) -> Result<ReconcileDecision, ControllerError> {
    let source = ctx.require_source()?;
    let restore_job_name = status.restore_job_name.clone().unwrap_or_else(|| {
        make_k8s_name(
            &format!("{}-restore", ctx.name),
            &format!("restore:{}:{:?}", ctx.name, ctx.gen),
        )
    });
    if ctx.api.get_job(&ctx.ns, &restore_job_name).await?.is_none() {
        let job = build_restore_job(
            ctx.cluster,
            ctx.restore,
            &source.destination,
            &source.manifest_key,
            &source.tools_image,
            false,
            &restore_job_name,
        );
        ctx.api.create_job(&ctx.ns, &job).await?;
    }

    status.phase = RestorePhase::Restoring;
    status.restore_job_name = Some(restore_job_name.clone());
    status.message = Some(format!(
        "Restoring PostgreSQL and S3 via Job '{restore_job_name}'"
    ));
    upsert_condition(
        &mut status.conditions,
        condition_at(
            CONDITION_READY,
            "False",
            "Restoring",
            format!("Restore job '{restore_job_name}' running"),
            ctx.gen,
            ctx.now,
        ),
    );
    ctx.api
        .emit_event(
            &ctx.obj_ref,
            K8sEventSpec::normal(
                "RestoreJobCreated",
                "RunRestore",
                format!("Created restore Job '{restore_job_name}'"),
            ),
        )
        .await?;
    ctx.api.update_restore_status(ctx.restore, status).await?;
    Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL))
}

fn fail_locked_suffix(ctx: &RestoreCtx<'_>) -> &'static str {
    if ctx.restore.spec.suspend_cluster_during_restore {
        "(cluster remains safely quiesced)"
    } else {
        "(activeRestoreOwner remains fail-locked until preempted or cleared via forceResumeToken)"
    }
}

pub(crate) async fn reconcile_restoring(
    ctx: &RestoreCtx<'_>,
    mut status: AgiStackRestoreStatus,
) -> Result<ReconcileDecision, ControllerError> {
    let Some(restore_job_name) = status.restore_job_name.clone() else {
        return start_restore_job(ctx, status).await;
    };
    let Some(job) = ctx.api.get_job(&ctx.ns, &restore_job_name).await? else {
        return fail_restore(
            ctx,
            status,
            "RestoreJobDeleted",
            format!(
                "Restore job '{restore_job_name}' was deleted before completion; refusing to auto-rerun restore {}",
                fail_locked_suffix(ctx)
            ),
        )
        .await;
    };

    if is_job_failed(&job) {
        // Keep cluster lock FAIL-LOCKED (do NOT clear maintenance_owner or active_restore_owner!).
        let raw_term = ctx
            .api
            .get_job_termination_message(&ctx.ns, &restore_job_name)
            .await?;
        let msg = parse_termination_summary(raw_term.as_deref())
            .and_then(|s| s.message)
            .or_else(|| job_failure_reason(&job))
            .unwrap_or_else(|| format!("Restore job '{restore_job_name}' failed"));
        return fail_restore(
            ctx,
            status,
            "RestoreFailed",
            format!("{msg} {}", fail_locked_suffix(ctx)),
        )
        .await;
    }

    if !is_job_succeeded(&job) {
        return Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL));
    }

    let raw_term = ctx
        .api
        .get_job_termination_message(&ctx.ns, &restore_job_name)
        .await?;
    if let Some(summary) = parse_termination_summary(raw_term.as_deref()) {
        if !summary.ok {
            let msg = summary
                .message
                .unwrap_or_else(|| "Restore runner reported ok=false".to_string());
            return fail_restore(
                ctx,
                status,
                "RestoreFailed",
                format!("{msg} {}", fail_locked_suffix(ctx)),
            )
            .await;
        }
    }

    ctx.api
        .emit_event(
            &ctx.obj_ref,
            K8sEventSpec::normal(
                "RestoreJobSucceeded",
                "RunRestore",
                format!("Restore job '{restore_job_name}' succeeded"),
            ),
        )
        .await?;

    if ctx.restore.spec.run_post_restore_migration {
        let mig_job_name = status.migration_job_name.clone().unwrap_or_else(|| {
            make_k8s_name(
                &format!("{}-migrate", ctx.name),
                &format!("post-migrate:{}:{:?}", ctx.name, ctx.gen),
            )
        });
        let target_image = ctx
            .cluster
            .status
            .as_ref()
            .and_then(|s| s.current_image.clone())
            .unwrap_or_else(|| ctx.cluster.spec.image.resolved_image());
        if ctx.api.get_job(&ctx.ns, &mig_job_name).await?.is_none() {
            let job = build_post_restore_migration_job(
                ctx.cluster,
                ctx.restore,
                &target_image,
                &mig_job_name,
            );
            ctx.api.create_job(&ctx.ns, &job).await?;
        }
        status.phase = RestorePhase::PostRestoreMigrate;
        status.migration_job_name = Some(mig_job_name.clone());
        status.message = Some(format!(
            "Running post-restore migration Job '{mig_job_name}'"
        ));
        upsert_condition(
            &mut status.conditions,
            condition_at(
                CONDITION_READY,
                "False",
                "PostRestoreMigrate",
                format!("Post-restore migration job '{mig_job_name}' running"),
                ctx.gen,
                ctx.now,
            ),
        );
        ctx.api
            .emit_event(
                &ctx.obj_ref,
                K8sEventSpec::normal(
                    "PostRestoreMigrationCreated",
                    "PostRestoreMigrate",
                    format!("Created post-restore migration Job '{mig_job_name}'"),
                ),
            )
            .await?;
        ctx.api.update_restore_status(ctx.restore, status).await?;
        return Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL));
    }

    transition_after_data_restore(ctx, status).await
}

pub(crate) async fn reconcile_post_migrate(
    ctx: &RestoreCtx<'_>,
    mut status: AgiStackRestoreStatus,
) -> Result<ReconcileDecision, ControllerError> {
    let mig_job_name = status.migration_job_name.clone().unwrap_or_else(|| {
        make_k8s_name(
            &format!("{}-migrate", ctx.name),
            &format!("post-migrate:{}:{:?}", ctx.name, ctx.gen),
        )
    });
    let Some(job) = ctx.api.get_job(&ctx.ns, &mig_job_name).await? else {
        let target_image = ctx
            .cluster
            .status
            .as_ref()
            .and_then(|s| s.current_image.clone())
            .unwrap_or_else(|| ctx.cluster.spec.image.resolved_image());
        let job = build_post_restore_migration_job(
            ctx.cluster,
            ctx.restore,
            &target_image,
            &mig_job_name,
        );
        ctx.api.create_job(&ctx.ns, &job).await?;
        status.migration_job_name = Some(mig_job_name);
        ctx.api.update_restore_status(ctx.restore, status).await?;
        return Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL));
    };

    if is_job_failed(&job) {
        // Keep cluster lock FAIL-LOCKED on migration failure!
        let reason = job_failure_reason(&job)
            .unwrap_or_else(|| format!("Post-restore migration job '{mig_job_name}' failed"));
        return fail_restore(
            ctx,
            status,
            "PostRestoreMigrationFailed",
            format!("{reason} {}", fail_locked_suffix(ctx)),
        )
        .await;
    }

    if !is_job_succeeded(&job) {
        return Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL));
    }

    ctx.api
        .emit_event(
            &ctx.obj_ref,
            K8sEventSpec::normal(
                "PostRestoreMigrationSucceeded",
                "PostRestoreMigrate",
                format!("Post-restore migration job '{mig_job_name}' succeeded"),
            ),
        )
        .await?;

    transition_after_data_restore(ctx, status).await
}

fn compute_restore_rollout_token(restore_name: &str) -> String {
    restore_name.to_string()
}

async fn transition_after_data_restore(
    ctx: &RestoreCtx<'_>,
    mut status: AgiStackRestoreStatus,
) -> Result<ReconcileDecision, ControllerError> {
    let mut cluster_status = ctx.cluster.status.clone().unwrap_or_default();
    let holds_maintenance = cluster_status.maintenance_owner.as_deref() == Some(ctx.name.as_str());

    if ctx.restore.spec.suspend_cluster_during_restore || holds_maintenance {
        if holds_maintenance
            || cluster_status.active_restore_owner.as_deref() == Some(ctx.name.as_str())
        {
            if holds_maintenance {
                cluster_status.maintenance_owner = None;
            }
            if cluster_status.active_restore_owner.as_deref() == Some(ctx.name.as_str()) {
                cluster_status.active_restore_owner = None;
            }
            ctx.api
                .update_cluster_status(ctx.cluster, cluster_status.clone())
                .await?;
            if let Some(m) = ctx.metrics {
                m.observe_cluster_status(&ctx.ns, &ctx.cluster.name_any(), &cluster_status);
            }
        }
        status.phase = RestorePhase::ResumingCluster;
        status.message = Some("Released maintenance lock; resuming cluster workloads".to_string());
        upsert_condition(
            &mut status.conditions,
            condition_at(
                CONDITION_READY,
                "False",
                "ResumingCluster",
                "Released maintenance lock; waiting for cluster workloads to resume",
                ctx.gen,
                ctx.now,
            ),
        );
        ctx.api
            .emit_event(
                &ctx.obj_ref,
                K8sEventSpec::normal(
                    "ClusterResuming",
                    "ResumeCluster",
                    format!(
                        "Released maintenance lock on cluster '{}'",
                        ctx.cluster.name_any()
                    ),
                ),
            )
            .await?;
        ctx.api.update_restore_status(ctx.restore, status).await?;
        return Ok(ReconcileDecision::RequeueAfter(REQUEUE_FAST));
    }

    // Non-suspended restore: request a deterministic Deployment rolling restart keyed by
    // `restore_name` so transient status-conflict retries never trigger a double rolling restart,
    // while keeping `active_restore_owner` held until the rollout verifies.
    let rollout_token = compute_restore_rollout_token(&ctx.name);
    let needs_cluster_update = cluster_status.active_restore_owner.as_deref()
        != Some(ctx.name.as_str())
        || cluster_status.last_restore_rollout.as_deref() != Some(rollout_token.as_str());
    if needs_cluster_update {
        cluster_status.active_restore_owner = Some(ctx.name.clone());
        cluster_status.last_restore_rollout = Some(rollout_token.clone());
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
                    "RestoreRolloutRequested",
                    "RolloutCluster",
                    format!(
                        "Requested post-restore Deployment rollout '{rollout_token}' on cluster '{}'",
                        ctx.cluster.name_any()
                    ),
                ),
            )
            .await?;
    }

    enter_verifying(ctx, status).await
}

pub(crate) async fn reconcile_resuming(
    ctx: &RestoreCtx<'_>,
    status: AgiStackRestoreStatus,
) -> Result<ReconcileDecision, ControllerError> {
    let mut cluster_status = ctx.cluster.status.clone().unwrap_or_default();
    let mut changed = false;
    if cluster_status.maintenance_owner.as_deref() == Some(ctx.name.as_str()) {
        cluster_status.maintenance_owner = None;
        changed = true;
    }
    if cluster_status.active_restore_owner.as_deref() == Some(ctx.name.as_str()) {
        cluster_status.active_restore_owner = None;
        changed = true;
    }
    if changed {
        ctx.api
            .update_cluster_status(ctx.cluster, cluster_status.clone())
            .await?;
        if let Some(m) = ctx.metrics {
            m.observe_cluster_status(&ctx.ns, &ctx.cluster.name_any(), &cluster_status);
        }
    }
    enter_verifying(ctx, status).await
}

async fn enter_verifying(
    ctx: &RestoreCtx<'_>,
    mut status: AgiStackRestoreStatus,
) -> Result<ReconcileDecision, ControllerError> {
    status.phase = RestorePhase::Verifying;
    status.message = Some(if ctx.restore.spec.suspend_cluster_during_restore {
        "Waiting for restored cluster to report Ready".to_string()
    } else {
        "Waiting for post-restore Deployment rolling restart to complete".to_string()
    });
    upsert_condition(
        &mut status.conditions,
        condition_at(
            CONDITION_VERIFYING,
            "True",
            "VerifyingCluster",
            "Waiting for cluster readiness after restore",
            ctx.gen,
            ctx.now,
        ),
    );
    upsert_condition(
        &mut status.conditions,
        condition_at(
            CONDITION_READY,
            "False",
            "Verifying",
            "Verifying restored cluster readiness",
            ctx.gen,
            ctx.now,
        ),
    );
    ctx.api
        .emit_event(
            &ctx.obj_ref,
            K8sEventSpec::normal(
                "RestoreVerifying",
                "VerifyCluster",
                "Waiting for cluster to reach Ready phase with desired replicas",
            ),
        )
        .await?;
    ctx.api.update_restore_status(ctx.restore, status).await?;
    Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL))
}

pub(crate) async fn reconcile_verifying(
    ctx: &RestoreCtx<'_>,
    mut status: AgiStackRestoreStatus,
) -> Result<ReconcileDecision, ControllerError> {
    let mut c_status = ctx.cluster.status.clone().unwrap_or_default();
    let expected_min = if ctx.cluster.spec.autoscaling.enabled {
        ctx.cluster.spec.autoscaling.min_replicas
    } else {
        ctx.cluster.spec.replicas
    };

    let (verified, ready_count, desired_count) = if !ctx.restore.spec.suspend_cluster_during_restore
        && c_status.active_restore_owner.as_deref() == Some(ctx.name.as_str())
    {
        let res_name = cluster_resource_name(ctx.cluster);
        let expected_rollout = c_status.last_restore_rollout.as_deref();
        if let (Some(dep), Some(expected_tok)) = (
            ctx.api.get_deployment(&ctx.ns, &res_name).await?,
            expected_rollout,
        ) {
            let observed_tok = dep
                .spec
                .as_ref()
                .and_then(|s| s.template.metadata.as_ref())
                .and_then(|m| m.annotations.as_ref())
                .and_then(|a| a.get(RESTORE_ROLLOUT_ANNOTATION))
                .map(String::as_str);
            let annotation_ok = observed_tok == Some(expected_tok);
            let dep_status = dep.status.as_ref();
            let gen_ok = match (
                dep.metadata.generation,
                dep_status.and_then(|s| s.observed_generation),
            ) {
                (Some(d_gen), Some(obs)) => obs >= d_gen,
                (Some(_), None) => false,
                (None, _) => true,
            };
            let desired = effective_desired_replicas(ctx.cluster, Some(&dep), false);
            let total = dep_status.and_then(|s| s.replicas).unwrap_or(0);
            let updated = dep_status.and_then(|s| s.updated_replicas).unwrap_or(0);
            let ready = dep_status.and_then(|s| s.ready_replicas).unwrap_or(0);
            let available = dep_status.and_then(|s| s.available_replicas).unwrap_or(0);
            let unavailable = dep_status.and_then(|s| s.unavailable_replicas).unwrap_or(0);
            let rollout_ok = annotation_ok
                && gen_ok
                && c_status.maintenance_owner.is_none()
                && total <= updated
                && updated >= desired
                && ready >= desired
                && available >= desired
                && unavailable == 0
                && desired >= expected_min;
            (rollout_ok, ready, desired)
        } else {
            (false, c_status.ready_replicas, c_status.desired_replicas)
        }
    } else {
        let desired_ok = c_status.desired_replicas >= expected_min;
        let ready_ok = c_status.ready_replicas >= c_status.desired_replicas && desired_ok;
        (
            c_status.phase == ClusterPhase::Ready
                && c_status.maintenance_owner.is_none()
                && ready_ok,
            c_status.ready_replicas,
            c_status.desired_replicas,
        )
    };

    if verified {
        if c_status.active_restore_owner.as_deref() == Some(ctx.name.as_str()) {
            c_status.active_restore_owner = None;
            ctx.api
                .update_cluster_status(ctx.cluster, c_status.clone())
                .await?;
            if let Some(m) = ctx.metrics {
                m.observe_cluster_status(&ctx.ns, &ctx.cluster.name_any(), &c_status);
            }
        }
        status.phase = RestorePhase::Succeeded;
        status.completed_at = Some(ctx.now.to_rfc3339());
        status.message = Some("Restore completed and cluster verified Ready".to_string());
        upsert_condition(
            &mut status.conditions,
            condition_at(
                CONDITION_VERIFYING,
                "False",
                "Verified",
                "Cluster verified Ready",
                ctx.gen,
                ctx.now,
            ),
        );
        upsert_condition(
            &mut status.conditions,
            condition_at(
                CONDITION_READY,
                "True",
                "Succeeded",
                "Restore completed and cluster is Ready",
                ctx.gen,
                ctx.now,
            ),
        );
        ctx.api
            .emit_event(
                &ctx.obj_ref,
                K8sEventSpec::normal(
                    "RestoreSucceeded",
                    "CompleteRestore",
                    format!(
                        "Restore succeeded and cluster '{}' is Ready ({ready_count}/{desired_count})",
                        ctx.cluster.name_any(),
                    ),
                ),
            )
            .await?;
        ctx.api.update_restore_status(ctx.restore, status).await?;
        if let Some(m) = ctx.metrics {
            let dedup_key = super::restore::restore_dedup_key(ctx.restore, &ctx.ns, &ctx.name);
            m.record_restore_terminal(&ctx.ns, &ctx.cluster.name_any(), &dedup_key, true);
        }
        return Ok(ReconcileDecision::AwaitChange);
    }

    if let Some(verify_cond) = status
        .conditions
        .iter()
        .find(|c| c.type_ == CONDITION_VERIFYING && c.status == "True")
    {
        if let Ok(started) = DateTime::parse_from_rfc3339(&verify_cond.last_transition_time) {
            let elapsed = ctx.now.signed_duration_since(started.with_timezone(&Utc));
            if elapsed.num_seconds()
                >= i64::from(ctx.cluster.spec.upgrade.progress_deadline_seconds)
            {
                return fail_restore(
                    ctx,
                    status,
                    "RestoreVerificationTimedOut",
                    format!(
                        "Cluster '{}' did not reach Ready within {}s after restore",
                        ctx.cluster.name_any(),
                        ctx.cluster.spec.upgrade.progress_deadline_seconds
                    ),
                )
                .await;
            }
        }
    }

    Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL))
}
