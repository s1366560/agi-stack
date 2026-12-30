//! Controller unit tests for `AgiStackAdminPortal` and `AgiStackCubeSandbox` (including Decision D-1).

use std::collections::BTreeMap;

use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use serde_json::json;

use crate::crd::{
    AdminPortalPhase, AgiStackAdminPortal, AgiStackAdminPortalSpec, AgiStackCubeSandbox,
    AgiStackCubeSandboxSpec, CubeSandboxPhase,
};

use super::cubesandbox::{EXTERNAL_COMPUTE_DESIRED_ANNOTATION, EXTERNAL_COMPUTE_READY_ANNOTATION};
use super::fake_k8s::FakeK8sApiPort;
use super::k8s_port::K8sEventType;
use super::tests::{t0, TEST_NS};
use super::{reconcile_admin_portal, reconcile_cubesandbox, ControllerConfig, ReconcileDecision};

fn sample_admin_portal(name: &str) -> AgiStackAdminPortal {
    let spec: AgiStackAdminPortalSpec = serde_json::from_value(json!({
        "image": {
            "repository": "ghcr.io/s1366560/agistack-admin",
            "tag": "0.2.0"
        },
        "replicas": 2,
        "auth": {
            "secretKeyRef": { "name": "admin-auth", "key": "secretKey" }
        },
        "database": {
            "urlSecretRef": { "name": "admin-pg", "key": "databaseUrl" }
        },
        "ingress": {
            "enabled": true,
            "className": "nginx",
            "hosts": ["admin.example.com"]
        },
        "monitoring": {
            "metricsPort": 9091,
            "serviceMonitor": true
        }
    }))
    .expect("valid admin portal spec");

    AgiStackAdminPortal {
        metadata: ObjectMeta {
            name: Some(name.into()),
            namespace: Some(TEST_NS.into()),
            uid: Some(format!("uid-portal-{name}")),
            generation: Some(1),
            ..Default::default()
        },
        spec,
        status: None,
    }
}

fn sample_cubesandbox_external(name: &str) -> AgiStackCubeSandbox {
    let spec: AgiStackCubeSandboxSpec = serde_json::from_value(json!({
        "mode": "External",
        "domain": "sandbox.example.com",
        "externalApiUrl": "https://cube.external.example.com",
        "apiKeySecretRef": { "name": "cube-key", "key": "apiKey" },
        "webhookReceiverUrl": "http://saas-admin-portal.agistack-test.svc.cluster.local:8080/admin/api/v1/webhooks/cubesandbox"
    }))
    .expect("valid external cubesandbox spec");

    AgiStackCubeSandbox {
        metadata: ObjectMeta {
            name: Some(name.into()),
            namespace: Some(TEST_NS.into()),
            uid: Some(format!("uid-cube-{name}")),
            generation: Some(1),
            annotations: Some(BTreeMap::from([
                (EXTERNAL_COMPUTE_READY_ANNOTATION.to_string(), "4".into()),
                (EXTERNAL_COMPUTE_DESIRED_ANNOTATION.to_string(), "4".into()),
            ])),
            ..Default::default()
        },
        spec,
        status: None,
    }
}

fn sample_cubesandbox_managed(name: &str, compute_enabled: bool) -> AgiStackCubeSandbox {
    let spec: AgiStackCubeSandboxSpec = serde_json::from_value(json!({
        "mode": "OperatorManaged",
        "domain": "cube.internal",
        "apiReplicas": 2,
        "computeEnabled": compute_enabled,
        "controlPlaneImages": {
            "api": "ghcr.io/cubesandbox/cube-api:v0.9.1",
            "master": "ghcr.io/cubesandbox/cube-master:v0.9.1",
            "proxy": "ghcr.io/cubesandbox/cube-proxy:v0.9.1"
        },
        "apiKeySecretRef": { "name": "cube-key", "key": "apiKey" },
        "networkPolicy": { "enabled": true }
    }))
    .expect("cubesandbox spec");

    AgiStackCubeSandbox {
        metadata: ObjectMeta {
            name: Some(name.into()),
            namespace: Some(TEST_NS.into()),
            uid: Some(format!("uid-cube-{name}")),
            generation: Some(1),
            ..Default::default()
        },
        spec,
        status: None,
    }
}

#[tokio::test]
async fn admin_portal_reconciles_provisioning_to_ready_and_cleans_up_disabled_resources() {
    let k8s = FakeK8sApiPort::new();
    let cfg = ControllerConfig::default();
    let clock = t0;

    let portal = k8s.put_admin_portal(sample_admin_portal("saas"));
    let dec1 = reconcile_admin_portal(&portal, &k8s, &cfg, &clock)
        .await
        .expect("initial reconcile");
    assert!(matches!(dec1, ReconcileDecision::RequeueAfter(_)));

    let res_name = "saas-admin-portal";
    assert!(k8s.deployment(TEST_NS, res_name).is_some());
    assert!(k8s.service(TEST_NS, res_name).is_some());
    assert!(k8s.ingress(TEST_NS, res_name).is_some());
    assert!(k8s.pdb(TEST_NS, res_name).is_some());
    assert!(k8s.network_policy(TEST_NS, res_name).is_some());
    assert!(k8s.service_monitor(TEST_NS, res_name).is_some());

    let p1 = k8s.admin_portal(TEST_NS, "saas").unwrap();
    let s1 = p1.status.as_ref().unwrap();
    assert_eq!(s1.phase, AdminPortalPhase::Provisioning);
    assert_eq!(s1.ready_replicas, 0);
    assert_eq!(s1.desired_replicas, 2);
    assert_eq!(
        s1.service_endpoint.as_deref(),
        Some("http://saas-admin-portal.agistack-test.svc.cluster.local:8080")
    );
    assert_eq!(
        s1.metrics_endpoint.as_deref(),
        Some("http://saas-admin-portal.agistack-test.svc.cluster.local:9091")
    );

    // Mark Deployment ready -> transitions to Ready.
    k8s.set_deployment_status(TEST_NS, res_name, 2, 2, 2);
    let _ = reconcile_admin_portal(&p1, &k8s, &cfg, &clock)
        .await
        .expect("ready reconcile");
    let p2 = k8s.admin_portal(TEST_NS, "saas").unwrap();
    let s2 = p2.status.as_ref().unwrap();
    assert_eq!(s2.phase, AdminPortalPhase::Ready);
    assert_eq!(s2.ready_replicas, 2);

    // Disabling ingress, networkPolicy, serviceMonitor, and scaling to 1 cleans up optional resources.
    let mut updated = p2;
    updated.spec.replicas = 1;
    updated.spec.ingress = None;
    updated.spec.network_policy = Some(crate::crd::AdminPortalNetworkPolicySpec {
        enabled: false,
        ..Default::default()
    });
    updated.spec.monitoring.service_monitor = false;
    let stored = k8s.put_admin_portal(updated);
    k8s.set_deployment_status(TEST_NS, res_name, 1, 1, 1);
    let _ = reconcile_admin_portal(&stored, &k8s, &cfg, &clock)
        .await
        .expect("cleanup reconcile");

    assert!(k8s.ingress(TEST_NS, res_name).is_none());
    assert!(k8s.pdb(TEST_NS, res_name).is_none());
    assert!(k8s.network_policy(TEST_NS, res_name).is_none());
    assert!(k8s.service_monitor(TEST_NS, res_name).is_none());
}

#[tokio::test]
async fn admin_portal_invalid_spec_sets_degraded_without_creating_workloads() {
    let k8s = FakeK8sApiPort::new();
    let cfg = ControllerConfig::default();
    let clock = t0;

    let mut bad = sample_admin_portal("bad-portal");
    bad.spec.monitoring.metrics_port = 8080;
    let stored = k8s.put_admin_portal(bad);

    let dec = reconcile_admin_portal(&stored, &k8s, &cfg, &clock)
        .await
        .expect("invalid spec handled cleanly");
    assert_eq!(dec, ReconcileDecision::AwaitChange);
    assert!(k8s.all_deployments(TEST_NS).is_empty());
    assert!(k8s.all_services(TEST_NS).is_empty());

    let after = k8s.admin_portal(TEST_NS, "bad-portal").unwrap();
    let st = after.status.as_ref().unwrap();
    assert_eq!(st.phase, AdminPortalPhase::Degraded);
    assert_eq!(st.conditions[0].reason, "InvalidSpec");
    assert!(k8s
        .events()
        .iter()
        .any(|e| e.event.event_type == K8sEventType::Warning && e.event.reason == "InvalidSpec"));
}

#[tokio::test]
async fn cubesandbox_external_registers_cleanly_with_zero_child_workloads() {
    let k8s = FakeK8sApiPort::new();
    let cfg = ControllerConfig::default();
    let clock = t0;

    let ext = k8s.put_cubesandbox(sample_cubesandbox_external("ext-cube"));
    let _ = reconcile_cubesandbox(&ext, &k8s, &cfg, &clock)
        .await
        .expect("external reconcile");

    assert!(k8s.all_deployments(TEST_NS).is_empty());
    assert!(k8s.all_services(TEST_NS).is_empty());

    let after = k8s.cubesandbox(TEST_NS, "ext-cube").unwrap();
    let st = after.status.as_ref().unwrap();
    assert_eq!(st.phase, CubeSandboxPhase::Ready);
    assert_eq!(
        st.api_endpoint.as_deref(),
        Some("https://cube.external.example.com")
    );
    assert_eq!(
        st.proxy_endpoint.as_deref(),
        Some("https://*.sandbox.example.com")
    );
    assert_eq!(st.compute_ready_nodes, 4);
    assert_eq!(st.compute_desired_nodes, 4);
    assert!(st.webhook_configured);
    assert_eq!(st.conditions[0].reason, "ExternalRegistered");
}

#[tokio::test]
async fn cubesandbox_operator_managed_compute_enabled_fails_closed_with_zero_workloads() {
    let k8s = FakeK8sApiPort::new();
    let cfg = ControllerConfig::default();
    let clock = t0;

    let forbidden = k8s.put_cubesandbox(sample_cubesandbox_managed("bad-compute", true));
    let dec = reconcile_cubesandbox(&forbidden, &k8s, &cfg, &clock)
        .await
        .expect("Decision D-1 rejection handled without retry loop");
    assert_eq!(dec, ReconcileDecision::AwaitChange);

    // CRITICAL D-1: ZERO child Deployments, Services, or NetworkPolicies created!
    assert!(k8s.all_deployments(TEST_NS).is_empty());
    assert!(k8s.all_services(TEST_NS).is_empty());
    assert!(k8s
        .network_policy(TEST_NS, "bad-compute-cubesandbox")
        .is_none());

    let after = k8s.cubesandbox(TEST_NS, "bad-compute").unwrap();
    let st = after.status.as_ref().unwrap();
    assert_eq!(st.phase, CubeSandboxPhase::Invalid);
    assert_eq!(st.conditions[0].status, "False");
    assert_eq!(st.conditions[0].reason, "ComputeNodesUnsupported");
    assert!(k8s.events().iter().any(|e| {
        e.event.event_type == K8sEventType::Warning && e.event.reason == "ComputeNodesUnsupported"
    }));
}

#[tokio::test]
async fn cubesandbox_operator_managed_stateless_transitions_provisioning_to_ready() {
    let k8s = FakeK8sApiPort::new();
    let cfg = ControllerConfig::default();
    let clock = t0;

    let cr = k8s.put_cubesandbox(sample_cubesandbox_managed("stateless-cube", false));
    let dec1 = reconcile_cubesandbox(&cr, &k8s, &cfg, &clock)
        .await
        .expect("initial stateless reconcile");
    assert!(matches!(dec1, ReconcileDecision::RequeueAfter(_)));

    assert_eq!(k8s.all_deployments(TEST_NS).len(), 3);
    assert_eq!(k8s.all_services(TEST_NS).len(), 3);
    assert!(k8s
        .network_policy(TEST_NS, "stateless-cube-cubesandbox")
        .is_some());

    let c1 = k8s.cubesandbox(TEST_NS, "stateless-cube").unwrap();
    let s1 = c1.status.as_ref().unwrap();
    assert_eq!(s1.phase, CubeSandboxPhase::Provisioning);
    assert_eq!(
        s1.api_endpoint.as_deref(),
        Some("http://stateless-cube-api.agistack-test.svc.cluster.local:3000")
    );
    assert_eq!(
        s1.proxy_endpoint.as_deref(),
        Some("http://stateless-cube-proxy.agistack-test.svc.cluster.local:8080")
    );

    // Partial readiness stays Provisioning.
    k8s.set_deployment_status(TEST_NS, "stateless-cube-api", 2, 2, 1);
    k8s.set_deployment_status(TEST_NS, "stateless-cube-master", 1, 1, 1);
    k8s.set_deployment_status(TEST_NS, "stateless-cube-proxy", 1, 1, 1);
    let _ = reconcile_cubesandbox(&c1, &k8s, &cfg, &clock)
        .await
        .expect("partial reconcile");
    let c2 = k8s.cubesandbox(TEST_NS, "stateless-cube").unwrap();
    assert_eq!(
        c2.status.as_ref().unwrap().phase,
        CubeSandboxPhase::Provisioning
    );

    // Full readiness transitions to Ready.
    k8s.set_deployment_status(TEST_NS, "stateless-cube-api", 2, 2, 2);
    let _ = reconcile_cubesandbox(&c2, &k8s, &cfg, &clock)
        .await
        .expect("ready reconcile");
    let c3 = k8s.cubesandbox(TEST_NS, "stateless-cube").unwrap();
    let s3 = c3.status.as_ref().unwrap();
    assert_eq!(s3.phase, CubeSandboxPhase::Ready);
    assert_eq!(s3.api_replicas_ready, 2);
    assert_eq!(s3.master_replicas_ready, 1);
    assert_eq!(s3.proxy_replicas_ready, 1);
    assert_eq!(s3.compute_ready_nodes, 0);
    assert_eq!(s3.compute_desired_nodes, 0);
}

#[tokio::test]
async fn cubesandbox_mode_switch_operator_managed_to_external_fails_closed_when_workloads_exist() {
    let k8s = FakeK8sApiPort::new();
    let cfg = ControllerConfig::default();
    let clock = t0;

    // 1. Reconcile OperatorManaged CR so child api/master/proxy Deployments exist.
    let managed = k8s.put_cubesandbox(sample_cubesandbox_managed("switch-cube", false));
    let _ = reconcile_cubesandbox(&managed, &k8s, &cfg, &clock)
        .await
        .expect("initial managed reconcile");
    assert_eq!(k8s.all_deployments(TEST_NS).len(), 3);

    // 2. Simulate an out-of-band spec switch to External while child Deployments still exist.
    let mut switched = k8s.cubesandbox(TEST_NS, "switch-cube").unwrap();
    switched.metadata.generation = Some(2);
    switched.spec.mode = crate::crd::CubeSandboxCrMode::External;
    switched.spec.external_api_url = Some("https://cube.external.example.com".into());
    let stored = k8s.put_cubesandbox(switched);

    let dec = reconcile_cubesandbox(&stored, &k8s, &cfg, &clock)
        .await
        .expect("mode switch rejected cleanly");
    assert_eq!(dec, ReconcileDecision::AwaitChange);

    let after = k8s.cubesandbox(TEST_NS, "switch-cube").unwrap();
    let st = after.status.as_ref().unwrap();
    assert_eq!(st.phase, CubeSandboxPhase::Invalid);
    assert_eq!(st.conditions[0].status, "False");
    assert_eq!(st.conditions[0].reason, "ModeSwitchOrphanedWorkloads");
    assert!(k8s.events().iter().any(|e| {
        e.event.event_type == K8sEventType::Warning
            && e.event.reason == "ModeSwitchOrphanedWorkloads"
    }));
}

#[tokio::test]
async fn cubesandbox_enabling_compute_on_existing_managed_cr_fails_closed_without_applying() {
    let k8s = FakeK8sApiPort::new();
    let cfg = ControllerConfig::default();
    let clock = t0;

    let initial = k8s.put_cubesandbox(sample_cubesandbox_managed("mutate-compute", false));
    let _ = reconcile_cubesandbox(&initial, &k8s, &cfg, &clock)
        .await
        .expect("initial stateless reconcile");
    let applied_before = k8s.applied_deployments().len();
    assert_eq!(applied_before, 3);

    // Flip computeEnabled false -> true on an existing CR.
    let mut mutated = k8s.cubesandbox(TEST_NS, "mutate-compute").unwrap();
    mutated.metadata.generation = Some(2);
    mutated.spec.compute_enabled = true;
    let stored = k8s.put_cubesandbox(mutated);

    let dec = reconcile_cubesandbox(&stored, &k8s, &cfg, &clock)
        .await
        .expect("compute toggle rejected cleanly");
    assert_eq!(dec, ReconcileDecision::AwaitChange);
    assert_eq!(
        k8s.applied_deployments().len(),
        applied_before,
        "must not apply any workloads after computeEnabled flips to true"
    );

    let after = k8s.cubesandbox(TEST_NS, "mutate-compute").unwrap();
    let st = after.status.as_ref().unwrap();
    assert_eq!(st.phase, CubeSandboxPhase::Invalid);
    assert_eq!(st.conditions[0].status, "False");
    assert_eq!(st.conditions[0].reason, "ComputeNodesUnsupported");
    assert!(k8s.events().iter().any(|e| {
        e.event.event_type == K8sEventType::Warning && e.event.reason == "ComputeNodesUnsupported"
    }));
}

#[tokio::test]
async fn admin_portal_waits_for_full_deployment_rollout_convergence() {
    use super::cluster::{REQUEUE_POLL, REQUEUE_STEADY_DRIFT};
    use k8s_openapi::api::apps::v1::DeploymentStatus;

    let k8s = FakeK8sApiPort::new();
    let cfg = ControllerConfig::default();
    let clock = t0;
    let res_name = "rollout-portal-admin-portal";

    // Bring portal to initial Ready.
    let portal = k8s.put_admin_portal(sample_admin_portal("rollout-portal"));
    let _ = reconcile_admin_portal(&portal, &k8s, &cfg, &clock)
        .await
        .expect("initial reconcile");
    k8s.set_deployment_status(TEST_NS, res_name, 2, 2, 2);
    let p1 = k8s.admin_portal(TEST_NS, "rollout-portal").unwrap();
    let dec_ready = reconcile_admin_portal(&p1, &k8s, &cfg, &clock)
        .await
        .expect("ready reconcile");
    assert_eq!(
        dec_ready,
        ReconcileDecision::RequeueAfter(REQUEUE_STEADY_DRIFT)
    );
    assert_eq!(
        k8s.admin_portal(TEST_NS, "rollout-portal")
            .unwrap()
            .status
            .unwrap()
            .phase,
        AdminPortalPhase::Ready
    );

    // 1. Trigger image update -> Deployment generation bumps to 2 while observed_generation stays 1.
    let mut updated = k8s.admin_portal(TEST_NS, "rollout-portal").unwrap();
    updated.metadata.generation = Some(2);
    updated.spec.image.tag = "0.2.1".into();
    let stored = k8s.put_admin_portal(updated);
    let dec_stale = reconcile_admin_portal(&stored, &k8s, &cfg, &clock)
        .await
        .expect("stale observedGeneration reconcile");
    assert_eq!(dec_stale, ReconcileDecision::RequeueAfter(REQUEUE_POLL));
    let st_stale = k8s
        .admin_portal(TEST_NS, "rollout-portal")
        .unwrap()
        .status
        .unwrap();
    assert_eq!(st_stale.phase, AdminPortalPhase::Provisioning);
    assert_eq!(st_stale.conditions[0].status, "False");

    // 2. Broken maxSurge=1 rollout: observed_generation=2, ready=2, but unavailable_replicas=1 & updated=1.
    k8s.set_deployment_raw_status(
        TEST_NS,
        res_name,
        DeploymentStatus {
            observed_generation: Some(2),
            replicas: Some(3),
            updated_replicas: Some(1),
            ready_replicas: Some(2),
            available_replicas: Some(2),
            unavailable_replicas: Some(1),
            ..Default::default()
        },
    );
    let p_rolling = k8s.admin_portal(TEST_NS, "rollout-portal").unwrap();
    let dec_broken = reconcile_admin_portal(&p_rolling, &k8s, &cfg, &clock)
        .await
        .expect("broken surge rollout reconcile");
    assert_eq!(dec_broken, ReconcileDecision::RequeueAfter(REQUEUE_POLL));
    let st_broken = k8s
        .admin_portal(TEST_NS, "rollout-portal")
        .unwrap()
        .status
        .unwrap();
    assert_eq!(st_broken.phase, AdminPortalPhase::Provisioning);
    assert_eq!(st_broken.conditions[0].status, "False");

    // 3. Full convergence on generation 2 transitions back to Ready.
    k8s.set_deployment_status(TEST_NS, res_name, 2, 2, 2);
    let p_conv = k8s.admin_portal(TEST_NS, "rollout-portal").unwrap();
    let dec_conv = reconcile_admin_portal(&p_conv, &k8s, &cfg, &clock)
        .await
        .expect("converged reconcile");
    assert_eq!(
        dec_conv,
        ReconcileDecision::RequeueAfter(REQUEUE_STEADY_DRIFT)
    );
    let st_conv = k8s
        .admin_portal(TEST_NS, "rollout-portal")
        .unwrap()
        .status
        .unwrap();
    assert_eq!(st_conv.phase, AdminPortalPhase::Ready);
    assert_eq!(st_conv.conditions[0].status, "True");
}

#[tokio::test]
async fn cubesandbox_waits_for_full_deployment_rollout_convergence() {
    use super::cluster::{REQUEUE_POLL, REQUEUE_STEADY_DRIFT};
    use k8s_openapi::api::apps::v1::DeploymentStatus;

    let k8s = FakeK8sApiPort::new();
    let cfg = ControllerConfig::default();
    let clock = t0;

    // Bring stateless control plane to initial Ready.
    let cr = k8s.put_cubesandbox(sample_cubesandbox_managed("rollout-cube", false));
    let _ = reconcile_cubesandbox(&cr, &k8s, &cfg, &clock)
        .await
        .expect("initial reconcile");
    k8s.set_deployment_status(TEST_NS, "rollout-cube-api", 2, 2, 2);
    k8s.set_deployment_status(TEST_NS, "rollout-cube-master", 1, 1, 1);
    k8s.set_deployment_status(TEST_NS, "rollout-cube-proxy", 1, 1, 1);
    let c1 = k8s.cubesandbox(TEST_NS, "rollout-cube").unwrap();
    let dec_ready = reconcile_cubesandbox(&c1, &k8s, &cfg, &clock)
        .await
        .expect("ready reconcile");
    assert_eq!(
        dec_ready,
        ReconcileDecision::RequeueAfter(REQUEUE_STEADY_DRIFT)
    );
    assert_eq!(
        k8s.cubesandbox(TEST_NS, "rollout-cube")
            .unwrap()
            .status
            .unwrap()
            .phase,
        CubeSandboxPhase::Ready
    );

    // 1. Update cube-api image -> api Deployment generation bumps to 2 while observed_generation stays 1.
    let mut updated = k8s.cubesandbox(TEST_NS, "rollout-cube").unwrap();
    updated.metadata.generation = Some(2);
    updated.spec.control_plane_images.as_mut().unwrap().api =
        "ghcr.io/cubesandbox/cube-api:v0.9.2".into();
    let stored = k8s.put_cubesandbox(updated);
    let dec_stale = reconcile_cubesandbox(&stored, &k8s, &cfg, &clock)
        .await
        .expect("stale observedGeneration reconcile");
    assert_eq!(dec_stale, ReconcileDecision::RequeueAfter(REQUEUE_POLL));
    let st_stale = k8s
        .cubesandbox(TEST_NS, "rollout-cube")
        .unwrap()
        .status
        .unwrap();
    assert_eq!(st_stale.phase, CubeSandboxPhase::Provisioning);
    assert_eq!(st_stale.conditions[0].status, "False");

    // 2. Broken maxSurge=1 rollout on cube-api: ready=2, but unavailable_replicas=1 & replicas=3.
    k8s.set_deployment_raw_status(
        TEST_NS,
        "rollout-cube-api",
        DeploymentStatus {
            observed_generation: Some(2),
            replicas: Some(3),
            updated_replicas: Some(1),
            ready_replicas: Some(2),
            available_replicas: Some(2),
            unavailable_replicas: Some(1),
            ..Default::default()
        },
    );
    let c_rolling = k8s.cubesandbox(TEST_NS, "rollout-cube").unwrap();
    let dec_broken = reconcile_cubesandbox(&c_rolling, &k8s, &cfg, &clock)
        .await
        .expect("broken surge rollout reconcile");
    assert_eq!(dec_broken, ReconcileDecision::RequeueAfter(REQUEUE_POLL));
    let st_broken = k8s
        .cubesandbox(TEST_NS, "rollout-cube")
        .unwrap()
        .status
        .unwrap();
    assert_eq!(st_broken.phase, CubeSandboxPhase::Provisioning);
    assert_eq!(st_broken.conditions[0].status, "False");

    // 3. Full convergence on generation 2 transitions back to Ready.
    k8s.set_deployment_status(TEST_NS, "rollout-cube-api", 2, 2, 2);
    let c_conv = k8s.cubesandbox(TEST_NS, "rollout-cube").unwrap();
    let dec_conv = reconcile_cubesandbox(&c_conv, &k8s, &cfg, &clock)
        .await
        .expect("converged reconcile");
    assert_eq!(
        dec_conv,
        ReconcileDecision::RequeueAfter(REQUEUE_STEADY_DRIFT)
    );
    let st_conv = k8s
        .cubesandbox(TEST_NS, "rollout-cube")
        .unwrap()
        .status
        .unwrap();
    assert_eq!(st_conv.phase, CubeSandboxPhase::Ready);
    assert_eq!(st_conv.conditions[0].status, "True");
}
