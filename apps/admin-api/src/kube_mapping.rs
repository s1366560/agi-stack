//! Pure mapping helpers converting Kubernetes `DynamicObject` CR payloads and
//! Prometheus text exposition lines into `agistack-admin-contracts` DTOs.

use agistack_admin_contracts::{
    BackupSummaryDto, ClusterConditionDto, ClusterOverviewDto, CreateCubeSandboxDeploymentRequest,
    CubeSandboxDeployMode, CubeSandboxDeploymentDto, PatchClusterSpecRequest, RestoreSummaryDto,
};
use agistack_saas_governance::now_ms;
use kube::api::DynamicObject;
use serde_json::{json, Map, Value};

use crate::error::{AdminError, AdminResult};
use crate::operator_port::{
    compute_cr_freshness, validate_cluster_spec_patch, validate_create_cubesandbox,
};

pub fn map_kube_err(err: kube::Error) -> AdminError {
    match &err {
        kube::Error::Api(resp) if resp.code == 404 => AdminError::NotFound(resp.message.clone()),
        kube::Error::Api(resp) if resp.code == 409 => AdminError::conflict(resp.message.clone()),
        kube::Error::Api(resp) if resp.code == 400 || resp.code == 422 => {
            AdminError::BadRequest(resp.message.clone())
        }
        kube::Error::Api(resp) if resp.code == 403 => AdminError::Forbidden(resp.message.clone()),
        _ => {
            tracing::warn!(error = %err, "kubernetes API request failed");
            AdminError::BadGateway(format!("kubernetes API error: {err}"))
        }
    }
}

fn str_at<'a>(val: &'a Value, path: &[&str]) -> Option<&'a str> {
    let mut cur = val;
    for key in path {
        cur = cur.get(*key)?;
    }
    cur.as_str()
}

fn i64_at(val: &Value, path: &[&str]) -> Option<i64> {
    let mut cur = val;
    for key in path {
        cur = cur.get(*key)?;
    }
    cur.as_i64()
}

fn u64_at(val: &Value, path: &[&str]) -> Option<u64> {
    let mut cur = val;
    for key in path {
        cur = cur.get(*key)?;
    }
    cur.as_u64()
}

fn bool_at(val: &Value, path: &[&str]) -> Option<bool> {
    let mut cur = val;
    for key in path {
        cur = cur.get(*key)?;
    }
    cur.as_bool()
}

fn parse_conditions(val: &Value) -> Vec<ClusterConditionDto> {
    let Some(items) = val
        .get("status")
        .and_then(|s| s.get("conditions"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    items
        .iter()
        .map(|c| ClusterConditionDto {
            condition_type: c
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("Unknown")
                .to_string(),
            status: c
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("Unknown")
                .to_string(),
            reason: c
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            message: c
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            observed_generation: c.get("observedGeneration").and_then(Value::as_i64),
            last_transition_time: c
                .get("lastTransitionTime")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        })
        .collect()
}

fn resolve_image_from_spec(spec: &Value) -> String {
    let repo = str_at(spec, &["image", "repository"]).unwrap_or("");
    let tag = str_at(spec, &["image", "tag"]).unwrap_or("");
    let digest = str_at(spec, &["image", "digest"]).filter(|s| !s.is_empty());
    match digest {
        Some(d) if !tag.is_empty() => format!("{repo}:{tag}@{d}"),
        Some(d) => format!("{repo}@{d}"),
        None if !tag.is_empty() => format!("{repo}:{tag}"),
        None => repo.to_string(),
    }
}

pub fn dynamic_to_cluster_overview(obj: &DynamicObject) -> ClusterOverviewDto {
    let data = &obj.data;
    let spec = data.get("spec").unwrap_or(&Value::Null);
    let generation = obj.metadata.generation.unwrap_or(1);
    let observed_generation = i64_at(data, &["status", "observedGeneration"]);
    let (freshness, stale_reason) = compute_cr_freshness(generation, observed_generation);

    ClusterOverviewDto {
        namespace: obj.metadata.namespace.clone().unwrap_or_default(),
        name: obj.metadata.name.clone().unwrap_or_default(),
        freshness,
        phase: str_at(data, &["status", "phase"])
            .unwrap_or("Provisioning")
            .to_string(),
        upgrade_phase: str_at(data, &["status", "upgradePhase"])
            .unwrap_or("Idle")
            .to_string(),
        generation,
        observed_generation,
        desired_image: resolve_image_from_spec(spec),
        actual_image: str_at(data, &["status", "currentImage"]).map(str::to_string),
        desired_replicas: i64_at(data, &["spec", "replicas"]).unwrap_or(2) as i32,
        ready_replicas: i64_at(data, &["status", "readyReplicas"]).unwrap_or(0) as i32,
        autoscaling_enabled: bool_at(data, &["spec", "autoscaling", "enabled"]).unwrap_or(true),
        min_replicas: i64_at(data, &["spec", "autoscaling", "minReplicas"]).map(|v| v as i32),
        max_replicas: i64_at(data, &["spec", "autoscaling", "maxReplicas"]).map(|v| v as i32),
        maintenance_paused: bool_at(data, &["spec", "maintenance", "paused"]).unwrap_or(false),
        maintenance_owner: str_at(data, &["status", "maintenanceOwner"]).map(str::to_string),
        active_restore_owner: str_at(data, &["status", "activeRestoreOwner"]).map(str::to_string),
        sandbox_mode: str_at(data, &["spec", "sandbox", "mode"])
            .unwrap_or("external")
            .to_string(),
        backup_schedule: str_at(data, &["spec", "backup", "schedule"]).map(str::to_string),
        last_scheduled_backup_time: str_at(data, &["status", "lastScheduledBackupTime"])
            .map(str::to_string),
        bound_tenant_count: 0,
        conditions: parse_conditions(data),
        observed_at_ms: now_ms(),
        stale_reason,
    }
}

pub fn dynamic_to_backup(obj: &DynamicObject) -> BackupSummaryDto {
    let data = &obj.data;
    BackupSummaryDto {
        name: obj.metadata.name.clone().unwrap_or_default(),
        namespace: obj.metadata.namespace.clone().unwrap_or_default(),
        cluster_ref: str_at(data, &["spec", "clusterRef"])
            .unwrap_or("")
            .to_string(),
        phase: str_at(data, &["status", "phase"])
            .unwrap_or("Pending")
            .to_string(),
        job_name: str_at(data, &["status", "jobName"]).map(str::to_string),
        manifest_key: str_at(data, &["status", "manifestKey"]).map(str::to_string),
        postgres_dump_bytes: u64_at(data, &["status", "postgresDumpBytes"]),
        s3_object_count: u64_at(data, &["status", "s3ObjectCount"]),
        cluster_image: str_at(data, &["status", "clusterImage"]).map(str::to_string),
        started_at: str_at(data, &["status", "startedAt"]).map(str::to_string),
        completed_at: str_at(data, &["status", "completedAt"]).map(str::to_string),
        message: str_at(data, &["status", "message"]).map(str::to_string),
    }
}

pub fn dynamic_to_restore(obj: &DynamicObject) -> RestoreSummaryDto {
    let data = &obj.data;
    RestoreSummaryDto {
        name: obj.metadata.name.clone().unwrap_or_default(),
        namespace: obj.metadata.namespace.clone().unwrap_or_default(),
        cluster_ref: str_at(data, &["spec", "clusterRef"])
            .unwrap_or("")
            .to_string(),
        backup_ref: str_at(data, &["spec", "backupRef"]).map(str::to_string),
        phase: str_at(data, &["status", "phase"])
            .unwrap_or("Pending")
            .to_string(),
        validation_job_name: str_at(data, &["status", "validationJobName"]).map(str::to_string),
        restore_job_name: str_at(data, &["status", "restoreJobName"]).map(str::to_string),
        migration_job_name: str_at(data, &["status", "migrationJobName"]).map(str::to_string),
        started_at: str_at(data, &["status", "startedAt"]).map(str::to_string),
        completed_at: str_at(data, &["status", "completedAt"]).map(str::to_string),
        message: str_at(data, &["status", "message"]).map(str::to_string),
    }
}

pub fn dynamic_to_cubesandbox(obj: &DynamicObject) -> CubeSandboxDeploymentDto {
    let data = &obj.data;
    let generation = obj.metadata.generation.unwrap_or(1);
    let observed_generation = i64_at(data, &["status", "observedGeneration"]);
    let (freshness, _) = compute_cr_freshness(generation, observed_generation);
    let mode = match str_at(data, &["spec", "mode"]).unwrap_or("External") {
        "OperatorManaged" | "operator_managed" => CubeSandboxDeployMode::OperatorManaged,
        _ => CubeSandboxDeployMode::External,
    };

    CubeSandboxDeploymentDto {
        namespace: obj.metadata.namespace.clone().unwrap_or_default(),
        name: obj.metadata.name.clone().unwrap_or_default(),
        mode,
        freshness,
        phase: str_at(data, &["status", "phase"])
            .unwrap_or("Pending")
            .to_string(),
        generation,
        observed_generation,
        domain: str_at(data, &["spec", "domain"]).unwrap_or("").to_string(),
        api_endpoint: str_at(data, &["status", "apiEndpoint"]).map(str::to_string),
        proxy_endpoint: str_at(data, &["status", "proxyEndpoint"]).map(str::to_string),
        api_replicas_desired: i64_at(data, &["spec", "apiReplicas"]).unwrap_or(1) as i32,
        api_replicas_ready: i64_at(data, &["status", "apiReplicasReady"]).unwrap_or(0) as i32,
        master_replicas_ready: i64_at(data, &["status", "masterReplicasReady"]).unwrap_or(0) as i32,
        proxy_replicas_ready: i64_at(data, &["status", "proxyReplicasReady"]).unwrap_or(0) as i32,
        compute_enabled: bool_at(data, &["spec", "computeEnabled"]).unwrap_or(false),
        compute_ready_nodes: i64_at(data, &["status", "computeReadyNodes"]).unwrap_or(0) as i32,
        compute_desired_nodes: i64_at(data, &["status", "computeDesiredNodes"]).unwrap_or(0) as i32,
        webhook_configured: bool_at(data, &["status", "webhookConfigured"]).unwrap_or(false),
        conditions: parse_conditions(data),
        observed_at_ms: now_ms(),
    }
}

/// Sum all Prometheus text samples matching `metric_name` (with or without `{labels}`).
pub fn parse_prom_metric_sum(body: &str, metric_name: &str) -> Option<u64> {
    let mut found = false;
    let mut total = 0.0_f64;
    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(rest) = line.strip_prefix(metric_name) else {
            continue;
        };
        let value_str = if let Some(after_open) = rest.strip_prefix('{') {
            let Some((_, after_close)) = after_open.split_once('}') else {
                continue;
            };
            after_close.split_whitespace().next()
        } else if rest.starts_with(char::is_whitespace) {
            rest.split_whitespace().next()
        } else {
            continue;
        };
        if let Some(Ok(v)) = value_str.map(str::parse::<f64>) {
            if v.is_finite() && v >= 0.0 {
                total += v;
                found = true;
            }
        }
    }
    found.then_some(total.round() as u64)
}

/// Build the typed allowlisted merge-patch JSON for `AgiStackCluster.spec`.
/// Explicitly sets `spec.image.digest = null` when updating `image_tag` without a new `image_digest`
/// so containerd/kubelet does not stay pinned to a stale digest.
pub fn build_cluster_spec_patch_json(req: &PatchClusterSpecRequest) -> AdminResult<Value> {
    validate_cluster_spec_patch(req)?;
    let mut spec = Map::new();
    if let Some(replicas) = req.replicas {
        spec.insert("replicas".into(), json!(replicas));
    }
    let mut autoscaling = Map::new();
    if let Some(enabled) = req.autoscaling_enabled {
        autoscaling.insert("enabled".into(), json!(enabled));
    }
    if let Some(min_r) = req.min_replicas {
        autoscaling.insert("minReplicas".into(), json!(min_r));
    }
    if let Some(max_r) = req.max_replicas {
        autoscaling.insert("maxReplicas".into(), json!(max_r));
    }
    if !autoscaling.is_empty() {
        spec.insert("autoscaling".into(), Value::Object(autoscaling));
    }
    let mut image = Map::new();
    if let Some(ref tag) = req.image_tag {
        image.insert("tag".into(), json!(tag.trim()));
        if req.image_digest.is_none() {
            image.insert("digest".into(), Value::Null);
        }
    }
    if let Some(ref digest) = req.image_digest {
        image.insert("digest".into(), json!(digest.trim()));
    }
    if !image.is_empty() {
        spec.insert("image".into(), Value::Object(image));
    }
    Ok(json!({ "spec": Value::Object(spec) }))
}

/// Build a schema-valid `AgiStackCubeSandbox` (`agistack.io/v1alpha1`) CR payload matching
/// `apps/operator/src/crd/cubesandbox.rs` 1:1 (including `spec.controlPlaneImages` for `OperatorManaged`).
pub fn build_cubesandbox_cr_json(req: &CreateCubeSandboxDeploymentRequest) -> AdminResult<Value> {
    validate_create_cubesandbox(req)?;
    let mode_str = match req.mode {
        CubeSandboxDeployMode::External => "External",
        CubeSandboxDeployMode::OperatorManaged => "OperatorManaged",
    };
    let mut spec = Map::new();
    spec.insert("mode".into(), json!(mode_str));
    spec.insert("domain".into(), json!(req.domain.trim()));
    spec.insert("apiReplicas".into(), json!(req.api_replicas.unwrap_or(1)));
    spec.insert("computeEnabled".into(), json!(req.compute_enabled));
    if let Some(ref ext) = req.external_api_url {
        spec.insert("externalApiUrl".into(), json!(ext.trim()));
    }
    if let Some(ref images) = req.control_plane_images {
        spec.insert(
            "controlPlaneImages".into(),
            json!({
                "api": images.api.trim(),
                "master": images.master.trim(),
                "proxy": images.proxy.trim(),
            }),
        );
    }
    if let Some(ref secret_name) = req.api_key_secret_name {
        let trimmed = secret_name.trim();
        if !trimmed.is_empty() {
            spec.insert(
                "apiKeySecretRef".into(),
                json!({ "name": trimmed, "key": "CUBE_API_KEY" }),
            );
        }
    }
    if let Some(ref webhook) = req.webhook_receiver_url {
        spec.insert("webhookReceiverUrl".into(), json!(webhook.trim()));
    }
    Ok(json!({
        "apiVersion": "agistack.io/v1alpha1",
        "kind": "AgiStackCubeSandbox",
        "metadata": {
            "name": req.name.trim(),
            "namespace": req.namespace.trim(),
            "annotations": {
                "agistack.io/idempotency-key": req.idempotency_key.trim(),
            }
        },
        "spec": Value::Object(spec),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operator_port::{safe_k8s_generated_name, validate_k8s_name};
    use agistack_admin_contracts::CubeSandboxControlPlaneImagesDto;

    #[test]
    fn parses_labeled_and_unlabeled_prometheus_samples_strictly() {
        let sample = "\
# HELP agistack_operator_reconciles_total Total reconciliations
# TYPE agistack_operator_reconciles_total counter
agistack_operator_reconciles_total{controller=\"cluster\"} 12
agistack_operator_reconciles_total{controller=\"backup\"} 5
agistack_operator_reconciles_total_extra 999
agistack_operator_leader 1
agistack_active_ws_connections 17
";
        assert_eq!(
            parse_prom_metric_sum(sample, "agistack_operator_reconciles_total"),
            Some(17)
        );
        assert_eq!(
            parse_prom_metric_sum(sample, "agistack_operator_leader"),
            Some(1)
        );
        assert_eq!(
            parse_prom_metric_sum(sample, "agistack_active_ws_connections"),
            Some(17)
        );
        assert_eq!(
            parse_prom_metric_sum(sample, "agistack_missing_metric"),
            None
        );
    }

    #[test]
    fn operator_managed_cubesandbox_cr_emits_control_plane_images_and_api_key_secret_ref() {
        let missing_req = CreateCubeSandboxDeploymentRequest {
            namespace: "agistack-alpha".into(),
            name: "cube-cp".into(),
            mode: CubeSandboxDeployMode::OperatorManaged,
            domain: "cube.internal".into(),
            external_api_url: None,
            api_replicas: Some(2),
            compute_enabled: false,
            control_plane_images: None,
            api_key_secret_name: None,
            webhook_receiver_url: None,
            idempotency_key: "idem-cs-missing".into(),
        };
        assert!(build_cubesandbox_cr_json(&missing_req).is_err());

        let valid_req = CreateCubeSandboxDeploymentRequest {
            control_plane_images: Some(CubeSandboxControlPlaneImagesDto {
                api: "ghcr.io/agistack/cube-api:0.2.0".into(),
                master: "ghcr.io/agistack/cube-master:0.2.0".into(),
                proxy: "ghcr.io/agistack/cube-proxy:0.2.0".into(),
            }),
            api_key_secret_name: Some("cube-api-key-secret".into()),
            ..missing_req.clone()
        };
        let cr = build_cubesandbox_cr_json(&valid_req).expect("valid OperatorManaged CR");
        assert_eq!(cr["apiVersion"], "agistack.io/v1alpha1");
        assert_eq!(cr["kind"], "AgiStackCubeSandbox");
        assert_eq!(cr["spec"]["mode"], "OperatorManaged");
        assert_eq!(cr["spec"]["computeEnabled"], false);
        assert_eq!(cr["spec"]["apiReplicas"], 2);
        assert_eq!(
            cr["spec"]["controlPlaneImages"]["api"],
            "ghcr.io/agistack/cube-api:0.2.0"
        );
        assert_eq!(
            cr["spec"]["controlPlaneImages"]["master"],
            "ghcr.io/agistack/cube-master:0.2.0"
        );
        assert_eq!(
            cr["spec"]["controlPlaneImages"]["proxy"],
            "ghcr.io/agistack/cube-proxy:0.2.0"
        );
        assert_eq!(
            cr["spec"]["apiKeySecretRef"],
            json!({ "name": "cube-api-key-secret", "key": "CUBE_API_KEY" })
        );

        for bad_secret in ["", "   ", "INVALID_SECRET", " cube-secret "] {
            let bad_req = CreateCubeSandboxDeploymentRequest {
                api_key_secret_name: Some(bad_secret.into()),
                ..valid_req.clone()
            };
            let err = build_cubesandbox_cr_json(&bad_req)
                .expect_err("invalid api_key_secret_name must fail");
            assert!(
                matches!(err, AdminError::BadRequest(_)),
                "expected BadRequest for '{bad_secret}', got {err}"
            );
        }
    }

    #[test]
    fn image_tag_only_patch_explicitly_nulls_stale_digest() {
        let req = PatchClusterSpecRequest {
            replicas: None,
            autoscaling_enabled: None,
            min_replicas: None,
            max_replicas: None,
            image_tag: Some("0.3.0".into()),
            image_digest: None,
            idempotency_key: "idem-tag-only".into(),
            confirm: None,
        };
        let patch = build_cluster_spec_patch_json(&req).expect("patch");
        assert_eq!(patch["spec"]["image"]["tag"], "0.3.0");
        assert!(patch["spec"]["image"]["digest"].is_null());
        assert!(patch["spec"]["image"]
            .as_object()
            .is_some_and(|m| m.contains_key("digest")));
    }

    #[test]
    fn generated_backup_and_restore_names_truncate_safely_within_63_chars() {
        let long_cluster = format!("{}a-b", "x".repeat(60));
        assert_eq!(long_cluster.len(), 63);
        let backup = safe_k8s_generated_name(&long_cluster, "backup", "12345678");
        let restore = safe_k8s_generated_name(&long_cluster, "restore", "abcdef12");
        assert!(backup.len() <= 63, "backup too long: {}", backup.len());
        assert!(restore.len() <= 63, "restore too long: {}", restore.len());
        validate_k8s_name(&backup, "backup").expect("valid RFC 1123 backup name");
        validate_k8s_name(&restore, "restore").expect("valid RFC 1123 restore name");
    }
}
