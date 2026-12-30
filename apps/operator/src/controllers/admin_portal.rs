//! Reconciler state machine for `AgiStackAdminPortal`.

use chrono::{DateTime, Utc};
use kube::{Resource, ResourceExt};

use crate::builders::{
    admin_portal_resource_name, build_admin_portal_deployment, build_admin_portal_ingress,
    build_admin_portal_network_policy, build_admin_portal_pdb, build_admin_portal_service,
    build_admin_portal_service_monitor, ADMIN_PORTAL_HTTP_PORT,
};
use crate::crd::{
    upsert_condition, AdminPortalPhase, AgiStackAdminPortal, AgiStackAdminPortalStatus,
};

use super::cluster::{CONDITION_READY, REQUEUE_POLL, REQUEUE_STEADY_DRIFT};
use super::{
    condition_at, is_deployment_rolling_out, is_deployment_rollout_ready, ControllerConfig,
    ControllerError, K8sApiPort, K8sEventSpec, ReconcileDecision,
};

/// Reconcile an `AgiStackAdminPortal` CR.
pub async fn reconcile_admin_portal(
    portal: &AgiStackAdminPortal,
    api: &dyn K8sApiPort,
    _config: &ControllerConfig,
    clock: &(dyn Fn() -> DateTime<Utc> + Sync),
) -> Result<ReconcileDecision, ControllerError> {
    if portal.metadata.deletion_timestamp.is_some() {
        return Ok(ReconcileDecision::AwaitChange);
    }

    let ns = portal.namespace().unwrap_or_else(|| "default".to_string());
    let gen = portal.metadata.generation;
    let obj_ref = portal.object_ref(&());
    let now = clock();
    let res_name = admin_portal_resource_name(portal);

    let mut status: AgiStackAdminPortalStatus = portal.status.clone().unwrap_or_default();
    let prev_phase = status.phase;
    status.observed_generation = gen;

    if let Err(err) = portal.spec.validate() {
        status.phase = AdminPortalPhase::Degraded;
        status.desired_replicas = portal.spec.replicas.max(0);
        upsert_condition(
            &mut status.conditions,
            condition_at(CONDITION_READY, "False", "InvalidSpec", &err, gen, now),
        );
        api.emit_event(
            &obj_ref,
            K8sEventSpec::warning("InvalidSpec", "ValidateSpec", err),
        )
        .await?;
        api.update_admin_portal_status(portal, status).await?;
        return Ok(ReconcileDecision::AwaitChange);
    }

    api.apply_service(&ns, &build_admin_portal_service(portal))
        .await?;

    if let Some(ingress) = build_admin_portal_ingress(portal) {
        api.apply_ingress(&ns, &ingress).await?;
    } else {
        api.delete_ingress(&ns, &res_name).await?;
    }

    if let Some(pdb) = build_admin_portal_pdb(portal) {
        api.apply_pdb(&ns, &pdb).await?;
    } else {
        api.delete_pdb(&ns, &res_name).await?;
    }

    if let Some(np) = build_admin_portal_network_policy(portal) {
        api.apply_network_policy(&ns, &np).await?;
    } else {
        api.delete_network_policy(&ns, &res_name).await?;
    }

    if let Some(sm) = build_admin_portal_service_monitor(portal) {
        if let Err(err) = api.apply_service_monitor(&ns, &res_name, &sm).await {
            api.emit_event(
                &obj_ref,
                K8sEventSpec::warning(
                    "ServiceMonitorApplyFailed",
                    "ReconcileServiceMonitor",
                    format!("Best-effort ServiceMonitor apply skipped: {err}"),
                ),
            )
            .await?;
        }
    } else {
        let _ = api.delete_service_monitor(&ns, &res_name).await;
    }

    let applied_dep = api
        .apply_deployment(&ns, &build_admin_portal_deployment(portal))
        .await?;

    let desired = portal.spec.replicas;
    let ready = applied_dep
        .status
        .as_ref()
        .and_then(|s| s.ready_replicas)
        .unwrap_or(0);
    let rollout_ready = is_deployment_rollout_ready(&applied_dep, desired);
    let rolling_out = is_deployment_rolling_out(&applied_dep, desired);

    let (phase, cond_status, cond_reason, cond_msg) = if rollout_ready {
        (
            AdminPortalPhase::Ready,
            "True",
            "AdminPortalReady",
            format!("{ready}/{desired} admin portal replicas ready"),
        )
    } else if !rolling_out
        && matches!(
            prev_phase,
            AdminPortalPhase::Ready | AdminPortalPhase::Degraded
        )
    {
        (
            AdminPortalPhase::Degraded,
            "False",
            "ReplicasNotReady",
            format!("{ready}/{desired} admin portal replicas ready"),
        )
    } else {
        let msg = if ready >= desired {
            format!("{ready}/{desired} admin portal replicas ready (waiting for Deployment rollout convergence)")
        } else {
            format!("{ready}/{desired} admin portal replicas ready")
        };
        (AdminPortalPhase::Provisioning, "False", "Provisioning", msg)
    };

    status.phase = phase;
    status.desired_replicas = desired;
    status.ready_replicas = ready;
    status.service_endpoint = Some(format!(
        "http://{res_name}.{ns}.svc.cluster.local:{ADMIN_PORTAL_HTTP_PORT}"
    ));
    status.metrics_endpoint = Some(format!(
        "http://{res_name}.{ns}.svc.cluster.local:{}",
        portal.spec.monitoring.metrics_port
    ));
    upsert_condition(
        &mut status.conditions,
        condition_at(
            CONDITION_READY,
            cond_status,
            cond_reason,
            cond_msg,
            gen,
            now,
        ),
    );

    api.update_admin_portal_status(portal, status).await?;

    if rollout_ready {
        Ok(ReconcileDecision::RequeueAfter(REQUEUE_STEADY_DRIFT))
    } else {
        Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL))
    }
}
