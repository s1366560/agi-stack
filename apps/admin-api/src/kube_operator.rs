//! Live Kubernetes implementation of [`OperatorControlPort`] via `kube::Client` and
//! `agistack-net-guard` SSRF-safe Operator metrics scraping.
//!
//! Strictly limits mutations to typed allowlisted patches on `agistack.io/v1alpha1` CRs and
//! NEVER reads or mutates Kubernetes `Secret` objects.

use std::time::Duration;

use agistack_admin_contracts::{
    BackupSummaryDto, ClusterMaintenanceRequest, ClusterOverviewDto,
    CreateCubeSandboxDeploymentRequest, CubeSandboxDeployMode, CubeSandboxDeploymentDto,
    DeclarativeActionReceiptDto, FreshnessState, OperatorStatusDto, PatchClusterSpecRequest,
    PodSummaryDto, RestoreSummaryDto, TriggerBackupRequest, TriggerRestoreRequest,
    UpdateCubeSandboxDeploymentRequest,
};
use agistack_saas_governance::now_ms;
use async_trait::async_trait;
use k8s_openapi::api::core::v1::Pod;
use kube::api::{
    Api, DeleteParams, DynamicObject, GroupVersionKind, ListParams, Patch, PatchParams, PostParams,
};
use kube::discovery::ApiResource;
use kube::Client;
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::error::{AdminError, AdminResult};
use crate::http_guard::{build_ssrf_safe_http_client, extract_url_host};
pub use crate::kube_mapping::parse_prom_metric_sum;
use crate::kube_mapping::{
    dynamic_to_backup, dynamic_to_cluster_overview, dynamic_to_cubesandbox, dynamic_to_restore,
    map_kube_err,
};
use crate::operator_port::{
    validate_cluster_spec_patch, validate_create_cubesandbox, validate_cubesandbox_d1,
    validate_k8s_name, OperatorControlPort,
};

const CR_GROUP: &str = "agistack.io";
const CR_VERSION: &str = "v1alpha1";
const OPERATOR_METRICS_TIMEOUT: Duration = Duration::from_secs(3);
const OPERATOR_METRICS_MAX_BYTES: usize = 1_048_576;

/// Live Kubernetes CR & Pod adapter for `agistack-admin-api`.
#[derive(Clone)]
pub struct KubeOperatorPort {
    client: Client,
    watch_namespace: Option<String>,
    operator_metrics_url: Option<String>,
}

impl KubeOperatorPort {
    pub fn new(
        client: Client,
        watch_namespace: Option<String>,
        operator_metrics_url: Option<String>,
    ) -> Self {
        Self {
            client,
            watch_namespace,
            operator_metrics_url,
        }
    }

    fn ar(kind: &str, plural: &str) -> ApiResource {
        let gvk = GroupVersionKind::gvk(CR_GROUP, CR_VERSION, kind);
        ApiResource::from_gvk_with_plural(&gvk, plural)
    }

    fn namespaced_api(&self, ns: &str, kind: &str, plural: &str) -> Api<DynamicObject> {
        Api::namespaced_with(self.client.clone(), ns, &Self::ar(kind, plural))
    }

    fn all_api(&self, kind: &str, plural: &str) -> Api<DynamicObject> {
        Api::all_with(self.client.clone(), &Self::ar(kind, plural))
    }

    async fn list_dynamic(
        &self,
        kind: &str,
        plural: &str,
        namespaces: Option<&[String]>,
    ) -> AdminResult<Vec<DynamicObject>> {
        let lp = ListParams::default();
        match namespaces {
            Some([]) => Ok(Vec::new()),
            Some(ns_list) => {
                let mut out = Vec::new();
                for ns in ns_list {
                    let api = self.namespaced_api(ns, kind, plural);
                    let list = api.list(&lp).await.map_err(map_kube_err)?;
                    out.extend(list.items);
                }
                Ok(out)
            }
            None => {
                if let Some(ref watched) = self.watch_namespace {
                    let api = self.namespaced_api(watched, kind, plural);
                    let list = api.list(&lp).await.map_err(map_kube_err)?;
                    Ok(list.items)
                } else {
                    let api = self.all_api(kind, plural);
                    let list = api.list(&lp).await.map_err(map_kube_err)?;
                    Ok(list.items)
                }
            }
        }
    }
}

#[async_trait]
impl OperatorControlPort for KubeOperatorPort {
    async fn operator_status(&self) -> AdminResult<OperatorStatusDto> {
        let observed_at_ms = now_ms();
        let Some(ref metrics_url) = self.operator_metrics_url else {
            return Ok(OperatorStatusDto {
                freshness: FreshnessState::Unknown,
                reachable: false,
                ready: false,
                is_leader: false,
                watch_namespace: self.watch_namespace.clone(),
                version: None,
                reconciles_total: None,
                reconcile_errors_total: None,
                uptime_seconds: None,
                observed_at_ms,
                error_detail: Some("AGISTACK_OPERATOR_METRICS_URL is not configured".into()),
            });
        };

        let allowed_hosts: Vec<String> = extract_url_host(metrics_url).into_iter().collect();
        let (client, url) = match build_ssrf_safe_http_client(
            metrics_url,
            &allowed_hosts,
            OPERATOR_METRICS_TIMEOUT,
            OPERATOR_METRICS_MAX_BYTES,
        )
        .await
        {
            Ok(pair) => pair,
            Err(err) => {
                return Ok(OperatorStatusDto {
                    freshness: FreshnessState::Unknown,
                    reachable: false,
                    ready: false,
                    is_leader: false,
                    watch_namespace: self.watch_namespace.clone(),
                    version: None,
                    reconciles_total: None,
                    reconcile_errors_total: None,
                    uptime_seconds: None,
                    observed_at_ms,
                    error_detail: Some(format!("operator metrics URL blocked/invalid: {err}")),
                });
            }
        };

        match client.get(url).send().await {
            Ok(resp) if resp.status().is_success() => {
                let text = resp.text().await.unwrap_or_default();
                let reconciles_total =
                    parse_prom_metric_sum(&text, "agistack_operator_reconciles_total");
                let reconcile_errors_total =
                    parse_prom_metric_sum(&text, "agistack_operator_reconcile_errors_total");
                let leader_val = parse_prom_metric_sum(&text, "agistack_operator_leader");
                let uptime_seconds =
                    parse_prom_metric_sum(&text, "agistack_operator_uptime_seconds");
                Ok(OperatorStatusDto {
                    freshness: FreshnessState::Fresh,
                    reachable: true,
                    ready: true,
                    is_leader: leader_val.unwrap_or(0) >= 1,
                    watch_namespace: self.watch_namespace.clone(),
                    version: None,
                    reconciles_total,
                    reconcile_errors_total,
                    uptime_seconds,
                    observed_at_ms,
                    error_detail: None,
                })
            }
            Ok(resp) => Ok(OperatorStatusDto {
                freshness: FreshnessState::Unknown,
                reachable: false,
                ready: false,
                is_leader: false,
                watch_namespace: self.watch_namespace.clone(),
                version: None,
                reconciles_total: None,
                reconcile_errors_total: None,
                uptime_seconds: None,
                observed_at_ms,
                error_detail: Some(format!(
                    "operator metrics returned HTTP {}",
                    resp.status().as_u16()
                )),
            }),
            Err(err) => Ok(OperatorStatusDto {
                freshness: FreshnessState::Unknown,
                reachable: false,
                ready: false,
                is_leader: false,
                watch_namespace: self.watch_namespace.clone(),
                version: None,
                reconciles_total: None,
                reconcile_errors_total: None,
                uptime_seconds: None,
                observed_at_ms,
                error_detail: Some(format!("operator metrics unreachable: {err}")),
            }),
        }
    }

    async fn list_clusters(
        &self,
        namespaces: Option<&[String]>,
    ) -> AdminResult<Vec<ClusterOverviewDto>> {
        let items = self
            .list_dynamic("AgiStackCluster", "agistackclusters", namespaces)
            .await?;
        Ok(items.iter().map(dynamic_to_cluster_overview).collect())
    }

    async fn get_cluster(
        &self,
        namespace: &str,
        name: &str,
    ) -> AdminResult<Option<ClusterOverviewDto>> {
        let api = self.namespaced_api(namespace, "AgiStackCluster", "agistackclusters");
        match api.get_opt(name).await.map_err(map_kube_err)? {
            Some(obj) => Ok(Some(dynamic_to_cluster_overview(&obj))),
            None => Ok(None),
        }
    }

    async fn list_cluster_pods(
        &self,
        namespace: &str,
        cluster_name: &str,
    ) -> AdminResult<Vec<PodSummaryDto>> {
        let api: Api<Pod> = Api::namespaced(self.client.clone(), namespace);
        let lp = ListParams::default().labels(&format!(
            "app.kubernetes.io/name=agistack,app.kubernetes.io/instance={cluster_name},app.kubernetes.io/component=host"
        ));
        let list = api.list(&lp).await.map_err(map_kube_err)?;
        Ok(list
            .items
            .into_iter()
            .map(|pod| {
                let status = pod.status.unwrap_or_default();
                let c_statuses = status.container_statuses.unwrap_or_default();
                let ready = !c_statuses.is_empty() && c_statuses.iter().all(|c| c.ready);
                let restart_count: u32 = c_statuses
                    .iter()
                    .map(|c| c.restart_count.max(0) as u32)
                    .sum();
                let image = pod
                    .spec
                    .as_ref()
                    .and_then(|s| s.containers.first())
                    .and_then(|c| c.image.clone());
                let node_name = pod.spec.and_then(|s| s.node_name);
                PodSummaryDto {
                    name: pod.metadata.name.unwrap_or_default(),
                    namespace: pod.metadata.namespace.unwrap_or_default(),
                    phase: status.phase.unwrap_or_else(|| "Unknown".into()),
                    ready,
                    restart_count,
                    node_name,
                    image,
                    started_at: status.start_time.map(|t| t.0.to_string()),
                }
            })
            .collect())
    }

    async fn list_backups(
        &self,
        namespace: &str,
        cluster_name: &str,
    ) -> AdminResult<Vec<BackupSummaryDto>> {
        let api = self.namespaced_api(namespace, "AgiStackBackup", "agistackbackups");
        let list = api
            .list(&ListParams::default())
            .await
            .map_err(map_kube_err)?;
        Ok(list
            .items
            .iter()
            .map(dynamic_to_backup)
            .filter(|b| b.cluster_ref == cluster_name)
            .collect())
    }

    async fn list_restores(
        &self,
        namespace: &str,
        cluster_name: &str,
    ) -> AdminResult<Vec<RestoreSummaryDto>> {
        let api = self.namespaced_api(namespace, "AgiStackRestore", "agistackrestores");
        let list = api
            .list(&ListParams::default())
            .await
            .map_err(map_kube_err)?;
        Ok(list
            .items
            .iter()
            .map(dynamic_to_restore)
            .filter(|r| r.cluster_ref == cluster_name)
            .collect())
    }

    async fn patch_cluster_spec(
        &self,
        namespace: &str,
        name: &str,
        req: &PatchClusterSpecRequest,
    ) -> AdminResult<DeclarativeActionReceiptDto> {
        validate_cluster_spec_patch(req)?;
        let api = self.namespaced_api(namespace, "AgiStackCluster", "agistackclusters");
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
        }
        if let Some(ref digest) = req.image_digest {
            image.insert("digest".into(), json!(digest.trim()));
        }
        if !image.is_empty() {
            spec.insert("image".into(), Value::Object(image));
        }
        let patch_body = json!({ "spec": Value::Object(spec) });
        api.patch(name, &PatchParams::default(), &Patch::Merge(&patch_body))
            .await
            .map_err(map_kube_err)?;
        Ok(DeclarativeActionReceiptDto {
            request_id: format!("req_{}", Uuid::new_v4().simple()),
            action: "cluster.spec_update".into(),
            kind: "AgiStackCluster".into(),
            namespace: namespace.to_string(),
            name: name.to_string(),
            status: "accepted".into(),
            rollback_hint: "Re-apply the previous image tag/replicas via PATCH /spec".into(),
            accepted_at_ms: now_ms(),
        })
    }

    async fn set_cluster_maintenance(
        &self,
        namespace: &str,
        name: &str,
        req: &ClusterMaintenanceRequest,
    ) -> AdminResult<DeclarativeActionReceiptDto> {
        let api = self.namespaced_api(namespace, "AgiStackCluster", "agistackclusters");
        let mut maint = Map::new();
        maint.insert("paused".into(), json!(req.paused));
        if let Some(ref token) = req.force_resume_token {
            maint.insert("forceResumeToken".into(), json!(token.trim()));
        }
        let patch_body = json!({ "spec": { "maintenance": Value::Object(maint) } });
        api.patch(name, &PatchParams::default(), &Patch::Merge(&patch_body))
            .await
            .map_err(map_kube_err)?;
        Ok(DeclarativeActionReceiptDto {
            request_id: format!("req_{}", Uuid::new_v4().simple()),
            action: "cluster.maintenance".into(),
            kind: "AgiStackCluster".into(),
            namespace: namespace.to_string(),
            name: name.to_string(),
            status: "accepted".into(),
            rollback_hint: format!("Set maintenance paused={} to reverse", !req.paused),
            accepted_at_ms: now_ms(),
        })
    }

    async fn create_backup(
        &self,
        namespace: &str,
        cluster_name: &str,
        req: &TriggerBackupRequest,
    ) -> AdminResult<DeclarativeActionReceiptDto> {
        let backup_name = match req.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(n) => validate_k8s_name(n, "name")?,
            None => format!(
                "{cluster_name}-backup-{}",
                &Uuid::new_v4().simple().to_string()[..8]
            ),
        };
        let api = self.namespaced_api(namespace, "AgiStackBackup", "agistackbackups");
        let obj: DynamicObject = serde_json::from_value(json!({
            "apiVersion": format!("{CR_GROUP}/{CR_VERSION}"),
            "kind": "AgiStackBackup",
            "metadata": {
                "name": backup_name,
                "namespace": namespace,
                "annotations": {
                    "agistack.io/idempotency-key": req.idempotency_key.trim(),
                }
            },
            "spec": {
                "clusterRef": cluster_name,
                "includeS3Artifacts": req.include_s3_artifacts,
                "deleteRemoteOnDelete": req.delete_remote_on_delete,
            }
        }))
        .map_err(|e| AdminError::Internal(format!("serialize AgiStackBackup: {e}")))?;
        api.create(&PostParams::default(), &obj)
            .await
            .map_err(map_kube_err)?;
        Ok(DeclarativeActionReceiptDto {
            request_id: format!("req_{}", Uuid::new_v4().simple()),
            action: "cluster.backup".into(),
            kind: "AgiStackBackup".into(),
            namespace: namespace.to_string(),
            name: backup_name,
            status: "accepted".into(),
            rollback_hint: "Backups are non-destructive; delete the CR if unneeded".into(),
            accepted_at_ms: now_ms(),
        })
    }

    async fn create_restore(
        &self,
        namespace: &str,
        cluster_name: &str,
        req: &TriggerRestoreRequest,
    ) -> AdminResult<DeclarativeActionReceiptDto> {
        let restore_name = match req.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(n) => validate_k8s_name(n, "name")?,
            None => format!(
                "{cluster_name}-restore-{}",
                &Uuid::new_v4().simple().to_string()[..8]
            ),
        };
        let api = self.namespaced_api(namespace, "AgiStackRestore", "agistackrestores");
        let obj: DynamicObject = serde_json::from_value(json!({
            "apiVersion": format!("{CR_GROUP}/{CR_VERSION}"),
            "kind": "AgiStackRestore",
            "metadata": {
                "name": restore_name,
                "namespace": namespace,
                "annotations": {
                    "agistack.io/idempotency-key": req.confirm.idempotency_key.trim(),
                }
            },
            "spec": {
                "clusterRef": cluster_name,
                "backupRef": req.backup_ref.trim(),
                "restoreS3Artifacts": req.restore_s3_artifacts,
                "suspendClusterDuringRestore": req.suspend_cluster_during_restore,
                "runPostRestoreMigration": req.run_post_restore_migration,
            }
        }))
        .map_err(|e| AdminError::Internal(format!("serialize AgiStackRestore: {e}")))?;
        api.create(&PostParams::default(), &obj)
            .await
            .map_err(map_kube_err)?;
        Ok(DeclarativeActionReceiptDto {
            request_id: format!("req_{}", Uuid::new_v4().simple()),
            action: "cluster.restore".into(),
            kind: "AgiStackRestore".into(),
            namespace: namespace.to_string(),
            name: restore_name,
            status: "accepted".into(),
            rollback_hint: "Trigger a restore from a prior AgiStackBackup CR if needed".into(),
            accepted_at_ms: now_ms(),
        })
    }

    async fn list_cubesandboxes(
        &self,
        namespaces: Option<&[String]>,
    ) -> AdminResult<Vec<CubeSandboxDeploymentDto>> {
        let items = self
            .list_dynamic("AgiStackCubeSandbox", "agistackcubesandboxes", namespaces)
            .await?;
        Ok(items.iter().map(dynamic_to_cubesandbox).collect())
    }

    async fn get_cubesandbox(
        &self,
        namespace: &str,
        name: &str,
    ) -> AdminResult<Option<CubeSandboxDeploymentDto>> {
        let api = self.namespaced_api(namespace, "AgiStackCubeSandbox", "agistackcubesandboxes");
        match api.get_opt(name).await.map_err(map_kube_err)? {
            Some(obj) => Ok(Some(dynamic_to_cubesandbox(&obj))),
            None => Ok(None),
        }
    }

    async fn create_cubesandbox(
        &self,
        req: &CreateCubeSandboxDeploymentRequest,
    ) -> AdminResult<DeclarativeActionReceiptDto> {
        validate_create_cubesandbox(req)?;
        let api = self.namespaced_api(
            &req.namespace,
            "AgiStackCubeSandbox",
            "agistackcubesandboxes",
        );
        let mode_str = match req.mode {
            CubeSandboxDeployMode::OperatorManaged => "OperatorManaged",
            CubeSandboxDeployMode::External => "External",
        };
        let mut spec = Map::new();
        spec.insert("mode".into(), json!(mode_str));
        spec.insert("domain".into(), json!(req.domain.trim()));
        spec.insert("apiReplicas".into(), json!(req.api_replicas.unwrap_or(1)));
        spec.insert("computeEnabled".into(), json!(req.compute_enabled));
        if let Some(ref ext) = req.external_api_url {
            spec.insert("externalApiUrl".into(), json!(ext.trim()));
        }
        if let Some(ref secret_name) = req.api_key_secret_name {
            spec.insert(
                "apiKeySecretRef".into(),
                json!({ "name": secret_name.trim(), "key": "CUBE_API_KEY" }),
            );
        }
        if let Some(ref wh) = req.webhook_receiver_url {
            spec.insert("webhookReceiverUrl".into(), json!(wh.trim()));
        }
        let obj: DynamicObject = serde_json::from_value(json!({
            "apiVersion": format!("{CR_GROUP}/{CR_VERSION}"),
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
        .map_err(|e| AdminError::Internal(format!("serialize AgiStackCubeSandbox: {e}")))?;
        api.create(&PostParams::default(), &obj)
            .await
            .map_err(map_kube_err)?;
        Ok(DeclarativeActionReceiptDto {
            request_id: format!("req_{}", Uuid::new_v4().simple()),
            action: "cubesandbox.create".into(),
            kind: "AgiStackCubeSandbox".into(),
            namespace: req.namespace.clone(),
            name: req.name.clone(),
            status: "accepted".into(),
            rollback_hint: "Delete the AgiStackCubeSandbox CR to remove managed workloads".into(),
            accepted_at_ms: now_ms(),
        })
    }

    async fn patch_cubesandbox(
        &self,
        namespace: &str,
        name: &str,
        req: &UpdateCubeSandboxDeploymentRequest,
    ) -> AdminResult<DeclarativeActionReceiptDto> {
        let existing = self
            .get_cubesandbox(namespace, name)
            .await?
            .ok_or_else(|| {
                AdminError::NotFound(format!(
                    "AgiStackCubeSandbox '{namespace}/{name}' not found"
                ))
            })?;
        let next_compute = req.compute_enabled.unwrap_or(existing.compute_enabled);
        validate_cubesandbox_d1(existing.mode, next_compute)?;
        let mut spec = Map::new();
        if let Some(replicas) = req.api_replicas {
            if !(1..=20).contains(&replicas) {
                return Err(AdminError::BadRequest(
                    "api_replicas must be between 1 and 20".into(),
                ));
            }
            spec.insert("apiReplicas".into(), json!(replicas));
        }
        if let Some(compute_enabled) = req.compute_enabled {
            spec.insert("computeEnabled".into(), json!(compute_enabled));
        }
        if let Some(ref url) = req.webhook_receiver_url {
            if !url.starts_with("http://") && !url.starts_with("https://") {
                return Err(AdminError::BadRequest(
                    "webhook_receiver_url must start with http:// or https://".into(),
                ));
            }
            spec.insert("webhookReceiverUrl".into(), json!(url.trim()));
        }
        if spec.is_empty() {
            return Err(AdminError::BadRequest(
                "at least one field must be provided for cubesandbox update".into(),
            ));
        }
        let api = self.namespaced_api(namespace, "AgiStackCubeSandbox", "agistackcubesandboxes");
        let patch_body = json!({ "spec": Value::Object(spec) });
        api.patch(name, &PatchParams::default(), &Patch::Merge(&patch_body))
            .await
            .map_err(map_kube_err)?;
        Ok(DeclarativeActionReceiptDto {
            request_id: format!("req_{}", Uuid::new_v4().simple()),
            action: "cubesandbox.update".into(),
            kind: "AgiStackCubeSandbox".into(),
            namespace: namespace.to_string(),
            name: name.to_string(),
            status: "accepted".into(),
            rollback_hint: "Re-apply previous api_replicas or webhook_receiver_url".into(),
            accepted_at_ms: now_ms(),
        })
    }

    async fn delete_cubesandbox(
        &self,
        namespace: &str,
        name: &str,
    ) -> AdminResult<DeclarativeActionReceiptDto> {
        let api = self.namespaced_api(namespace, "AgiStackCubeSandbox", "agistackcubesandboxes");
        api.delete(name, &DeleteParams::background())
            .await
            .map_err(map_kube_err)?;
        Ok(DeclarativeActionReceiptDto {
            request_id: format!("req_{}", Uuid::new_v4().simple()),
            action: "cubesandbox.delete".into(),
            kind: "AgiStackCubeSandbox".into(),
            namespace: namespace.to_string(),
            name: name.to_string(),
            status: "deleted".into(),
            rollback_hint: "Recreate the AgiStackCubeSandbox CR if needed".into(),
            accepted_at_ms: now_ms(),
        })
    }
}
