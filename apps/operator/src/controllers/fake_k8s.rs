//! Deterministic in-memory `FakeK8sApiPort` for reconciler state-machine unit tests.

mod helpers;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use k8s_openapi::api::apps::v1::Deployment;
use k8s_openapi::api::autoscaling::v2::HorizontalPodAutoscaler;
use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::{ObjectReference, Pod, Service};
use k8s_openapi::api::networking::v1::{Ingress, NetworkPolicy};
use k8s_openapi::api::policy::v1::PodDisruptionBudget;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
use kube::ResourceExt;

use crate::crd::{
    AgiStackAdminPortal, AgiStackAdminPortalStatus, AgiStackBackup, AgiStackBackupStatus,
    AgiStackCluster, AgiStackClusterStatus, AgiStackCubeSandbox, AgiStackCubeSandboxStatus,
    AgiStackRestore, AgiStackRestoreStatus,
};

use super::k8s_port::{K8sApiPort, K8sEventSpec};
use super::ControllerError;

pub(super) type Key = (String, String);

#[derive(Clone, Debug, PartialEq)]
pub struct RecordedEvent {
    pub regarding: ObjectReference,
    pub event: K8sEventSpec,
}

#[derive(Default)]
pub(super) struct FakeState {
    pub(super) next_rv: u64,
    pub(super) clusters: BTreeMap<Key, AgiStackCluster>,
    pub(super) admin_portals: BTreeMap<Key, AgiStackAdminPortal>,
    pub(super) cubesandboxes: BTreeMap<Key, AgiStackCubeSandbox>,
    pub(super) backups: BTreeMap<Key, AgiStackBackup>,
    pub(super) restores: BTreeMap<Key, AgiStackRestore>,
    pub(super) deployments: BTreeMap<Key, Deployment>,
    pub(super) deployment_operator_owns_replicas: BTreeMap<Key, bool>,
    pub(super) applied_deployments: Vec<Deployment>,
    pub(super) services: BTreeMap<Key, Service>,
    pub(super) ingresses: BTreeMap<Key, Ingress>,
    pub(super) hpas: BTreeMap<Key, HorizontalPodAutoscaler>,
    pub(super) pdbs: BTreeMap<Key, PodDisruptionBudget>,
    pub(super) network_policies: BTreeMap<Key, NetworkPolicy>,
    pub(super) service_monitors: BTreeMap<Key, serde_json::Value>,
    pub(super) jobs: BTreeMap<Key, Job>,
    pub(super) job_pods: BTreeMap<Key, Vec<Pod>>,
    pub(super) job_termination_messages: BTreeMap<Key, String>,
    pub(super) events: Vec<RecordedEvent>,
    pub(super) prune_backup_destination: bool,
}

impl FakeState {
    pub(super) fn bump_rv(&mut self) -> String {
        self.next_rv += 1;
        self.next_rv.to_string()
    }
}

pub(super) fn key(ns: &str, name: &str) -> Key {
    (ns.to_string(), name.to_string())
}

pub(super) fn utc_to_k8s_time(dt: DateTime<Utc>) -> Time {
    let ts = k8s_openapi::jiff::Timestamp::from_second(dt.timestamp())
        .unwrap_or(k8s_openapi::jiff::Timestamp::UNIX_EPOCH);
    Time(ts)
}

/// Deterministic in-memory [`K8sApiPort`] implementation for state-machine testing.
#[derive(Clone, Default)]
pub struct FakeK8sApiPort {
    state: Arc<Mutex<FakeState>>,
}

impl FakeK8sApiPort {
    pub fn new() -> Self {
        Self::default()
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, FakeState> {
        self.state.lock().expect("lock fake k8s")
    }
}

#[async_trait]
impl K8sApiPort for FakeK8sApiPort {
    async fn get_cluster(
        &self,
        ns: &str,
        name: &str,
    ) -> Result<Option<AgiStackCluster>, ControllerError> {
        Ok(self.lock().clusters.get(&key(ns, name)).cloned())
    }

    async fn update_cluster_status(
        &self,
        cluster: &AgiStackCluster,
        status: AgiStackClusterStatus,
    ) -> Result<AgiStackCluster, ControllerError> {
        let mut st = self.lock();
        let ns = cluster.namespace().unwrap_or_else(|| "default".to_string());
        let name = cluster.name_any();
        let k = (ns, name.clone());
        let current = st
            .clusters
            .get(&k)
            .ok_or_else(|| ControllerError::Api(format!("cluster '{name}' not found")))?;
        if let (Some(expected_rv), Some(actual_rv)) = (
            cluster.metadata.resource_version.as_deref(),
            current.metadata.resource_version.as_deref(),
        ) {
            if expected_rv != actual_rv {
                return Err(ControllerError::Conflict(format!(
                    "cluster '{name}' resourceVersion mismatch: expected {expected_rv}, actual {actual_rv}"
                )));
            }
        }
        let mut updated = current.clone();
        updated.status = Some(status);
        updated.metadata.resource_version = Some(st.bump_rv());
        st.clusters.insert(k, updated.clone());
        Ok(updated)
    }

    async fn get_backup(
        &self,
        ns: &str,
        name: &str,
    ) -> Result<Option<AgiStackBackup>, ControllerError> {
        Ok(self.lock().backups.get(&key(ns, name)).cloned())
    }

    async fn list_backups(&self, ns: &str) -> Result<Vec<AgiStackBackup>, ControllerError> {
        Ok(self.all_backups(ns))
    }

    async fn create_backup(
        &self,
        ns: &str,
        backup: &AgiStackBackup,
    ) -> Result<AgiStackBackup, ControllerError> {
        let mut st = self.lock();
        let name = backup.name_any();
        let k = key(ns, &name);
        if let Some(existing) = st.backups.get(&k) {
            return Ok(existing.clone());
        }
        let mut created = backup.clone();
        created.metadata.namespace = Some(ns.to_string());
        created.metadata.resource_version = Some(st.bump_rv());
        created
            .metadata
            .uid
            .get_or_insert_with(|| format!("uid-backup-{name}"));
        created.metadata.generation.get_or_insert(1);
        st.backups.insert(k, created.clone());
        Ok(created)
    }

    async fn update_backup_status(
        &self,
        backup: &AgiStackBackup,
        mut status: AgiStackBackupStatus,
    ) -> Result<AgiStackBackup, ControllerError> {
        let mut st = self.lock();
        if st.prune_backup_destination {
            status.resolved_destination = None;
        }
        let ns = backup.namespace().unwrap_or_else(|| "default".to_string());
        let name = backup.name_any();
        let k = (ns, name.clone());
        let current = st
            .backups
            .get(&k)
            .ok_or_else(|| ControllerError::Api(format!("backup '{name}' not found")))?;
        let mut updated = current.clone();
        updated.status = Some(status);
        updated.metadata.resource_version = Some(st.bump_rv());
        st.backups.insert(k, updated.clone());
        Ok(updated)
    }

    async fn patch_backup_finalizers(
        &self,
        backup: &AgiStackBackup,
        finalizers: Vec<String>,
    ) -> Result<AgiStackBackup, ControllerError> {
        let mut st = self.lock();
        let ns = backup.namespace().unwrap_or_else(|| "default".to_string());
        let name = backup.name_any();
        let k = key(&ns, &name);
        let current = st
            .backups
            .get(&k)
            .ok_or_else(|| ControllerError::Api(format!("backup '{name}' not found")))?;
        let observed_fin = backup.metadata.finalizers.as_deref().unwrap_or_default();
        let current_fin = current.metadata.finalizers.as_deref().unwrap_or_default();
        if !observed_fin.is_empty() {
            if observed_fin != current_fin {
                return Err(ControllerError::Conflict(format!(
                    "finalizers modified concurrently on backup '{name}'"
                )));
            }
        } else if let Some(ref obs_rv) = backup.metadata.resource_version {
            if current.metadata.resource_version.as_deref() != Some(obs_rv.as_str()) {
                return Err(ControllerError::Conflict(format!(
                    "resourceVersion mismatch patching finalizers on backup '{name}'"
                )));
            }
        }
        let mut updated = current.clone();
        updated.metadata.finalizers = (!finalizers.is_empty()).then_some(finalizers);
        updated.metadata.resource_version = Some(st.bump_rv());
        if updated.metadata.deletion_timestamp.is_some()
            && updated
                .metadata
                .finalizers
                .as_deref()
                .unwrap_or_default()
                .is_empty()
        {
            st.backups.remove(&k);
        } else {
            st.backups.insert(k, updated.clone());
        }
        Ok(updated)
    }

    async fn delete_backup(&self, ns: &str, name: &str) -> Result<(), ControllerError> {
        let mut st = self.lock();
        let k = key(ns, name);
        if let Some(existing) = st.backups.get_mut(&k) {
            let has_fin = !existing
                .metadata
                .finalizers
                .as_deref()
                .unwrap_or_default()
                .is_empty();
            if has_fin {
                existing
                    .metadata
                    .deletion_timestamp
                    .get_or_insert_with(|| utc_to_k8s_time(Utc::now()));
            } else {
                st.backups.remove(&k);
            }
        }
        Ok(())
    }

    async fn get_restore(
        &self,
        ns: &str,
        name: &str,
    ) -> Result<Option<AgiStackRestore>, ControllerError> {
        Ok(self.lock().restores.get(&key(ns, name)).cloned())
    }

    async fn update_restore_status(
        &self,
        restore: &AgiStackRestore,
        status: AgiStackRestoreStatus,
    ) -> Result<AgiStackRestore, ControllerError> {
        let mut st = self.lock();
        let ns = restore.namespace().unwrap_or_else(|| "default".to_string());
        let name = restore.name_any();
        let k = (ns, name.clone());
        let current = st
            .restores
            .get(&k)
            .ok_or_else(|| ControllerError::Api(format!("restore '{name}' not found")))?;
        let mut updated = current.clone();
        updated.status = Some(status);
        updated.metadata.resource_version = Some(st.bump_rv());
        st.restores.insert(k, updated.clone());
        Ok(updated)
    }

    async fn get_admin_portal(
        &self,
        ns: &str,
        name: &str,
    ) -> Result<Option<AgiStackAdminPortal>, ControllerError> {
        Ok(self.lock().admin_portals.get(&key(ns, name)).cloned())
    }

    async fn update_admin_portal_status(
        &self,
        portal: &AgiStackAdminPortal,
        status: AgiStackAdminPortalStatus,
    ) -> Result<AgiStackAdminPortal, ControllerError> {
        let mut st = self.lock();
        let ns = portal.namespace().unwrap_or_else(|| "default".to_string());
        let name = portal.name_any();
        let k = (ns, name.clone());
        let current = st
            .admin_portals
            .get(&k)
            .ok_or_else(|| ControllerError::Api(format!("admin portal '{name}' not found")))?;
        if let (Some(expected_rv), Some(actual_rv)) = (
            portal.metadata.resource_version.as_deref(),
            current.metadata.resource_version.as_deref(),
        ) {
            if expected_rv != actual_rv {
                return Err(ControllerError::Conflict(format!(
                    "admin portal '{name}' resourceVersion mismatch: expected {expected_rv}, actual {actual_rv}"
                )));
            }
        }
        let mut updated = current.clone();
        updated.status = Some(status);
        updated.metadata.resource_version = Some(st.bump_rv());
        st.admin_portals.insert(k, updated.clone());
        Ok(updated)
    }

    async fn get_cubesandbox(
        &self,
        ns: &str,
        name: &str,
    ) -> Result<Option<AgiStackCubeSandbox>, ControllerError> {
        Ok(self.lock().cubesandboxes.get(&key(ns, name)).cloned())
    }

    async fn update_cubesandbox_status(
        &self,
        cs: &AgiStackCubeSandbox,
        status: AgiStackCubeSandboxStatus,
    ) -> Result<AgiStackCubeSandbox, ControllerError> {
        let mut st = self.lock();
        let ns = cs.namespace().unwrap_or_else(|| "default".to_string());
        let name = cs.name_any();
        let k = (ns, name.clone());
        let current = st
            .cubesandboxes
            .get(&k)
            .ok_or_else(|| ControllerError::Api(format!("cubesandbox '{name}' not found")))?;
        if let (Some(expected_rv), Some(actual_rv)) = (
            cs.metadata.resource_version.as_deref(),
            current.metadata.resource_version.as_deref(),
        ) {
            if expected_rv != actual_rv {
                return Err(ControllerError::Conflict(format!(
                    "cubesandbox '{name}' resourceVersion mismatch: expected {expected_rv}, actual {actual_rv}"
                )));
            }
        }
        let mut updated = current.clone();
        updated.status = Some(status);
        updated.metadata.resource_version = Some(st.bump_rv());
        st.cubesandboxes.insert(k, updated.clone());
        Ok(updated)
    }

    async fn get_deployment(
        &self,
        ns: &str,
        name: &str,
    ) -> Result<Option<Deployment>, ControllerError> {
        Ok(self.lock().deployments.get(&key(ns, name)).cloned())
    }

    async fn apply_deployment(
        &self,
        ns: &str,
        deployment: &Deployment,
    ) -> Result<Deployment, ControllerError> {
        let mut st = self.lock();
        let k = key(ns, &deployment.name_any());
        st.applied_deployments.push(deployment.clone());

        let existing = st.deployments.get(&k).cloned();
        let prev_op_owned = st
            .deployment_operator_owns_replicas
            .get(&k)
            .copied()
            .unwrap_or(false);
        let mut merged = deployment.clone();
        merged.metadata.namespace = Some(ns.to_string());

        match merged.spec.as_ref().and_then(|s| s.replicas) {
            Some(_) => {
                st.deployment_operator_owns_replicas.insert(k.clone(), true);
            }
            None => {
                let existing_replicas = existing
                    .as_ref()
                    .and_then(|d| d.spec.as_ref())
                    .and_then(|s| s.replicas);
                let resolved = if !prev_op_owned {
                    existing_replicas.or(Some(1))
                } else {
                    Some(1)
                };
                if let Some(spec) = merged.spec.as_mut() {
                    spec.replicas = resolved;
                }
                st.deployment_operator_owns_replicas
                    .insert(k.clone(), false);
            }
        }

        let spec_changed = existing
            .as_ref()
            .map(|e| e.spec != merged.spec)
            .unwrap_or(true);
        let prev_gen = existing
            .as_ref()
            .and_then(|e| e.metadata.generation)
            .unwrap_or(0);
        merged.metadata.generation = Some(if spec_changed {
            prev_gen + 1
        } else {
            prev_gen.max(1)
        });
        merged.status = existing.and_then(|e| e.status);
        st.deployments.insert(k, merged.clone());
        Ok(merged)
    }

    async fn apply_service(&self, ns: &str, service: &Service) -> Result<Service, ControllerError> {
        self.lock()
            .services
            .insert(key(ns, &service.name_any()), service.clone());
        Ok(service.clone())
    }

    async fn apply_ingress(&self, ns: &str, ingress: &Ingress) -> Result<Ingress, ControllerError> {
        self.lock()
            .ingresses
            .insert(key(ns, &ingress.name_any()), ingress.clone());
        Ok(ingress.clone())
    }

    async fn delete_ingress(&self, ns: &str, name: &str) -> Result<(), ControllerError> {
        self.lock().ingresses.remove(&key(ns, name));
        Ok(())
    }

    async fn get_hpa(
        &self,
        ns: &str,
        name: &str,
    ) -> Result<Option<HorizontalPodAutoscaler>, ControllerError> {
        Ok(self.lock().hpas.get(&key(ns, name)).cloned())
    }

    async fn apply_hpa(
        &self,
        ns: &str,
        hpa: &HorizontalPodAutoscaler,
    ) -> Result<HorizontalPodAutoscaler, ControllerError> {
        self.lock()
            .hpas
            .insert(key(ns, &hpa.name_any()), hpa.clone());
        Ok(hpa.clone())
    }

    async fn delete_hpa(&self, ns: &str, name: &str) -> Result<(), ControllerError> {
        self.lock().hpas.remove(&key(ns, name));
        Ok(())
    }

    async fn apply_pdb(
        &self,
        ns: &str,
        pdb: &PodDisruptionBudget,
    ) -> Result<PodDisruptionBudget, ControllerError> {
        self.lock()
            .pdbs
            .insert(key(ns, &pdb.name_any()), pdb.clone());
        Ok(pdb.clone())
    }

    async fn delete_pdb(&self, ns: &str, name: &str) -> Result<(), ControllerError> {
        self.lock().pdbs.remove(&key(ns, name));
        Ok(())
    }

    async fn apply_network_policy(
        &self,
        ns: &str,
        np: &NetworkPolicy,
    ) -> Result<NetworkPolicy, ControllerError> {
        self.lock()
            .network_policies
            .insert(key(ns, &np.name_any()), np.clone());
        Ok(np.clone())
    }

    async fn delete_network_policy(&self, ns: &str, name: &str) -> Result<(), ControllerError> {
        self.lock().network_policies.remove(&key(ns, name));
        Ok(())
    }

    async fn apply_service_monitor(
        &self,
        ns: &str,
        name: &str,
        service_monitor: &serde_json::Value,
    ) -> Result<(), ControllerError> {
        self.lock()
            .service_monitors
            .insert(key(ns, name), service_monitor.clone());
        Ok(())
    }

    async fn delete_service_monitor(&self, ns: &str, name: &str) -> Result<(), ControllerError> {
        self.lock().service_monitors.remove(&key(ns, name));
        Ok(())
    }

    async fn get_job(&self, ns: &str, name: &str) -> Result<Option<Job>, ControllerError> {
        Ok(self.lock().jobs.get(&key(ns, name)).cloned())
    }

    async fn create_job(&self, ns: &str, job: &Job) -> Result<Job, ControllerError> {
        let mut st = self.lock();
        let k = key(ns, &job.name_any());
        if let Some(existing) = st.jobs.get(&k) {
            return Ok(existing.clone());
        }
        let mut created = job.clone();
        created.metadata.namespace = Some(ns.to_string());
        st.jobs.insert(k, created.clone());
        Ok(created)
    }

    async fn get_job_termination_message(
        &self,
        ns: &str,
        job_name: &str,
    ) -> Result<Option<String>, ControllerError> {
        Ok(self
            .lock()
            .job_termination_messages
            .get(&key(ns, job_name))
            .cloned())
    }

    async fn list_job_pods(&self, ns: &str, job_name: &str) -> Result<Vec<Pod>, ControllerError> {
        Ok(self
            .lock()
            .job_pods
            .get(&key(ns, job_name))
            .cloned()
            .unwrap_or_default())
    }

    async fn emit_event(
        &self,
        regarding: &ObjectReference,
        event: K8sEventSpec,
    ) -> Result<(), ControllerError> {
        self.lock().events.push(RecordedEvent {
            regarding: regarding.clone(),
            event,
        });
        Ok(())
    }
}
