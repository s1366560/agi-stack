//! Pure mapping helpers converting Kubernetes `DynamicObject` CR payloads and
//! Prometheus text exposition lines into `agistack-admin-contracts` DTOs.

use agistack_admin_contracts::{
    BackupSummaryDto, ClusterConditionDto, ClusterOverviewDto, CubeSandboxDeployMode,
    CubeSandboxDeploymentDto, RestoreSummaryDto,
};
use agistack_saas_governance::now_ms;
use kube::api::DynamicObject;
use serde_json::Value;

use crate::error::AdminError;
use crate::operator_port::compute_cr_freshness;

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
