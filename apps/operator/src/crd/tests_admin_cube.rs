//! Unit tests for `AgiStackAdminPortal` and `AgiStackCubeSandbox` CRDs, CEL rules, and Decision D-1.

use serde_json::json;

use super::*;

fn minimal_admin_portal_spec_json() -> serde_json::Value {
    json!({
        "image": {
            "repository": "ghcr.io/s1366560/agistack-admin",
            "tag": "0.2.0"
        },
        "auth": {
            "secretKeyRef": { "name": "admin-auth", "key": "secretKey" }
        },
        "database": {
            "urlSecretRef": { "name": "admin-pg", "key": "databaseUrl" }
        }
    })
}

#[test]
fn admin_portal_spec_defaults_validation_and_cel_rules() {
    let spec: AgiStackAdminPortalSpec = serde_json::from_value(minimal_admin_portal_spec_json())
        .expect("minimal admin portal spec must deserialize");

    assert_eq!(spec.replicas, 2);
    assert!(spec.web_image.is_none());
    assert!(spec.operator_control.enabled);
    assert!(spec.operator_control.service_account_name.is_none());
    assert_eq!(spec.monitoring.metrics_port, 9091);
    assert!(!spec.monitoring.service_monitor);
    assert_eq!(spec.pod.termination_grace_period_seconds, 30);
    assert!(spec.validate().is_ok());

    // Reject replicas out of 1..=20 range.
    for bad_replicas in [0, -1, 21] {
        let mut bad = spec.clone();
        bad.replicas = bad_replicas;
        assert!(
            bad.validate().is_err(),
            "replicas={bad_replicas} must fail validation"
        );
    }

    // Reject metricsPort colliding with 8080 or outside 1024..=65535.
    for bad_port in [0, 80, 1023, 8080, 65536] {
        let mut bad = spec.clone();
        bad.monitoring.metrics_port = bad_port;
        assert!(
            bad.validate().is_err(),
            "metricsPort={bad_port} must fail validation"
        );
    }

    // Reject default ServiceAccount name on operatorControl.
    let mut bad_sa = spec.clone();
    bad_sa.operator_control.service_account_name = Some("default".into());
    assert!(bad_sa.validate().is_err());

    let mut good_sa = spec.clone();
    good_sa.operator_control.service_account_name = Some("agistack-admin-portal".into());
    good_sa.operator_control.operator_metrics_url =
        Some("http://agistack-operator.agistack-system.svc.cluster.local:8081/metrics".into());
    assert!(good_sa.validate().is_ok());

    // Reject invalid operatorMetricsUrl scheme.
    let mut bad_url = spec.clone();
    bad_url.operator_control.operator_metrics_url = Some("ftp://operator:8081".into());
    assert!(bad_url.validate().is_err());

    // Reject empty SecretKeyRef.
    let mut bad_secret = spec.clone();
    bad_secret.auth.secret_key_ref.name = "  ".into();
    assert!(bad_secret.validate().is_err());

    // Reject invalid webImage without tag or digest.
    let mut bad_web = spec;
    bad_web.web_image = Some(ImageSpec {
        repository: "ghcr.io/s1366560/agistack-admin-web".into(),
        tag: "".into(),
        digest: None,
        pull_policy: None,
        pull_secrets: Vec::new(),
    });
    assert!(bad_web.validate().is_err());

    // Verify generated CRD embeds CEL rules and shortName `agiap`.
    let crd_json = serde_json::to_string(&AgiStackAdminPortal::crd()).expect("serialize CRD");
    assert!(crd_json.contains("self.replicas >= 1 && self.replicas <= 20"));
    assert!(crd_json.contains(
        "self.metricsPort >= 1024 && self.metricsPort <= 65535 && self.metricsPort != 8080"
    ));
    assert!(crd_json.contains("self.serviceAccountName != 'default'"));
    assert!(crd_json.contains("agiap"));
}

#[test]
fn cubesandbox_spec_enforces_decision_d1_in_cel_and_rust_validation() {
    // 1. Valid External registration passes.
    let ext: AgiStackCubeSandboxSpec = serde_json::from_value(json!({
        "mode": "External",
        "domain": "sandbox.example.com",
        "externalApiUrl": "https://cubesandbox.internal.example.com",
        "apiKeySecretRef": { "name": "cube-secret", "key": "apiKey" },
        "webhookReceiverUrl": "http://admin-portal.agistack.svc.cluster.local:8080/admin/api/v1/webhooks/cubesandbox"
    }))
    .expect("valid external cubesandbox spec");
    assert_eq!(ext.mode, CubeSandboxCrMode::External);
    assert_eq!(ext.api_replicas, 1);
    assert!(!ext.compute_enabled);
    assert!(!ext.is_unsupported_compute_config());
    assert!(ext.validate().is_ok());

    // 2. External without externalApiUrl or with bad URL scheme fails.
    let mut ext_missing_url = ext.clone();
    ext_missing_url.external_api_url = None;
    assert!(ext_missing_url.validate().is_err());

    let mut ext_bad_url = ext;
    ext_bad_url.external_api_url = Some("ftp://cube.internal".into());
    assert!(ext_bad_url.validate().is_err());

    // 3. Valid OperatorManaged stateless control plane (computeEnabled=false) passes.
    let managed: AgiStackCubeSandboxSpec = serde_json::from_value(json!({
        "mode": "OperatorManaged",
        "domain": "cube.internal",
        "apiReplicas": 2,
        "computeEnabled": false,
        "controlPlaneImages": {
            "api": "ghcr.io/cubesandbox/cube-api:v0.9.1",
            "master": "ghcr.io/cubesandbox/cube-master:v0.9.1",
            "proxy": "ghcr.io/cubesandbox/cube-proxy:v0.9.1"
        },
        "apiKeySecretRef": { "name": "cube-api-key", "key": "apiKey" },
        "databaseUrlSecretRef": { "name": "cube-pg", "key": "databaseUrl" }
    }))
    .expect("valid operator-managed stateless spec");
    assert_eq!(managed.mode, CubeSandboxCrMode::OperatorManaged);
    assert!(!managed.is_unsupported_compute_config());
    assert!(managed.validate().is_ok());

    // 4. CRITICAL DECISION D-1: OperatorManaged + computeEnabled=true MUST Fail-Closed reject!
    let mut forbidden_compute = managed.clone();
    forbidden_compute.compute_enabled = true;
    assert!(forbidden_compute.is_unsupported_compute_config());
    let err = forbidden_compute
        .validate()
        .expect_err("OperatorManaged + computeEnabled=true must be rejected");
    assert!(
        err.contains("computeEnabled=false") && err.contains("KVM/FUSE"),
        "expected actionable Decision D-1 error message, got: {err}"
    );

    // 5. OperatorManaged missing controlPlaneImages or empty image fails.
    let mut no_images = managed.clone();
    no_images.control_plane_images = None;
    assert!(no_images.validate().is_err());

    let mut empty_master = managed.clone();
    empty_master.control_plane_images.as_mut().unwrap().master = "  ".into();
    assert!(empty_master.validate().is_err());

    // 6. Invalid domain, apiReplicas, or webhookReceiverUrl fails.
    for bad_domain in ["", "UPPER.example.com", "-bad.example.com", "bad..domain"] {
        let mut bad = managed.clone();
        bad.domain = bad_domain.into();
        assert!(
            bad.validate().is_err(),
            "domain '{bad_domain}' must fail validation"
        );
    }
    let mut bad_replicas = managed.clone();
    bad_replicas.api_replicas = 0;
    assert!(bad_replicas.validate().is_err());

    let mut bad_webhook = managed;
    bad_webhook.webhook_receiver_url = Some("ws://invalid".into());
    assert!(bad_webhook.validate().is_err());

    // 7. Generated CRD embeds Decision D-1 CEL validation rule and status fields aligned with DTO.
    let crd_json = serde_json::to_string(&AgiStackCubeSandbox::crd()).expect("serialize CRD");
    assert!(crd_json.contains("!(self.mode == 'OperatorManaged' && self.computeEnabled)"));
    assert!(crd_json.contains("KVM/FUSE"));
    assert!(crd_json.contains("agics"));
    for status_field in [
        "phase",
        "observedGeneration",
        "apiEndpoint",
        "proxyEndpoint",
        "apiReplicasReady",
        "masterReplicasReady",
        "proxyReplicasReady",
        "computeReadyNodes",
        "computeDesiredNodes",
        "webhookConfigured",
        "conditions",
    ] {
        assert!(
            crd_json.contains(&format!("\"{status_field}\"")),
            "AgiStackCubeSandbox CRD missing status field '{status_field}'"
        );
    }
}
