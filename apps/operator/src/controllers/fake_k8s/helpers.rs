//! Test-fixture seeding and inspection helpers for `FakeK8sApiPort`.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use k8s_openapi::api::apps::v1::{Deployment, DeploymentCondition, DeploymentStatus};
use k8s_openapi::api::autoscaling::v2::HorizontalPodAutoscaler;
use k8s_openapi::api::batch::v1::{Job, JobCondition, JobStatus};
use k8s_openapi::api::core::v1::{Pod, Service};
use k8s_openapi::api::networking::v1::{Ingress, NetworkPolicy};
use k8s_openapi::api::policy::v1::PodDisruptionBudget;
use kube::ResourceExt;

use crate::crd::{
    AgiStackAdminPortal, AgiStackBackup, AgiStackCluster, AgiStackCubeSandbox, AgiStackRestore,
};

use super::{key, utc_to_k8s_time, FakeK8sApiPort, RecordedEvent};

impl FakeK8sApiPort {
    pub fn put_cluster(&self, mut cluster: AgiStackCluster) -> AgiStackCluster {
        let mut st = self.lock();
        let ns = cluster.namespace().unwrap_or_else(|| "default".to_string());
        let name = cluster.name_any();
        cluster.metadata.namespace = Some(ns.clone());
        cluster.metadata.resource_version = Some(st.bump_rv());
        cluster
            .metadata
            .uid
            .get_or_insert_with(|| format!("uid-cluster-{name}"));
        cluster.metadata.generation.get_or_insert(1);
        st.clusters.insert((ns, name), cluster.clone());
        cluster
    }

    pub fn update_cluster_spec<F>(&self, ns: &str, name: &str, mutate: F) -> AgiStackCluster
    where
        F: FnOnce(&mut AgiStackCluster),
    {
        let mut st = self.lock();
        let rv = st.bump_rv();
        let cluster = st.clusters.get_mut(&key(ns, name)).expect("cluster exists");
        mutate(cluster);
        cluster.metadata.generation = Some(cluster.metadata.generation.unwrap_or(1) + 1);
        cluster.metadata.resource_version = Some(rv);
        cluster.clone()
    }

    pub fn cluster(&self, ns: &str, name: &str) -> AgiStackCluster {
        self.lock()
            .clusters
            .get(&key(ns, name))
            .cloned()
            .expect("cluster exists")
    }

    pub fn put_admin_portal(&self, mut portal: AgiStackAdminPortal) -> AgiStackAdminPortal {
        let mut st = self.lock();
        let ns = portal.namespace().unwrap_or_else(|| "default".to_string());
        let name = portal.name_any();
        portal.metadata.namespace = Some(ns.clone());
        portal.metadata.resource_version = Some(st.bump_rv());
        portal
            .metadata
            .uid
            .get_or_insert_with(|| format!("uid-admin-portal-{name}"));
        portal.metadata.generation.get_or_insert(1);
        st.admin_portals.insert((ns, name), portal.clone());
        portal
    }

    pub fn admin_portal(&self, ns: &str, name: &str) -> Option<AgiStackAdminPortal> {
        self.lock().admin_portals.get(&key(ns, name)).cloned()
    }

    pub fn put_cubesandbox(&self, mut cs: AgiStackCubeSandbox) -> AgiStackCubeSandbox {
        let mut st = self.lock();
        let ns = cs.namespace().unwrap_or_else(|| "default".to_string());
        let name = cs.name_any();
        cs.metadata.namespace = Some(ns.clone());
        cs.metadata.resource_version = Some(st.bump_rv());
        cs.metadata
            .uid
            .get_or_insert_with(|| format!("uid-cubesandbox-{name}"));
        cs.metadata.generation.get_or_insert(1);
        st.cubesandboxes.insert((ns, name), cs.clone());
        cs
    }

    pub fn cubesandbox(&self, ns: &str, name: &str) -> Option<AgiStackCubeSandbox> {
        self.lock().cubesandboxes.get(&key(ns, name)).cloned()
    }

    pub fn prune_backup_destination(&self, prune: bool) {
        self.lock().prune_backup_destination = prune;
    }

    pub fn put_backup(&self, mut backup: AgiStackBackup) -> AgiStackBackup {
        let mut st = self.lock();
        let ns = backup.namespace().unwrap_or_else(|| "default".to_string());
        let name = backup.name_any();
        backup.metadata.namespace = Some(ns.clone());
        backup.metadata.resource_version = Some(st.bump_rv());
        backup
            .metadata
            .uid
            .get_or_insert_with(|| format!("uid-backup-{name}"));
        backup.metadata.generation.get_or_insert(1);
        st.backups.insert((ns, name), backup.clone());
        backup
    }

    pub fn backup(&self, ns: &str, name: &str) -> Option<AgiStackBackup> {
        self.lock().backups.get(&key(ns, name)).cloned()
    }

    pub fn remove_backup_immediately(&self, ns: &str, name: &str) {
        self.lock().backups.remove(&key(ns, name));
    }

    pub fn all_backups(&self, ns: &str) -> Vec<AgiStackBackup> {
        self.lock()
            .backups
            .iter()
            .filter(|((k_ns, _), _)| k_ns == ns)
            .map(|(_, b)| b.clone())
            .collect()
    }

    pub fn put_restore(&self, mut restore: AgiStackRestore) -> AgiStackRestore {
        let mut st = self.lock();
        let ns = restore.namespace().unwrap_or_else(|| "default".to_string());
        let name = restore.name_any();
        restore.metadata.namespace = Some(ns.clone());
        restore.metadata.resource_version = Some(st.bump_rv());
        restore
            .metadata
            .uid
            .get_or_insert_with(|| format!("uid-restore-{name}"));
        restore.metadata.generation.get_or_insert(1);
        st.restores.insert((ns, name), restore.clone());
        restore
    }

    pub fn restore(&self, ns: &str, name: &str) -> Option<AgiStackRestore> {
        self.lock().restores.get(&key(ns, name)).cloned()
    }

    pub fn delete_restore(&self, ns: &str, name: &str) {
        self.lock().restores.remove(&key(ns, name));
    }

    pub fn deployment(&self, ns: &str, name: &str) -> Option<Deployment> {
        self.lock().deployments.get(&key(ns, name)).cloned()
    }

    pub fn all_deployments(&self, ns: &str) -> Vec<Deployment> {
        self.lock()
            .deployments
            .iter()
            .filter(|((k_ns, _), _)| k_ns == ns)
            .map(|(_, d)| d.clone())
            .collect()
    }

    pub fn applied_deployments(&self) -> Vec<Deployment> {
        self.lock().applied_deployments.clone()
    }

    pub fn set_deployment_status(
        &self,
        ns: &str,
        name: &str,
        replicas: i32,
        updated_replicas: i32,
        ready_replicas: i32,
    ) {
        let mut st = self.lock();
        let dep = st.deployments.get_mut(&key(ns, name)).expect("dep exists");
        let gen = dep.metadata.generation;
        let unavailable = (replicas - ready_replicas).max(0);
        dep.status = Some(DeploymentStatus {
            observed_generation: gen,
            replicas: Some(replicas),
            updated_replicas: Some(updated_replicas),
            ready_replicas: Some(ready_replicas),
            available_replicas: Some(ready_replicas),
            unavailable_replicas: Some(unavailable),
            ..Default::default()
        });
    }

    pub fn set_deployment_raw_status(&self, ns: &str, name: &str, status: DeploymentStatus) {
        let mut st = self.lock();
        let dep = st.deployments.get_mut(&key(ns, name)).expect("dep exists");
        dep.status = Some(status);
    }

    pub fn set_deployment_observed_generation(&self, ns: &str, name: &str, observed_gen: i64) {
        let mut st = self.lock();
        let dep = st.deployments.get_mut(&key(ns, name)).expect("dep exists");
        dep.status
            .get_or_insert_with(Default::default)
            .observed_generation = Some(observed_gen);
    }

    pub fn set_deployment_progress_deadline_exceeded(&self, ns: &str, name: &str) {
        let mut st = self.lock();
        let dep = st.deployments.get_mut(&key(ns, name)).expect("dep exists");
        dep.status.get_or_insert_with(Default::default).conditions =
            Some(vec![DeploymentCondition {
                type_: "Progressing".to_string(),
                status: "False".to_string(),
                reason: Some("ProgressDeadlineExceeded".to_string()),
                message: Some("ReplicaSet has timed out progressing.".to_string()),
                ..Default::default()
            }]);
    }

    pub fn set_deployment_hpa_replicas(&self, ns: &str, name: &str, replicas: i32) {
        let mut st = self.lock();
        let k = key(ns, name);
        if let Some(dep) = st.deployments.get_mut(&k) {
            if let Some(spec) = dep.spec.as_mut() {
                spec.replicas = Some(replicas);
            }
        }
        st.deployment_operator_owns_replicas.insert(k, false);
    }

    pub fn service(&self, ns: &str, name: &str) -> Option<Service> {
        self.lock().services.get(&key(ns, name)).cloned()
    }

    pub fn all_services(&self, ns: &str) -> Vec<Service> {
        self.lock()
            .services
            .iter()
            .filter(|((k_ns, _), _)| k_ns == ns)
            .map(|(_, s)| s.clone())
            .collect()
    }

    pub fn ingress(&self, ns: &str, name: &str) -> Option<Ingress> {
        self.lock().ingresses.get(&key(ns, name)).cloned()
    }

    pub fn hpa(&self, ns: &str, name: &str) -> Option<HorizontalPodAutoscaler> {
        self.lock().hpas.get(&key(ns, name)).cloned()
    }

    pub fn pdb(&self, ns: &str, name: &str) -> Option<PodDisruptionBudget> {
        self.lock().pdbs.get(&key(ns, name)).cloned()
    }

    pub fn network_policy(&self, ns: &str, name: &str) -> Option<NetworkPolicy> {
        self.lock().network_policies.get(&key(ns, name)).cloned()
    }

    pub fn service_monitor(&self, ns: &str, name: &str) -> Option<serde_json::Value> {
        self.lock().service_monitors.get(&key(ns, name)).cloned()
    }

    pub fn job(&self, ns: &str, name: &str) -> Option<Job> {
        self.lock().jobs.get(&key(ns, name)).cloned()
    }

    pub fn all_jobs(&self, ns: &str) -> Vec<Job> {
        self.lock()
            .jobs
            .iter()
            .filter(|((k_ns, _), _)| k_ns == ns)
            .map(|(_, j)| j.clone())
            .collect()
    }

    pub fn mark_job_succeeded(&self, ns: &str, name: &str, termination_message: Option<String>) {
        let mut st = self.lock();
        let k = key(ns, name);
        let job = st.jobs.get_mut(&k).expect("job exists");
        job.status = Some(JobStatus {
            succeeded: Some(1),
            conditions: Some(vec![JobCondition {
                type_: "Complete".to_string(),
                status: "True".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        });
        if let Some(msg) = termination_message {
            st.job_termination_messages.insert(k, msg);
        }
    }

    pub fn mark_job_failed(
        &self,
        ns: &str,
        name: &str,
        reason: &str,
        termination_message: Option<String>,
    ) {
        let mut st = self.lock();
        let k = key(ns, name);
        let job = st.jobs.get_mut(&k).expect("job exists");
        job.status = Some(JobStatus {
            failed: Some(3),
            conditions: Some(vec![JobCondition {
                type_: "Failed".to_string(),
                status: "True".to_string(),
                reason: Some("BackoffLimitExceeded".to_string()),
                message: Some(reason.to_string()),
                ..Default::default()
            }]),
            ..Default::default()
        });
        if let Some(msg) = termination_message {
            st.job_termination_messages.insert(k, msg);
        }
    }

    pub fn events(&self) -> Vec<RecordedEvent> {
        self.lock().events.clone()
    }

    pub fn mark_job_active(&self, ns: &str, name: &str, active: i32) {
        let mut st = self.lock();
        let k = key(ns, name);
        let job = st.jobs.get_mut(&k).expect("job exists");
        job.status = Some(JobStatus {
            active: Some(active),
            ..Default::default()
        });
    }

    pub fn set_job_pods(&self, ns: &str, job_name: &str, pods: Vec<Pod>) {
        self.lock().job_pods.insert(key(ns, job_name), pods);
    }

    pub fn remove_job(&self, ns: &str, name: &str) {
        let mut st = self.lock();
        let k = key(ns, name);
        st.jobs.remove(&k);
        st.job_pods.remove(&k);
        st.job_termination_messages.remove(&k);
    }

    pub fn mark_backup_deleting(&self, ns: &str, name: &str, now: DateTime<Utc>) {
        if let Some(backup) = self.lock().backups.get_mut(&key(ns, name)) {
            backup.metadata.deletion_timestamp = Some(utc_to_k8s_time(now));
        }
    }

    pub fn annotate_backup(&self, ns: &str, name: &str, k_ann: &str, v_ann: &str) {
        if let Some(backup) = self.lock().backups.get_mut(&key(ns, name)) {
            backup
                .metadata
                .annotations
                .get_or_insert_with(BTreeMap::new)
                .insert(k_ann.to_string(), v_ann.to_string());
        }
    }
}
