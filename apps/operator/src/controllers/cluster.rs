//! Reconciler state machine for `AgiStackCluster`.
//!
//! Coordinates maintenance/quiesce and `forceResumeToken` recovery, Server-Side Apply steady-state
//! workload reconciliation, controlled upgrades (`cluster_upgrade`), and scheduled backups /
//! retention GC (`cluster_schedule`).

use std::time::Duration;

use chrono::{DateTime, Utc};
use k8s_openapi::api::apps::v1::Deployment;
use k8s_openapi::api::core::v1::ObjectReference;
use kube::{Resource, ResourceExt};

use crate::builders::{
    build_deployment, build_hpa, build_ingress, build_network_policy, build_pdb, build_service,
    build_service_monitor, cluster_resource_name, DeploymentBuildOpts,
};
use crate::crd::{
    upsert_condition, AgiStackCluster, AgiStackClusterStatus, ClusterPhase, UpgradePhase,
};

use super::cluster_schedule::reconcile_scheduled_backups;
use super::cluster_upgrade::{
    reconcile_failed_upgrade, reconcile_migrating, reconcile_pre_upgrade_backup,
    reconcile_rolling_out, reconcile_verifying,
};
use super::{
    condition_at, is_restore_active, ControllerConfig, ControllerError, K8sApiPort, K8sEventSpec,
    ReconcileDecision,
};

use crate::metrics::{ControllerKind, OperatorMetrics};

pub(crate) const REQUEUE_FAST: Duration = Duration::from_secs(1);
pub(crate) const REQUEUE_POLL: Duration = Duration::from_secs(5);
pub(crate) const REQUEUE_DEGRADED: Duration = Duration::from_secs(10);
pub(crate) const REQUEUE_MAINTENANCE_IDLE: Duration = Duration::from_secs(30);
pub(crate) const REQUEUE_STEADY_DRIFT: Duration = Duration::from_secs(300);

pub(crate) const CONDITION_READY: &str = "Ready";
pub(crate) const CONDITION_UPGRADING: &str = "Upgrading";
pub(crate) const CONDITION_MAINTENANCE: &str = "Maintenance";
pub(crate) const CONDITION_ROLLOUT_VERIFYING: &str = "RolloutVerifying";

pub(crate) struct ClusterCtx<'a> {
    pub(crate) cluster: &'a AgiStackCluster,
    pub(crate) api: &'a dyn K8sApiPort,
    pub(crate) metrics: Option<&'a OperatorMetrics>,
    pub(crate) ns: String,
    pub(crate) name: String,
    pub(crate) gen: Option<i64>,
    pub(crate) obj_ref: ObjectReference,
    pub(crate) target_image: String,
    pub(crate) now: DateTime<Utc>,
}

/// Persist `AgiStackCluster` status to Kubernetes first, then update cluster gauges and
/// (only on a freshly persisted transition into `UpgradePhase::Failed`) record the
/// upgrade-failure domain error counter so 409 Conflicts never cause phantom gauge writes
/// or duplicate error increments.
pub(crate) async fn persist_cluster_status(
    ctx: &ClusterCtx<'_>,
    status: AgiStackClusterStatus,
) -> Result<(), ControllerError> {
    let prev_upgrade_phase = ctx
        .cluster
        .status
        .as_ref()
        .map(|s| s.upgrade_phase)
        .unwrap_or(UpgradePhase::Idle);
    let entered_upgrade_failed =
        prev_upgrade_phase != UpgradePhase::Failed && status.upgrade_phase == UpgradePhase::Failed;
    ctx.api
        .update_cluster_status(ctx.cluster, status.clone())
        .await?;
    if let Some(m) = ctx.metrics {
        m.observe_cluster_status(&ctx.ns, &ctx.name, &status);
        if entered_upgrade_failed {
            m.record_error(ControllerKind::Cluster);
        }
    }
    Ok(())
}

/// Reconcile an `AgiStackCluster` CR.
pub async fn reconcile_cluster(
    cluster: &AgiStackCluster,
    api: &dyn K8sApiPort,
    config: &ControllerConfig,
    clock: &(dyn Fn() -> DateTime<Utc> + Sync),
) -> Result<ReconcileDecision, ControllerError> {
    if cluster.metadata.deletion_timestamp.is_some() {
        if let Some(m) = config.metrics.as_deref() {
            let ns = cluster.namespace().unwrap_or_else(|| "default".to_string());
            let name = cluster.name_any();
            m.remove_cluster(&ns, &name);
        }
        return Ok(ReconcileDecision::AwaitChange);
    }

    let ctx = ClusterCtx {
        cluster,
        api,
        metrics: config.metrics.as_deref(),
        ns: cluster.namespace().unwrap_or_else(|| "default".to_string()),
        name: cluster.name_any(),
        gen: cluster.metadata.generation,
        obj_ref: cluster.object_ref(&()),
        target_image: cluster.spec.image.resolved_image(),
        now: clock(),
    };
    let mut status = cluster.status.clone().unwrap_or_default();
    status.observed_generation = ctx.gen;

    if let Err(err) = cluster.spec.validate() {
        status.phase = ClusterPhase::Failed;
        upsert_condition(
            &mut status.conditions,
            condition_at(
                CONDITION_READY,
                "False",
                "InvalidSpec",
                &err,
                ctx.gen,
                ctx.now,
            ),
        );
        ctx.api
            .emit_event(
                &ctx.obj_ref,
                K8sEventSpec::warning("InvalidSpec", "ValidateSpec", err),
            )
            .await?;
        persist_cluster_status(&ctx, status).await?;
        return Ok(ReconcileDecision::AwaitChange);
    }

    // 1. Evaluate explicit forceResumeToken recovery (Review Focus #2).
    // Never auto-unquiesce a deleted/failed restore without an explicit token or preemption.
    evaluate_force_resume_token(&ctx, &mut status).await?;

    // 2. Maintenance / quiesce path: delete HPA, force Deployment replicas=0, block upgrades.
    let manual_paused = cluster.spec.maintenance.as_ref().is_some_and(|m| m.paused);
    if manual_paused || status.maintenance_owner.is_some() {
        return reconcile_quiesced(&ctx, manual_paused, status).await;
    }

    // 3. Recovery from UpgradePhase::Failed when user updates spec.image away from failed target
    //    (blocked while active_restore_owner holds the restore mutex).
    if status.upgrade_phase == UpgradePhase::Failed {
        if status.active_restore_owner.is_none()
            && status.target_image.as_deref() != Some(ctx.target_image.as_str())
        {
            status.upgrade_phase = UpgradePhase::Idle;
            status.active_migration_job = None;
            status.active_pre_upgrade_backup = None;
            status.target_image = None;
            ctx.api
                .emit_event(
                    &ctx.obj_ref,
                    K8sEventSpec::normal(
                        "UpgradeReset",
                        "ResetUpgrade",
                        format!(
                            "Target image changed to '{}'; resetting failed upgrade",
                            ctx.target_image
                        ),
                    ),
                )
                .await?;
        } else {
            return reconcile_failed_upgrade(&ctx, status).await;
        }
    }

    // 3b. Mid-upgrade retargeting: if the operator updates spec.image while an upgrade is active
    //     (e.g. fixing a typoed image tag), immediately pivot without waiting for the rollout deadline.
    if matches!(
        status.upgrade_phase,
        UpgradePhase::PreUpgradeBackup
            | UpgradePhase::Migrating
            | UpgradePhase::RollingOut
            | UpgradePhase::Verifying
    ) && status.active_restore_owner.is_none()
        && status.target_image.as_deref() != Some(ctx.target_image.as_str())
    {
        let prev_phase = status.upgrade_phase;
        let old_target = status
            .target_image
            .clone()
            .unwrap_or_else(|| "unknown".to_string());
        status.active_migration_job = None;
        status.active_pre_upgrade_backup = None;
        upsert_condition(
            &mut status.conditions,
            condition_at(
                CONDITION_ROLLOUT_VERIFYING,
                "False",
                "UpgradeRetargeted",
                format!(
                    "Retargeting upgrade from '{old_target}' to '{}'",
                    ctx.target_image
                ),
                ctx.gen,
                ctx.now,
            ),
        );
        if status.current_image.as_deref() == Some(ctx.target_image.as_str()) {
            status.target_image = None;
            status.upgrade_phase = UpgradePhase::Idle;
        } else {
            status.target_image = Some(ctx.target_image.clone());
            status.upgrade_phase = if prev_phase == UpgradePhase::PreUpgradeBackup
                && cluster.spec.upgrade.backup_before_upgrade
                && cluster.spec.backup.is_some()
            {
                UpgradePhase::PreUpgradeBackup
            } else if cluster.spec.upgrade.run_migration_job {
                UpgradePhase::Migrating
            } else {
                UpgradePhase::RollingOut
            };
        }
        ctx.api
            .emit_event(
                &ctx.obj_ref,
                K8sEventSpec::normal(
                    "UpgradeRetargeted",
                    "RetargetUpgrade",
                    format!(
                        "Target image changed mid-upgrade from '{old_target}' to '{}'; retargeting immediately",
                        ctx.target_image
                    ),
                ),
            )
            .await?;
    }

    // 4. Kick off initial install or upgrade from Idle when target image differs from current
    //    and no non-suspended restore holds active_restore_owner.
    if status.upgrade_phase == UpgradePhase::Idle
        && status.active_restore_owner.is_none()
        && status.current_image.as_deref() != Some(ctx.target_image.as_str())
    {
        status.target_image = Some(ctx.target_image.clone());
        if status.current_image.is_none() {
            status.phase = ClusterPhase::Provisioning;
            status.upgrade_phase = if cluster.spec.upgrade.run_migration_job {
                UpgradePhase::Migrating
            } else {
                UpgradePhase::RollingOut
            };
        } else {
            status.phase = ClusterPhase::Upgrading;
            status.upgrade_phase =
                if cluster.spec.upgrade.backup_before_upgrade && cluster.spec.backup.is_some() {
                    UpgradePhase::PreUpgradeBackup
                } else if cluster.spec.upgrade.run_migration_job {
                    UpgradePhase::Migrating
                } else {
                    UpgradePhase::RollingOut
                };
            ctx.api
                .emit_event(
                    &ctx.obj_ref,
                    K8sEventSpec::normal(
                        "UpgradeStarted",
                        "StartUpgrade",
                        format!(
                            "Starting upgrade from '{}' to '{}'",
                            status.current_image.as_deref().unwrap_or("none"),
                            ctx.target_image
                        ),
                    ),
                )
                .await?;
        }
    }

    // 5. Execute active upgrade phase or steady-state reconciliation.
    if status.upgrade_phase == UpgradePhase::PreUpgradeBackup {
        if let Some(decision) = reconcile_pre_upgrade_backup(&ctx, &mut status).await? {
            persist_cluster_status(&ctx, status).await?;
            return Ok(decision);
        }
    }

    let decision = match status.upgrade_phase {
        UpgradePhase::Migrating => reconcile_migrating(&ctx, &mut status).await?,
        UpgradePhase::RollingOut => reconcile_rolling_out(&ctx, &mut status).await?,
        UpgradePhase::Verifying => reconcile_verifying(&ctx, &mut status).await?,
        UpgradePhase::Idle => reconcile_steady_state(&ctx, &mut status).await?,
        UpgradePhase::PreUpgradeBackup | UpgradePhase::Failed => ReconcileDecision::AwaitChange,
    };
    persist_cluster_status(&ctx, status).await?;
    Ok(decision)
}

async fn evaluate_force_resume_token(
    ctx: &ClusterCtx<'_>,
    status: &mut AgiStackClusterStatus,
) -> Result<(), ControllerError> {
    let Some(token) = ctx
        .cluster
        .spec
        .maintenance
        .as_ref()
        .and_then(|m| m.force_resume_token.as_deref())
        .map(str::trim)
        .filter(|t| !t.is_empty())
    else {
        return Ok(());
    };
    let owners: Vec<String> = [
        status.maintenance_owner.clone(),
        status.active_restore_owner.clone(),
    ]
    .into_iter()
    .flatten()
    .collect();
    if owners.is_empty() {
        return Ok(());
    }
    if status.acknowledged_resume_token.as_deref() == Some(token) {
        return Ok(());
    }

    for owner_name in &owners {
        if let Some(owner_restore) = ctx.api.get_restore(&ctx.ns, owner_name).await? {
            if is_restore_active(&owner_restore) {
                // Consume the premature token so if the active restore later fails, the stale token
                // cannot automatically clear the lock against a half-restored database.
                status.acknowledged_resume_token = Some(token.to_string());
                ctx.api
                    .emit_event(
                        &ctx.obj_ref,
                        K8sEventSpec::warning(
                            "ForceResumeBlocked",
                            "ForceResume",
                            format!(
                                "Consumed and ignored premature forceResumeToken while AgiStackRestore '{owner_name}' is actively running; set a new token after failure to resume"
                            ),
                        ),
                    )
                    .await?;
                return Ok(());
            }
        }
    }

    let cleared = owners.join(", ");
    status.maintenance_owner = None;
    status.active_restore_owner = None;
    status.acknowledged_resume_token = Some(token.to_string());
    ctx.api
        .emit_event(
            &ctx.obj_ref,
            K8sEventSpec::normal(
                "MaintenanceForceResumed",
                "ForceResume",
                format!("Cleared restore/maintenance lock '{cleared}' via forceResumeToken"),
            ),
        )
        .await?;
    Ok(())
}

async fn reconcile_quiesced(
    ctx: &ClusterCtx<'_>,
    manual_paused: bool,
    mut status: AgiStackClusterStatus,
) -> Result<ReconcileDecision, ControllerError> {
    let res_name = cluster_resource_name(ctx.cluster);

    // Delete HPA first so it cannot scale Deployment back up during maintenance.
    ctx.api.delete_hpa(&ctx.ns, &res_name).await?;

    // Hold current_image so maintenance never rolls out a pending spec.image change.
    let held_image = status
        .current_image
        .clone()
        .unwrap_or_else(|| ctx.target_image.clone());
    let dep = build_deployment(
        ctx.cluster,
        DeploymentBuildOpts {
            image_override: Some(held_image),
            quiesced: true,
            skip_auto_migrate: ctx.cluster.spec.upgrade.run_migration_job,
            restore_rollout_annotation: status.last_restore_rollout.clone(),
        },
    );
    let applied = ctx.api.apply_deployment(&ctx.ns, &dep).await?;
    let ready_replicas = applied
        .status
        .as_ref()
        .and_then(|s| s.ready_replicas)
        .unwrap_or(0);

    // If paused mid-rollout verification, rewind Verifying -> RollingOut and clear the
    // verification timer condition so unpausing re-applies workloads cleanly with a fresh deadline.
    if status.upgrade_phase == UpgradePhase::Verifying {
        status.upgrade_phase = UpgradePhase::RollingOut;
        upsert_condition(
            &mut status.conditions,
            condition_at(
                CONDITION_ROLLOUT_VERIFYING,
                "False",
                "MaintenancePaused",
                "Rollout verification reset while cluster is paused; will re-rollout on resume",
                ctx.gen,
                ctx.now,
            ),
        );
    }

    let was_maintenance = status.phase == ClusterPhase::Maintenance;
    status.phase = ClusterPhase::Maintenance;
    status.desired_replicas = 0;
    status.ready_replicas = ready_replicas;

    let (reason, msg) = if let Some(ref owner) = status.maintenance_owner {
        (
            "RestoreMaintenance",
            format!("Cluster quiesced for restore maintenance owner '{owner}'"),
        )
    } else if manual_paused {
        (
            "ManualPause",
            "Cluster quiesced by spec.maintenance.paused=true".to_string(),
        )
    } else {
        ("Maintenance", "Cluster is in maintenance".to_string())
    };
    upsert_condition(
        &mut status.conditions,
        condition_at(CONDITION_READY, "False", reason, &msg, ctx.gen, ctx.now),
    );
    upsert_condition(
        &mut status.conditions,
        condition_at(
            CONDITION_MAINTENANCE,
            "True",
            reason,
            &msg,
            ctx.gen,
            ctx.now,
        ),
    );

    if !was_maintenance {
        ctx.api
            .emit_event(
                &ctx.obj_ref,
                K8sEventSpec::normal("ClusterQuiesced", "Quiesce", msg),
            )
            .await?;
    }

    persist_cluster_status(ctx, status).await?;
    if ready_replicas > 0 {
        Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL))
    } else {
        Ok(ReconcileDecision::RequeueAfter(REQUEUE_MAINTENANCE_IDLE))
    }
}

async fn reconcile_steady_state(
    ctx: &ClusterCtx<'_>,
    status: &mut AgiStackClusterStatus,
) -> Result<ReconcileDecision, ControllerError> {
    // Hold current_image while a non-suspended restore holds active_restore_owner so editing
    // spec.image cannot bypass migration and roll out mid-restore.
    let held_image = if status.active_restore_owner.is_some() {
        status.current_image.clone()
    } else {
        None
    };
    let applied_dep =
        apply_cluster_workloads(ctx, held_image, status.last_restore_rollout.clone()).await?;

    let desired = effective_desired_replicas(ctx.cluster, Some(&applied_dep), false);
    let ready = applied_dep
        .status
        .as_ref()
        .and_then(|s| s.ready_replicas)
        .unwrap_or(0);
    status.desired_replicas = desired;
    status.ready_replicas = ready;

    let (phase, ready_status, ready_reason) = if ready >= desired {
        (ClusterPhase::Ready, "True", "ClusterReady")
    } else {
        (ClusterPhase::Degraded, "False", "ReplicasNotReady")
    };
    status.phase = phase;
    upsert_condition(
        &mut status.conditions,
        condition_at(
            CONDITION_READY,
            ready_status,
            ready_reason,
            format!("{ready}/{desired} replicas ready"),
            ctx.gen,
            ctx.now,
        ),
    );
    upsert_condition(
        &mut status.conditions,
        condition_at(
            CONDITION_MAINTENANCE,
            "False",
            "Active",
            "Cluster is active",
            ctx.gen,
            ctx.now,
        ),
    );
    let (upg_reason, upg_msg) = if let Some(ref owner) = status.active_restore_owner {
        (
            "RestoreInProgress",
            format!("Upgrades blocked while restore '{owner}' holds activeRestoreOwner"),
        )
    } else {
        ("Idle", "No upgrade in progress".to_string())
    };
    upsert_condition(
        &mut status.conditions,
        condition_at(
            CONDITION_UPGRADING,
            "False",
            upg_reason,
            upg_msg,
            ctx.gen,
            ctx.now,
        ),
    );

    let next_wait = if status.active_restore_owner.is_none() {
        reconcile_scheduled_backups(ctx, status).await?
    } else {
        None
    };
    if ready < desired {
        Ok(ReconcileDecision::RequeueAfter(REQUEUE_DEGRADED))
    } else if status.active_restore_owner.is_some() {
        Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL))
    } else {
        Ok(ReconcileDecision::RequeueAfter(
            next_wait
                .map(|d| d.clamp(REQUEUE_DEGRADED, REQUEUE_STEADY_DRIFT))
                .unwrap_or(REQUEUE_STEADY_DRIFT),
        ))
    }
}

pub(crate) async fn apply_cluster_workloads(
    ctx: &ClusterCtx<'_>,
    image_override: Option<String>,
    restore_rollout_annotation: Option<String>,
) -> Result<Deployment, ControllerError> {
    let res_name = cluster_resource_name(ctx.cluster);

    ctx.api
        .apply_service(&ctx.ns, &build_service(ctx.cluster))
        .await?;

    if let Some(ingress) = build_ingress(ctx.cluster) {
        ctx.api.apply_ingress(&ctx.ns, &ingress).await?;
    } else {
        ctx.api.delete_ingress(&ctx.ns, &res_name).await?;
    }

    if let Some(pdb) = build_pdb(ctx.cluster) {
        ctx.api.apply_pdb(&ctx.ns, &pdb).await?;
    } else {
        ctx.api.delete_pdb(&ctx.ns, &res_name).await?;
    }

    if let Some(np) = build_network_policy(ctx.cluster) {
        ctx.api.apply_network_policy(&ctx.ns, &np).await?;
    } else {
        ctx.api.delete_network_policy(&ctx.ns, &res_name).await?;
    }

    if let Some(sm) = build_service_monitor(ctx.cluster) {
        if let Err(err) = ctx.api.apply_service_monitor(&ctx.ns, &res_name, &sm).await {
            ctx.api
                .emit_event(
                    &ctx.obj_ref,
                    K8sEventSpec::warning(
                        "ServiceMonitorApplyFailed",
                        "ReconcileServiceMonitor",
                        format!("Best-effort ServiceMonitor apply skipped: {err}"),
                    ),
                )
                .await?;
        }
    } else {
        let _ = ctx.api.delete_service_monitor(&ctx.ns, &res_name).await;
    }

    let dep = build_deployment(
        ctx.cluster,
        DeploymentBuildOpts {
            image_override,
            quiesced: false,
            skip_auto_migrate: ctx.cluster.spec.upgrade.run_migration_job,
            restore_rollout_annotation,
        },
    );
    let applied = ctx.api.apply_deployment(&ctx.ns, &dep).await?;

    if let Some(hpa) = build_hpa(ctx.cluster) {
        ctx.api.apply_hpa(&ctx.ns, &hpa).await?;
    } else {
        ctx.api.delete_hpa(&ctx.ns, &res_name).await?;
    }

    Ok(applied)
}

pub(crate) fn effective_desired_replicas(
    cluster: &AgiStackCluster,
    deployment: Option<&Deployment>,
    quiesced: bool,
) -> i32 {
    if quiesced {
        return 0;
    }
    let dep_replicas = deployment
        .and_then(|d| d.spec.as_ref())
        .and_then(|s| s.replicas);
    if cluster.spec.autoscaling.enabled {
        dep_replicas
            .filter(|&r| r > 0)
            .map(|r| r.max(cluster.spec.autoscaling.min_replicas))
            .unwrap_or(cluster.spec.autoscaling.min_replicas)
    } else {
        dep_replicas.unwrap_or(cluster.spec.replicas)
    }
}
