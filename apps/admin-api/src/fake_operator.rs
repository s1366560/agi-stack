//! Deterministic offline [`OperatorControlPort`] implementation for unit, router, and E2E tests.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use agistack_admin_contracts::{
    BackupSummaryDto, ClusterMaintenanceRequest, ClusterOverviewDto,
    CreateCubeSandboxDeploymentRequest, CubeSandboxDeployMode, CubeSandboxDeploymentDto,
    DeclarativeActionReceiptDto, FreshnessState, OperatorStatusDto, PatchClusterSpecRequest,
    PodSummaryDto, RestoreSummaryDto, TriggerBackupRequest, TriggerRestoreRequest,
    UpdateCubeSandboxDeploymentRequest,
};
use agistack_saas_governance::now_ms;
use async_trait::async_trait;
use uuid::Uuid;

use crate::error::{AdminError, AdminResult};
use crate::operator_port::{
    validate_cluster_spec_patch, validate_create_cubesandbox, validate_cubesandbox_d1,
    OperatorControlPort,
};

#[derive(Default)]
struct FakeOperatorState {
    operator_status: Option<OperatorStatusDto>,
    clusters: BTreeMap<(String, String), ClusterOverviewDto>,
    pods: BTreeMap<(String, String), Vec<PodSummaryDto>>,
    backups: BTreeMap<(String, String), Vec<BackupSummaryDto>>,
    restores: BTreeMap<(String, String), Vec<RestoreSummaryDto>>,
    cubesandboxes: BTreeMap<(String, String), CubeSandboxDeploymentDto>,
    mutation_calls: u64,
}

/// Deterministic offline [`OperatorControlPort`] for unit, router, and E2E tests.
#[derive(Clone, Default)]
pub struct FakeOperatorPort {
    inner: Arc<RwLock<FakeOperatorState>>,
}

impl FakeOperatorPort {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_sample_clusters() -> Self {
        let port = Self::new();
        let ts = now_ms();
        port.set_operator_status(OperatorStatusDto {
            freshness: FreshnessState::Fresh,
            reachable: true,
            ready: true,
            is_leader: true,
            watch_namespace: None,
            version: Some("0.2.0-test".into()),
            reconciles_total: Some(42),
            reconcile_errors_total: Some(0),
            uptime_seconds: Some(3600),
            observed_at_ms: ts,
            error_detail: None,
        });
        for (ns, name) in [
            ("agistack-alpha", "cluster-alpha"),
            ("agistack-beta", "cluster-beta"),
        ] {
            port.insert_cluster(ClusterOverviewDto {
                namespace: ns.into(),
                name: name.into(),
                freshness: FreshnessState::Fresh,
                phase: "Ready".into(),
                upgrade_phase: "Idle".into(),
                generation: 2,
                observed_generation: Some(2),
                desired_image: "ghcr.io/agistack/host:0.2.0".into(),
                actual_image: Some("ghcr.io/agistack/host:0.2.0".into()),
                desired_replicas: 2,
                ready_replicas: 2,
                autoscaling_enabled: true,
                min_replicas: Some(2),
                max_replicas: Some(6),
                maintenance_paused: false,
                maintenance_owner: None,
                active_restore_owner: None,
                sandbox_mode: "external".into(),
                backup_schedule: Some("0 2 * * *".into()),
                last_scheduled_backup_time: None,
                bound_tenant_count: 0,
                conditions: Vec::new(),
                observed_at_ms: ts,
                stale_reason: None,
            });
            port.insert_pods(
                ns,
                name,
                vec![PodSummaryDto {
                    name: format!("{name}-0"),
                    namespace: ns.into(),
                    phase: "Running".into(),
                    ready: true,
                    restart_count: 0,
                    node_name: Some("worker-1".into()),
                    image: Some("ghcr.io/agistack/host:0.2.0".into()),
                    started_at: Some("2026-12-30T00:00:00Z".into()),
                }],
            );
        }
        port
    }

    pub fn set_operator_status(&self, status: OperatorStatusDto) {
        if let Ok(mut g) = self.inner.write() {
            g.operator_status = Some(status);
        }
    }

    pub fn insert_cluster(&self, cluster: ClusterOverviewDto) {
        if let Ok(mut g) = self.inner.write() {
            g.clusters
                .insert((cluster.namespace.clone(), cluster.name.clone()), cluster);
        }
    }

    pub fn insert_pods(&self, ns: &str, cluster: &str, pods: Vec<PodSummaryDto>) {
        if let Ok(mut g) = self.inner.write() {
            g.pods.insert((ns.to_string(), cluster.to_string()), pods);
        }
    }

    pub fn insert_cubesandbox(&self, cs: CubeSandboxDeploymentDto) {
        if let Ok(mut g) = self.inner.write() {
            g.cubesandboxes
                .insert((cs.namespace.clone(), cs.name.clone()), cs);
        }
    }

    pub fn mutation_calls(&self) -> u64 {
        self.inner.read().map(|g| g.mutation_calls).unwrap_or(0)
    }
}

fn ns_matches(ns: &str, filter: Option<&[String]>) -> bool {
    match filter {
        None => true,
        Some(allowed) => allowed.iter().any(|a| a == ns),
    }
}

#[async_trait]
impl OperatorControlPort for FakeOperatorPort {
    async fn operator_status(&self) -> AdminResult<OperatorStatusDto> {
        let g = self
            .inner
            .read()
            .map_err(|_| AdminError::Internal("fake operator lock poisoned".into()))?;
        Ok(g.operator_status
            .clone()
            .unwrap_or_else(|| OperatorStatusDto {
                freshness: FreshnessState::Fresh,
                reachable: true,
                ready: true,
                is_leader: true,
                watch_namespace: None,
                version: Some("0.2.0-fake".into()),
                reconciles_total: Some(0),
                reconcile_errors_total: Some(0),
                uptime_seconds: Some(1),
                observed_at_ms: now_ms(),
                error_detail: None,
            }))
    }

    async fn list_clusters(
        &self,
        namespaces: Option<&[String]>,
    ) -> AdminResult<Vec<ClusterOverviewDto>> {
        let g = self
            .inner
            .read()
            .map_err(|_| AdminError::Internal("fake operator lock poisoned".into()))?;
        Ok(g.clusters
            .values()
            .filter(|c| ns_matches(&c.namespace, namespaces))
            .cloned()
            .collect())
    }

    async fn get_cluster(
        &self,
        namespace: &str,
        name: &str,
    ) -> AdminResult<Option<ClusterOverviewDto>> {
        let g = self
            .inner
            .read()
            .map_err(|_| AdminError::Internal("fake operator lock poisoned".into()))?;
        Ok(g.clusters
            .get(&(namespace.to_string(), name.to_string()))
            .cloned())
    }

    async fn list_cluster_pods(
        &self,
        namespace: &str,
        cluster_name: &str,
    ) -> AdminResult<Vec<PodSummaryDto>> {
        let g = self
            .inner
            .read()
            .map_err(|_| AdminError::Internal("fake operator lock poisoned".into()))?;
        Ok(g.pods
            .get(&(namespace.to_string(), cluster_name.to_string()))
            .cloned()
            .unwrap_or_default())
    }

    async fn list_backups(
        &self,
        namespace: &str,
        cluster_name: &str,
    ) -> AdminResult<Vec<BackupSummaryDto>> {
        let g = self
            .inner
            .read()
            .map_err(|_| AdminError::Internal("fake operator lock poisoned".into()))?;
        Ok(g.backups
            .get(&(namespace.to_string(), cluster_name.to_string()))
            .cloned()
            .unwrap_or_default())
    }

    async fn list_restores(
        &self,
        namespace: &str,
        cluster_name: &str,
    ) -> AdminResult<Vec<RestoreSummaryDto>> {
        let g = self
            .inner
            .read()
            .map_err(|_| AdminError::Internal("fake operator lock poisoned".into()))?;
        Ok(g.restores
            .get(&(namespace.to_string(), cluster_name.to_string()))
            .cloned()
            .unwrap_or_default())
    }

    async fn patch_cluster_spec(
        &self,
        namespace: &str,
        name: &str,
        req: &PatchClusterSpecRequest,
    ) -> AdminResult<DeclarativeActionReceiptDto> {
        validate_cluster_spec_patch(req)?;
        let mut g = self
            .inner
            .write()
            .map_err(|_| AdminError::Internal("fake operator lock poisoned".into()))?;
        let cluster = g
            .clusters
            .get_mut(&(namespace.to_string(), name.to_string()))
            .ok_or_else(|| {
                AdminError::NotFound(format!("cluster '{namespace}/{name}' not found"))
            })?;
        if let Some(replicas) = req.replicas {
            cluster.desired_replicas = replicas;
        }
        if let Some(enabled) = req.autoscaling_enabled {
            cluster.autoscaling_enabled = enabled;
        }
        if let Some(min_r) = req.min_replicas {
            cluster.min_replicas = Some(min_r);
        }
        if let Some(max_r) = req.max_replicas {
            cluster.max_replicas = Some(max_r);
        }
        if let Some(ref tag) = req.image_tag {
            let repo = cluster
                .desired_image
                .split(':')
                .next()
                .unwrap_or("ghcr.io/agistack/host");
            cluster.desired_image = format!("{repo}:{tag}");
        }
        if let Some(ref digest) = req.image_digest {
            let base = cluster
                .desired_image
                .split('@')
                .next()
                .unwrap_or("ghcr.io/agistack/host:latest");
            cluster.desired_image = format!("{base}@{digest}");
        }
        cluster.generation += 1;
        cluster.observed_at_ms = now_ms();
        g.mutation_calls += 1;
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
        let mut g = self
            .inner
            .write()
            .map_err(|_| AdminError::Internal("fake operator lock poisoned".into()))?;
        let cluster = g
            .clusters
            .get_mut(&(namespace.to_string(), name.to_string()))
            .ok_or_else(|| {
                AdminError::NotFound(format!("cluster '{namespace}/{name}' not found"))
            })?;
        cluster.maintenance_paused = req.paused;
        cluster.phase = if req.paused {
            "Maintenance".into()
        } else {
            "Ready".into()
        };
        cluster.generation += 1;
        cluster.observed_at_ms = now_ms();
        g.mutation_calls += 1;
        Ok(DeclarativeActionReceiptDto {
            request_id: format!("req_{}", Uuid::new_v4().simple()),
            action: "cluster.maintenance".into(),
            kind: "AgiStackCluster".into(),
            namespace: namespace.to_string(),
            name: name.to_string(),
            status: "accepted".into(),
            rollback_hint: format!("Submit maintenance with paused={} to reverse", !req.paused),
            accepted_at_ms: now_ms(),
        })
    }

    async fn create_backup(
        &self,
        namespace: &str,
        cluster_name: &str,
        req: &TriggerBackupRequest,
    ) -> AdminResult<DeclarativeActionReceiptDto> {
        let mut g = self
            .inner
            .write()
            .map_err(|_| AdminError::Internal("fake operator lock poisoned".into()))?;
        if !g
            .clusters
            .contains_key(&(namespace.to_string(), cluster_name.to_string()))
        {
            return Err(AdminError::NotFound(format!(
                "cluster '{namespace}/{cluster_name}' not found"
            )));
        }
        g.mutation_calls += 1;
        let backup_name = match req.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(n) => crate::operator_port::validate_k8s_name(n, "name")?,
            None => crate::operator_port::safe_k8s_generated_name(
                cluster_name,
                "backup",
                &Uuid::new_v4().simple().to_string()[..8],
            ),
        };
        g.backups
            .entry((namespace.to_string(), cluster_name.to_string()))
            .or_default()
            .push(BackupSummaryDto {
                name: backup_name.clone(),
                namespace: namespace.to_string(),
                cluster_ref: cluster_name.to_string(),
                phase: "Pending".into(),
                job_name: None,
                manifest_key: None,
                postgres_dump_bytes: None,
                s3_object_count: None,
                cluster_image: None,
                started_at: None,
                completed_at: None,
                message: Some("queued by admin-api".into()),
            });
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
        let mut g = self
            .inner
            .write()
            .map_err(|_| AdminError::Internal("fake operator lock poisoned".into()))?;
        if !g
            .clusters
            .contains_key(&(namespace.to_string(), cluster_name.to_string()))
        {
            return Err(AdminError::NotFound(format!(
                "cluster '{namespace}/{cluster_name}' not found"
            )));
        }
        let restore_name = match req.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(n) => crate::operator_port::validate_k8s_name(n, "name")?,
            None => crate::operator_port::safe_k8s_generated_name(
                cluster_name,
                "restore",
                &Uuid::new_v4().simple().to_string()[..8],
            ),
        };
        g.mutation_calls += 1;
        g.restores
            .entry((namespace.to_string(), cluster_name.to_string()))
            .or_default()
            .push(RestoreSummaryDto {
                name: restore_name.clone(),
                namespace: namespace.to_string(),
                cluster_ref: cluster_name.to_string(),
                backup_ref: Some(req.backup_ref.clone()),
                phase: "Pending".into(),
                validation_job_name: None,
                restore_job_name: None,
                migration_job_name: None,
                started_at: None,
                completed_at: None,
                message: Some("queued by admin-api".into()),
            });
        Ok(DeclarativeActionReceiptDto {
            request_id: format!("req_{}", Uuid::new_v4().simple()),
            action: "cluster.restore".into(),
            kind: "AgiStackRestore".into(),
            namespace: namespace.to_string(),
            name: restore_name,
            status: "accepted".into(),
            rollback_hint: "Restore from a prior AgiStackBackup CR if rollback is needed".into(),
            accepted_at_ms: now_ms(),
        })
    }

    async fn list_cubesandboxes(
        &self,
        namespaces: Option<&[String]>,
    ) -> AdminResult<Vec<CubeSandboxDeploymentDto>> {
        let g = self
            .inner
            .read()
            .map_err(|_| AdminError::Internal("fake operator lock poisoned".into()))?;
        Ok(g.cubesandboxes
            .values()
            .filter(|c| ns_matches(&c.namespace, namespaces))
            .cloned()
            .collect())
    }

    async fn get_cubesandbox(
        &self,
        namespace: &str,
        name: &str,
    ) -> AdminResult<Option<CubeSandboxDeploymentDto>> {
        let g = self
            .inner
            .read()
            .map_err(|_| AdminError::Internal("fake operator lock poisoned".into()))?;
        Ok(g.cubesandboxes
            .get(&(namespace.to_string(), name.to_string()))
            .cloned())
    }

    async fn create_cubesandbox(
        &self,
        req: &CreateCubeSandboxDeploymentRequest,
    ) -> AdminResult<DeclarativeActionReceiptDto> {
        validate_create_cubesandbox(req)?;
        let mut g = self
            .inner
            .write()
            .map_err(|_| AdminError::Internal("fake operator lock poisoned".into()))?;
        let key = (req.namespace.clone(), req.name.clone());
        if g.cubesandboxes.contains_key(&key) {
            return Err(AdminError::conflict(format!(
                "AgiStackCubeSandbox '{}/{}' already exists",
                req.namespace, req.name
            )));
        }
        g.mutation_calls += 1;
        let replicas = req.api_replicas.unwrap_or(1);
        g.cubesandboxes.insert(
            key,
            CubeSandboxDeploymentDto {
                namespace: req.namespace.clone(),
                name: req.name.clone(),
                mode: req.mode,
                freshness: FreshnessState::Fresh,
                phase: "Ready".into(),
                generation: 1,
                observed_generation: Some(1),
                domain: req.domain.clone(),
                api_endpoint: req.external_api_url.clone().or_else(|| {
                    Some(format!(
                        "http://{}-cube-api.{}.svc.cluster.local:8080",
                        req.name, req.namespace
                    ))
                }),
                proxy_endpoint: None,
                api_replicas_desired: replicas,
                api_replicas_ready: replicas,
                master_replicas_ready: i32::from(
                    req.mode == CubeSandboxDeployMode::OperatorManaged,
                ),
                proxy_replicas_ready: i32::from(req.mode == CubeSandboxDeployMode::OperatorManaged),
                compute_enabled: req.compute_enabled,
                compute_ready_nodes: 0,
                compute_desired_nodes: 0,
                webhook_configured: req.webhook_receiver_url.is_some(),
                conditions: Vec::new(),
                observed_at_ms: now_ms(),
            },
        );
        Ok(DeclarativeActionReceiptDto {
            request_id: format!("req_{}", Uuid::new_v4().simple()),
            action: "cubesandbox.create".into(),
            kind: "AgiStackCubeSandbox".into(),
            namespace: req.namespace.clone(),
            name: req.name.clone(),
            status: "accepted".into(),
            rollback_hint: "Delete the AgiStackCubeSandbox CR to remove managed resources".into(),
            accepted_at_ms: now_ms(),
        })
    }

    async fn patch_cubesandbox(
        &self,
        namespace: &str,
        name: &str,
        req: &UpdateCubeSandboxDeploymentRequest,
    ) -> AdminResult<DeclarativeActionReceiptDto> {
        let mut g = self
            .inner
            .write()
            .map_err(|_| AdminError::Internal("fake operator lock poisoned".into()))?;
        let existing = g
            .cubesandboxes
            .get_mut(&(namespace.to_string(), name.to_string()))
            .ok_or_else(|| {
                AdminError::NotFound(format!(
                    "AgiStackCubeSandbox '{namespace}/{name}' not found"
                ))
            })?;
        let next_compute = req.compute_enabled.unwrap_or(existing.compute_enabled);
        validate_cubesandbox_d1(existing.mode, next_compute)?;
        if let Some(replicas) = req.api_replicas {
            if !(1..=20).contains(&replicas) {
                return Err(AdminError::BadRequest(
                    "api_replicas must be between 1 and 20".into(),
                ));
            }
            existing.api_replicas_desired = replicas;
        }
        existing.compute_enabled = next_compute;
        if let Some(ref url) = req.webhook_receiver_url {
            if !url.starts_with("http://") && !url.starts_with("https://") {
                return Err(AdminError::BadRequest(
                    "webhook_receiver_url must start with http:// or https://".into(),
                ));
            }
            existing.webhook_configured = true;
        }
        existing.generation += 1;
        existing.observed_at_ms = now_ms();
        g.mutation_calls += 1;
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
        let mut g = self
            .inner
            .write()
            .map_err(|_| AdminError::Internal("fake operator lock poisoned".into()))?;
        if g.cubesandboxes
            .remove(&(namespace.to_string(), name.to_string()))
            .is_none()
        {
            return Err(AdminError::NotFound(format!(
                "AgiStackCubeSandbox '{namespace}/{name}' not found"
            )));
        }
        g.mutation_calls += 1;
        Ok(DeclarativeActionReceiptDto {
            request_id: format!("req_{}", Uuid::new_v4().simple()),
            action: "cubesandbox.delete".into(),
            kind: "AgiStackCubeSandbox".into(),
            namespace: namespace.to_string(),
            name: name.to_string(),
            status: "deleted".into(),
            rollback_hint: "Recreate the AgiStackCubeSandbox CR to restore".into(),
            accepted_at_ms: now_ms(),
        })
    }
}
