//! Unit tests for `AgiStackAdminPortal` and `AgiStackCubeSandbox` Kubernetes resource builders.

use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use serde_json::json;

use super::tests::{assert_env_secret_ref, assert_env_value, assert_hardened_security_context};
use super::*;
use crate::crd::{
    AgiStackAdminPortal, AgiStackAdminPortalSpec, AgiStackCubeSandbox, AgiStackCubeSandboxSpec,
};

fn base_admin_portal() -> AgiStackAdminPortal {
    let spec: AgiStackAdminPortalSpec = serde_json::from_value(json!({
        "image": {
            "repository": "ghcr.io/s1366560/agistack-admin",
            "tag": "0.2.0",
            "pullPolicy": "IfNotPresent",
            "pullSecrets": ["ghcr-creds"]
        },
        "replicas": 2,
        "auth": {
            "secretKeyRef": { "name": "admin-auth", "key": "secretKey" },
            "vaultMasterKeyRef": { "name": "admin-auth", "key": "vaultMasterKey" },
            "bootstrapAdminEmail": "ops@example.com",
            "bootstrapAdminPasswordSecretRef": { "name": "admin-auth", "key": "bootstrapPassword" }
        },
        "database": {
            "urlSecretRef": { "name": "admin-pg", "key": "databaseUrl" },
            "projectId": "saas-prod",
            "maxConnections": 16
        },
        "operatorControl": {
            "enabled": true,
            "watchNamespace": "agistack-prod",
            "operatorMetricsUrl": "http://agistack-operator.agistack-system.svc.cluster.local:8081/metrics"
        },
        "ingress": {
            "enabled": true,
            "className": "nginx",
            "hosts": ["admin.example.com"],
            "tls": [{ "hosts": ["admin.example.com"], "secretName": "admin-tls" }]
        },
        "monitoring": {
            "metricsPort": 9091,
            "serviceMonitor": true
        }
    }))
    .expect("valid admin portal spec");

    AgiStackAdminPortal {
        metadata: ObjectMeta {
            name: Some("saas-portal".into()),
            namespace: Some("agistack-admin".into()),
            uid: Some("uid-portal-1".into()),
            ..Default::default()
        },
        spec,
        status: None,
    }
}

fn base_managed_cubesandbox() -> AgiStackCubeSandbox {
    let spec: AgiStackCubeSandboxSpec = serde_json::from_value(json!({
        "mode": "OperatorManaged",
        "domain": "cube.internal",
        "apiReplicas": 2,
        "computeEnabled": false,
        "controlPlaneImages": {
            "api": "ghcr.io/cubesandbox/cube-api:v0.9.1",
            "master": "ghcr.io/cubesandbox/cube-master:v0.9.1",
            "proxy": "ghcr.io/cubesandbox/cube-proxy:v0.9.1",
            "pullPolicy": "IfNotPresent"
        },
        "apiKeySecretRef": { "name": "cube-secret", "key": "apiKey" },
        "databaseUrlSecretRef": { "name": "cube-pg", "key": "databaseUrl" },
        "webhookReceiverUrl": "http://saas-portal-admin-portal.agistack-admin.svc.cluster.local:8080/admin/api/v1/webhooks/cubesandbox",
        "networkPolicy": {
            "enabled": true
        }
    }))
    .expect("valid managed cubesandbox spec");

    AgiStackCubeSandbox {
        metadata: ObjectMeta {
            name: Some("prod-cube".into()),
            namespace: Some("sandbox-system".into()),
            uid: Some("uid-cube-1".into()),
            ..Default::default()
        },
        spec,
        status: None,
    }
}

#[test]
fn admin_portal_builder_enforces_hardened_non_root_sa_and_secret_env_refs() {
    let mut portal = base_admin_portal();

    // Without explicit serviceAccountName, automountServiceAccountToken MUST be false!
    let dep = build_admin_portal_deployment(&portal);
    assert_eq!(
        dep.metadata.name.as_deref(),
        Some("saas-portal-admin-portal")
    );
    assert_eq!(
        dep.metadata.owner_references.as_ref().map(Vec::len),
        Some(1)
    );
    let pod_spec = dep.spec.as_ref().unwrap().template.spec.as_ref().unwrap();
    assert_eq!(pod_spec.automount_service_account_token, Some(false));
    assert_eq!(pod_spec.service_account_name, None);
    let pod_sc = pod_spec.security_context.as_ref().unwrap();
    assert_eq!(pod_sc.run_as_non_root, Some(true));
    assert_eq!(pod_sc.run_as_user, Some(10001));
    assert_eq!(pod_sc.fs_group, Some(10001));

    let ctr = &pod_spec.containers[0];
    let ctr_sc = ctr.security_context.as_ref().unwrap();
    assert_hardened_security_context(ctr_sc, "admin-portal");
    assert_eq!(ctr_sc.read_only_root_filesystem, Some(true));
    assert!(ctr.args.is_none(), "no CLI secret args");
    assert_env_secret_ref(ctr, "SECRET_KEY", "admin-auth", "secretKey");
    assert_env_secret_ref(ctr, "DATABASE_URL", "admin-pg", "databaseUrl");
    assert_env_secret_ref(
        ctr,
        "AGISTACK_VAULT_MASTER_KEY",
        "admin-auth",
        "vaultMasterKey",
    );
    assert_env_value(ctr, "AGISTACK_ADMIN_BIND", "0.0.0.0:8080");
    assert_env_value(ctr, "AGISTACK_ADMIN_METRICS_BIND", "0.0.0.0:9091");
    assert_env_value(ctr, "AGISTACK_PG_PROJECT_ID", "saas-prod");
    assert_env_value(ctr, "AGISTACK_OPERATOR_WATCH_NAMESPACE", "agistack-prod");

    // With explicit non-default serviceAccountName + operatorControl.enabled=true -> mounts explicit SA.
    portal.spec.operator_control.service_account_name = Some("agistack-admin-portal-sa".into());
    let dep_sa = build_admin_portal_deployment(&portal);
    let pod_sa = dep_sa
        .spec
        .as_ref()
        .unwrap()
        .template
        .spec
        .as_ref()
        .unwrap();
    assert_eq!(pod_sa.automount_service_account_token, Some(true));
    assert_eq!(
        pod_sa.service_account_name.as_deref(),
        Some("agistack-admin-portal-sa")
    );

    // Service exposes 8080 + 9091; Ingress strictly exposes 8080 (never metrics 9091).
    let svc = build_admin_portal_service(&portal);
    let ports = svc.spec.as_ref().unwrap().ports.as_ref().unwrap();
    assert_eq!(ports.len(), 2);
    assert_eq!(ports[0].port, 8080);
    assert_eq!(ports[1].port, 9091);

    let ing = build_admin_portal_ingress(&portal).expect("ingress enabled");
    let ing_json = serde_json::to_string(&ing).unwrap();
    assert!(ing_json.contains("\"number\":8080"));
    assert!(!ing_json.contains("9091"));
    assert!(ing_json.contains("ssl-redirect"));

    // PDB enabled for replicas >= 2, NetworkPolicy enabled by default, ServiceMonitor opt-in.
    assert!(build_admin_portal_pdb(&portal).is_some());
    let np = build_admin_portal_network_policy(&portal).expect("default network policy enabled");
    let np_json = serde_json::to_string(&np).unwrap();
    assert!(np_json.contains("kube-dns"));
    assert!(np_json.contains("9090"));
    assert!(np_json.contains("8081"));
    let sm = build_admin_portal_service_monitor(&portal).expect("service monitor opt-in");
    assert_eq!(sm["kind"], "ServiceMonitor");
    assert_eq!(sm["spec"]["endpoints"][0]["port"], "metrics");
}

#[test]
fn cubesandbox_builder_emits_only_stateless_hardened_workloads_and_rejects_compute() {
    let mut cr = base_managed_cubesandbox();
    let cp = build_cubesandbox_control_plane(&cr).expect("stateless control plane builds");

    for (label, dep, expected_name, expected_port, expected_replicas) in [
        ("api", &cp.api_deployment, "prod-cube-api", 3000, 2),
        ("master", &cp.master_deployment, "prod-cube-master", 8081, 1),
        ("proxy", &cp.proxy_deployment, "prod-cube-proxy", 8080, 1),
    ] {
        assert_eq!(dep.metadata.name.as_deref(), Some(expected_name), "{label}");
        assert_eq!(
            dep.metadata.owner_references.as_ref().map(Vec::len),
            Some(1)
        );
        assert_eq!(dep.spec.as_ref().unwrap().replicas, Some(expected_replicas));
        let pod_spec = dep.spec.as_ref().unwrap().template.spec.as_ref().unwrap();
        assert_eq!(pod_spec.automount_service_account_token, Some(false));
        let ctr = &pod_spec.containers[0];
        let sc = ctr.security_context.as_ref().unwrap();
        assert_hardened_security_context(sc, label);
        assert_eq!(sc.read_only_root_filesystem, Some(true));
        assert_eq!(ctr.ports.as_ref().unwrap()[0].container_port, expected_port);
        assert_env_secret_ref(ctr, "CUBE_API_KEY", "cube-secret", "apiKey");
        let serialized = serde_json::to_string(dep).unwrap();
        assert!(!serialized.contains("hostPath"));
        assert!(!serialized.contains("SYS_ADMIN"));
        assert!(!serialized.contains("\"privileged\":true"));
    }

    assert_eq!(
        cp.api_service.metadata.name.as_deref(),
        Some("prod-cube-api")
    );
    assert_eq!(
        cp.master_service.metadata.name.as_deref(),
        Some("prod-cube-master")
    );
    assert_eq!(
        cp.proxy_service.metadata.name.as_deref(),
        Some("prod-cube-proxy")
    );
    assert!(build_cubesandbox_network_policy(&cr).is_some());

    // Decision D-1 defense-in-depth at builder layer: computeEnabled=true fails closed!
    cr.spec.compute_enabled = true;
    assert!(build_cubesandbox_control_plane(&cr).is_err());
    assert!(build_cubesandbox_network_policy(&cr).is_none());
}
