//! Reconciler state machine for `AgiStackCubeSandbox`.
//!
//! Enforces Decision D-1 fail-closed: rejects `mode == OperatorManaged && computeEnabled == true`
//! with `phase = Invalid`, `Ready = False (ComputeNodesUnsupported)`, a Warning Event, and ZERO
//! child resources created.

use chrono::{DateTime, Utc};
use kube::{Resource, ResourceExt};

use crate::builders::{
    build_cubesandbox_control_plane, build_cubesandbox_network_policy, cubesandbox_component_name,
    cubesandbox_network_policy_name, CubeSandboxComponent, CUBESANDBOX_API_PORT,
    CUBESANDBOX_PROXY_PORT,
};
use crate::crd::{
    upsert_condition, AgiStackCubeSandbox, AgiStackCubeSandboxStatus, CubeSandboxCrMode,
    CubeSandboxPhase, COMPUTE_NODES_UNSUPPORTED_MESSAGE,
};

use super::cluster::{CONDITION_READY, REQUEUE_POLL, REQUEUE_STEADY_DRIFT};
use super::{
    condition_at, is_deployment_rolling_out, is_deployment_rollout_ready, ControllerConfig,
    ControllerError, K8sApiPort, K8sEventSpec, ReconcileDecision,
};

/// Optional read-only metadata annotation reporting external CubeSandbox ready compute nodes.
pub const EXTERNAL_COMPUTE_READY_ANNOTATION: &str = "agistack.io/compute-ready-nodes";
/// Optional read-only metadata annotation reporting external CubeSandbox desired compute nodes.
pub const EXTERNAL_COMPUTE_DESIRED_ANNOTATION: &str = "agistack.io/compute-desired-nodes";

fn parse_non_negative_annotation(cs: &AgiStackCubeSandbox, key: &str) -> i32 {
    cs.metadata
        .annotations
        .as_ref()
        .and_then(|anns| anns.get(key))
        .and_then(|raw| raw.trim().parse::<i32>().ok())
        .filter(|&v| v >= 0)
        .unwrap_or(0)
}

/// Reconcile an `AgiStackCubeSandbox` CR.
pub async fn reconcile_cubesandbox(
    cs: &AgiStackCubeSandbox,
    api: &dyn K8sApiPort,
    _config: &ControllerConfig,
    clock: &(dyn Fn() -> DateTime<Utc> + Sync),
) -> Result<ReconcileDecision, ControllerError> {
    if cs.metadata.deletion_timestamp.is_some() {
        return Ok(ReconcileDecision::AwaitChange);
    }

    let ns = cs.namespace().unwrap_or_else(|| "default".to_string());
    let gen = cs.metadata.generation;
    let obj_ref = cs.object_ref(&());
    let now = clock();

    let mut status: AgiStackCubeSandboxStatus = cs.status.clone().unwrap_or_default();
    let prev_phase = status.phase;
    status.observed_generation = gen;

    // 1. Fail-closed Decision D-1 rejection BEFORE creating any child resources.
    if cs.spec.is_unsupported_compute_config() {
        status.phase = CubeSandboxPhase::Invalid;
        status.api_replicas_ready = 0;
        status.master_replicas_ready = 0;
        status.proxy_replicas_ready = 0;
        status.compute_ready_nodes = 0;
        status.compute_desired_nodes = 0;
        upsert_condition(
            &mut status.conditions,
            condition_at(
                CONDITION_READY,
                "False",
                "ComputeNodesUnsupported",
                COMPUTE_NODES_UNSUPPORTED_MESSAGE,
                gen,
                now,
            ),
        );
        api.emit_event(
            &obj_ref,
            K8sEventSpec::warning(
                "ComputeNodesUnsupported",
                "ValidateSpec",
                COMPUTE_NODES_UNSUPPORTED_MESSAGE,
            ),
        )
        .await?;
        api.update_cubesandbox_status(cs, status).await?;
        return Ok(ReconcileDecision::AwaitChange);
    }

    // 2. General fail-closed spec validation BEFORE creating any child resources.
    if let Err(err) = cs.spec.validate() {
        status.phase = CubeSandboxPhase::Invalid;
        upsert_condition(
            &mut status.conditions,
            condition_at(CONDITION_READY, "False", "InvalidSpec", &err, gen, now),
        );
        api.emit_event(
            &obj_ref,
            K8sEventSpec::warning("InvalidSpec", "ValidateSpec", err),
        )
        .await?;
        api.update_cubesandbox_status(cs, status).await?;
        return Ok(ReconcileDecision::AwaitChange);
    }

    let webhook_configured = cs
        .spec
        .webhook_receiver_url
        .as_deref()
        .is_some_and(|u| !u.trim().is_empty());

    match cs.spec.mode {
        CubeSandboxCrMode::External => {
            // Defense-in-depth against mode switches bypassing CRD CEL transition validation:
            // never report External Ready if OperatorManaged child Deployments still exist.
            let mut orphaned = Vec::new();
            for comp in [
                CubeSandboxComponent::Api,
                CubeSandboxComponent::Master,
                CubeSandboxComponent::Proxy,
            ] {
                let dep_name = cubesandbox_component_name(cs, comp);
                if api.get_deployment(&ns, &dep_name).await?.is_some() {
                    orphaned.push(dep_name);
                }
            }
            if !orphaned.is_empty() {
                let msg = format!(
                    "Cannot reconcile External mode while OperatorManaged control-plane Deployments still exist ({}); delete and recreate the AgiStackCubeSandbox CR to switch modes",
                    orphaned.join(", ")
                );
                status.phase = CubeSandboxPhase::Invalid;
                status.api_replicas_ready = 0;
                status.master_replicas_ready = 0;
                status.proxy_replicas_ready = 0;
                status.compute_ready_nodes = 0;
                status.compute_desired_nodes = 0;
                upsert_condition(
                    &mut status.conditions,
                    condition_at(
                        CONDITION_READY,
                        "False",
                        "ModeSwitchOrphanedWorkloads",
                        &msg,
                        gen,
                        now,
                    ),
                );
                api.emit_event(
                    &obj_ref,
                    K8sEventSpec::warning(
                        "ModeSwitchOrphanedWorkloads",
                        "ValidateModeTransition",
                        msg,
                    ),
                )
                .await?;
                api.update_cubesandbox_status(cs, status).await?;
                return Ok(ReconcileDecision::AwaitChange);
            }

            let api_endpoint = cs
                .spec
                .external_api_url
                .as_deref()
                .map(|u| u.trim().to_string());
            let proxy_endpoint = Some(format!("https://*.{}", cs.spec.domain.trim()));

            status.phase = CubeSandboxPhase::Ready;
            status.api_endpoint = api_endpoint.clone();
            status.proxy_endpoint = proxy_endpoint;
            status.api_replicas_ready = 0;
            status.master_replicas_ready = 0;
            status.proxy_replicas_ready = 0;
            status.compute_ready_nodes =
                parse_non_negative_annotation(cs, EXTERNAL_COMPUTE_READY_ANNOTATION);
            status.compute_desired_nodes =
                parse_non_negative_annotation(cs, EXTERNAL_COMPUTE_DESIRED_ANNOTATION);
            status.webhook_configured = webhook_configured;
            upsert_condition(
                &mut status.conditions,
                condition_at(
                    CONDITION_READY,
                    "True",
                    "ExternalRegistered",
                    format!(
                        "External CubeSandbox registered at {}",
                        api_endpoint.as_deref().unwrap_or("<unset>")
                    ),
                    gen,
                    now,
                ),
            );
            api.update_cubesandbox_status(cs, status).await?;
            Ok(ReconcileDecision::RequeueAfter(REQUEUE_STEADY_DRIFT))
        }
        CubeSandboxCrMode::OperatorManaged => {
            let cp = match build_cubesandbox_control_plane(cs) {
                Ok(cp) => cp,
                Err(err) => {
                    status.phase = CubeSandboxPhase::Invalid;
                    upsert_condition(
                        &mut status.conditions,
                        condition_at(CONDITION_READY, "False", "InvalidSpec", &err, gen, now),
                    );
                    api.emit_event(
                        &obj_ref,
                        K8sEventSpec::warning("InvalidSpec", "BuildControlPlane", err),
                    )
                    .await?;
                    api.update_cubesandbox_status(cs, status).await?;
                    return Ok(ReconcileDecision::AwaitChange);
                }
            };

            api.apply_service(&ns, &cp.api_service).await?;
            api.apply_service(&ns, &cp.master_service).await?;
            api.apply_service(&ns, &cp.proxy_service).await?;

            let api_dep = api.apply_deployment(&ns, &cp.api_deployment).await?;
            let master_dep = api.apply_deployment(&ns, &cp.master_deployment).await?;
            let proxy_dep = api.apply_deployment(&ns, &cp.proxy_deployment).await?;

            if let Some(np) = build_cubesandbox_network_policy(cs) {
                api.apply_network_policy(&ns, &np).await?;
            } else {
                api.delete_network_policy(&ns, &cubesandbox_network_policy_name(cs))
                    .await?;
            }

            let api_ready = api_dep
                .status
                .as_ref()
                .and_then(|s| s.ready_replicas)
                .unwrap_or(0);
            let master_ready = master_dep
                .status
                .as_ref()
                .and_then(|s| s.ready_replicas)
                .unwrap_or(0);
            let proxy_ready = proxy_dep
                .status
                .as_ref()
                .and_then(|s| s.ready_replicas)
                .unwrap_or(0);

            let desired_api = cs.spec.api_replicas;
            let all_ready = is_deployment_rollout_ready(&api_dep, desired_api)
                && is_deployment_rollout_ready(&master_dep, 1)
                && is_deployment_rollout_ready(&proxy_dep, 1);
            let any_rolling_out = is_deployment_rolling_out(&api_dep, desired_api)
                || is_deployment_rolling_out(&master_dep, 1)
                || is_deployment_rolling_out(&proxy_dep, 1);
            let (phase, cond_status, cond_reason, cond_msg) = if all_ready {
                (
                    CubeSandboxPhase::Ready,
                    "True",
                    "ControlPlaneReady",
                    format!(
                        "stateless control plane readiness: api {api_ready}/{desired_api}, master {master_ready}/1, proxy {proxy_ready}/1"
                    ),
                )
            } else if !any_rolling_out
                && matches!(
                    prev_phase,
                    CubeSandboxPhase::Ready | CubeSandboxPhase::Degraded
                )
            {
                (
                    CubeSandboxPhase::Degraded,
                    "False",
                    "ControlPlaneNotReady",
                    format!(
                        "stateless control plane readiness: api {api_ready}/{desired_api}, master {master_ready}/1, proxy {proxy_ready}/1"
                    ),
                )
            } else {
                let suffix = if api_ready >= desired_api && master_ready >= 1 && proxy_ready >= 1 {
                    " (waiting for Deployment rollout convergence)"
                } else {
                    ""
                };
                (
                    CubeSandboxPhase::Provisioning,
                    "False",
                    "ControlPlaneProvisioning",
                    format!(
                        "stateless control plane readiness: api {api_ready}/{desired_api}, master {master_ready}/1, proxy {proxy_ready}/1{suffix}"
                    ),
                )
            };

            let api_svc_name = cubesandbox_component_name(cs, CubeSandboxComponent::Api);
            let proxy_svc_name = cubesandbox_component_name(cs, CubeSandboxComponent::Proxy);

            status.phase = phase;
            status.api_endpoint = Some(format!(
                "http://{api_svc_name}.{ns}.svc.cluster.local:{CUBESANDBOX_API_PORT}"
            ));
            status.proxy_endpoint = Some(format!(
                "http://{proxy_svc_name}.{ns}.svc.cluster.local:{CUBESANDBOX_PROXY_PORT}"
            ));
            status.api_replicas_ready = api_ready;
            status.master_replicas_ready = master_ready;
            status.proxy_replicas_ready = proxy_ready;
            status.compute_ready_nodes = 0;
            status.compute_desired_nodes = 0;
            status.webhook_configured = webhook_configured;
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

            api.update_cubesandbox_status(cs, status).await?;

            if all_ready {
                Ok(ReconcileDecision::RequeueAfter(REQUEUE_STEADY_DRIFT))
            } else {
                Ok(ReconcileDecision::RequeueAfter(REQUEUE_POLL))
            }
        }
    }
}
