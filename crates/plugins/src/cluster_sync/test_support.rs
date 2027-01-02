//! In-memory mock `PluginClusterStateStore` for offline dual-replica tests.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::cluster_backend::*;

struct MockStateInner {
    head: ClusterHeadRecord,
    artifacts: BTreeMap<String, ClusterArtifactRecord>,
    packages: BTreeMap<String, ClusterDesiredPackageRecord>,
    retired_revisions: BTreeMap<String, i64>,
    rows: BTreeMap<String, ClusterDesiredRowRecord>,
    publishers: BTreeMap<String, ClusterTrustedPublisherRecord>,
    indexes: BTreeMap<String, ClusterMarketIndexRecord>,
    exemptions: BTreeMap<String, ClusterCompatExemptionRecord>,
    tasks: Vec<ClusterTaskRecord>,
    hub_logs: Vec<ClusterHubLogRecord>,
    replicas: BTreeMap<String, ClusterReplicaStateRecord>,
    other_profile_refs: BTreeMap<String, i64>,
    now_ms: i64,
    next_log_seq: i64,
    force_renew_false: bool,
    force_renew_error_once: bool,
    fail_artifact: Option<String>,
    force_commit_error: Option<String>,
    force_commit_conflict_once: bool,
}

pub(super) struct MockStateStore {
    inner: Mutex<MockStateInner>,
}

impl MockStateStore {
    pub(super) fn new(project_id: &str, profile_name: &str) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(MockStateInner {
                head: ClusterHeadRecord {
                    project_id: project_id.into(),
                    profile_name: profile_name.into(),
                    desired_revision: 0,
                    patch_schema_version: 2,
                    bundles_json: json!([]),
                    cascade_disabled_json: json!({}),
                    bootstrap_status: ClusterBootstrapStatus::Pending,
                    bootstrap_meta_json: json!({}),
                    trust_generation: 1,
                    updated_at_ms: 1_000,
                    updated_by: None,
                },
                artifacts: BTreeMap::new(),
                packages: BTreeMap::new(),
                retired_revisions: BTreeMap::new(),
                rows: BTreeMap::new(),
                publishers: BTreeMap::new(),
                indexes: BTreeMap::new(),
                exemptions: BTreeMap::new(),
                tasks: Vec::new(),
                hub_logs: Vec::new(),
                replicas: BTreeMap::new(),
                other_profile_refs: BTreeMap::new(),
                now_ms: 10_000,
                next_log_seq: 1,
                force_renew_false: false,
                force_renew_error_once: false,
                fail_artifact: None,
                force_commit_error: None,
                force_commit_conflict_once: false,
            }),
        })
    }

    pub(super) fn set_other_profile_refs(&self, plugin_id: &str, count: i64) {
        self.inner
            .lock()
            .unwrap()
            .other_profile_refs
            .insert(plugin_id.into(), count);
    }

    pub(super) fn advance_clock_ms(&self, delta: i64) {
        self.inner.lock().unwrap().now_ms += delta;
    }

    pub(super) fn set_force_renew_false(&self, val: bool) {
        self.inner.lock().unwrap().force_renew_false = val;
    }

    pub(super) fn set_force_renew_error_once(&self, val: bool) {
        self.inner.lock().unwrap().force_renew_error_once = val;
    }

    pub(super) fn fail_artifact(&self, sha: Option<&str>) {
        self.inner.lock().unwrap().fail_artifact = sha.map(str::to_owned);
    }

    pub(super) fn set_force_commit_error(&self, err: Option<String>) {
        self.inner.lock().unwrap().force_commit_error = err;
    }

    pub(super) fn set_force_commit_conflict_once(&self, val: bool) {
        self.inner.lock().unwrap().force_commit_conflict_once = val;
    }

    pub(super) fn set_row_enabled(
        &self,
        row_id: &str,
        plugin_id: &str,
        source: ClusterRowSource,
        enabled: bool,
    ) {
        let mut g = self.inner.lock().unwrap();
        let now = g.now_ms;
        let entry = g
            .rows
            .entry(row_id.into())
            .or_insert_with(|| ClusterDesiredRowRecord {
                row_id: row_id.into(),
                plugin_id: plugin_id.into(),
                instance_key: None,
                source,
                enabled,
                config_json: json!({}),
                config_revision: 1,
                granted_permissions_json: None,
                updated_at_ms: now,
            });
        entry.enabled = enabled;
        g.head.desired_revision += 1;
    }

    pub(super) fn remove_trusted_publisher(&self, key_id: &str) {
        let mut g = self.inner.lock().unwrap();
        g.publishers.remove(key_id);
        g.head.trust_generation += 1;
        g.head.desired_revision += 1;
    }

    pub(super) fn insert_unreachable_package(&self, plugin_id: &str) {
        let mut g = self.inner.lock().unwrap();
        let now = g.now_ms;
        let project_id = g.head.project_id.clone();
        let sha = "e".repeat(64);
        g.artifacts.insert(
            sha.clone(),
            ClusterArtifactRecord {
                project_id,
                archive_sha256: sha.clone(),
                storage_generation: 1,
                gc_state: ClusterArtifactGcState::Active,
                dir_sha256: "f".repeat(64),
                plugin_id: plugin_id.into(),
                version: "1.0.0".into(),
                schema_version: "2".into(),
                runtime_kind: "declarative".into(),
                parallel: false,
                signer_key_id: None,
                package_trust_json: json!({}),
                manifest_json: json!({}),
                s3_object_key: format!("missing/{sha}.g1.agipkg"),
                archive_bytes: 128,
                created_at_ms: now,
                gc_after_ms: None,
            },
        );
        g.packages.insert(
            plugin_id.into(),
            ClusterDesiredPackageRecord {
                plugin_id: plugin_id.into(),
                installation_id: "inst-missing".into(),
                parallel_revision: 1,
                current_archive_sha256: sha,
                current_dir_sha256: "f".repeat(64),
                current_version: "1.0.0".into(),
                previous_archive_sha256: None,
                previous_dir_sha256: None,
                previous_version: None,
                source: "test".into(),
                unavailable_optional_json: json!([]),
                updated_at_ms: now,
            },
        );
        g.head.desired_revision += 1;
    }

    pub(super) fn seed_trusted_publisher(&self, key_id: &str, public_key_ed25519: &str) {
        self.inner.lock().unwrap().publishers.insert(
            key_id.into(),
            ClusterTrustedPublisherRecord {
                key_id: key_id.into(),
                public_key_ed25519: public_key_ed25519.trim().into(),
                label: "Seeded".into(),
                created_at_ms: 1_000,
            },
        );
    }
}

#[async_trait]
impl PluginClusterStateStore for MockStateStore {
    async fn server_now_ms(&self) -> Result<i64, String> {
        Ok(self.inner.lock().unwrap().now_ms)
    }
    async fn ensure_head(&self) -> Result<ClusterHeadRecord, String> {
        Ok(self.inner.lock().unwrap().head.clone())
    }
    async fn get_head(&self) -> Result<Option<ClusterHeadRecord>, String> {
        Ok(Some(self.inner.lock().unwrap().head.clone()))
    }
    async fn get_desired_snapshot(&self) -> Result<Option<ClusterDesiredSnapshot>, String> {
        let g = self.inner.lock().unwrap();
        Ok(Some(ClusterDesiredSnapshot {
            head: g.head.clone(),
            packages: g.packages.values().cloned().collect(),
            rows: g.rows.values().cloned().collect(),
            trusted_publishers: g.publishers.values().cloned().collect(),
            market_indexes: g.indexes.values().cloned().collect(),
            compat_exemptions: g.exemptions.values().cloned().collect(),
        }))
    }
    async fn commit_desired_mutation(
        &self,
        m: &ClusterDesiredMutation,
    ) -> Result<ClusterCommitOutcome, String> {
        let mut g = self.inner.lock().unwrap();
        if let Some(err) = g.force_commit_error.clone() {
            return Err(err);
        }
        if g.force_commit_conflict_once {
            g.force_commit_conflict_once = false;
            return Ok(ClusterCommitOutcome::RevisionConflict {
                current_revision: g.head.desired_revision + 1,
            });
        }
        if g.head.desired_revision != m.expected_desired_revision {
            return Ok(ClusterCommitOutcome::RevisionConflict {
                current_revision: g.head.desired_revision,
            });
        }
        for (sha, exp_gen) in &m.activate_artifacts {
            let Some(art) = g.artifacts.get_mut(sha) else {
                return Ok(ClusterCommitOutcome::ArtifactGenerationPreempted {
                    archive_sha256: sha.clone(),
                    expected_generation: *exp_gen,
                });
            };
            if art.storage_generation != *exp_gen {
                return Ok(ClusterCommitOutcome::ArtifactGenerationPreempted {
                    archive_sha256: sha.clone(),
                    expected_generation: *exp_gen,
                });
            }
            art.gc_state = ClusterArtifactGcState::Active;
            art.gc_after_ms = None;
        }
        for pkg in &m.upsert_packages {
            let mut pkg = pkg.clone();
            if let Some(last) = g.retired_revisions.get(&pkg.plugin_id) {
                pkg.parallel_revision = pkg.parallel_revision.max(last + 1);
            }
            g.packages.insert(pkg.plugin_id.clone(), pkg);
        }
        for pid in &m.delete_packages {
            if let Some(pkg) = g.packages.remove(pid) {
                g.retired_revisions
                    .insert(pid.clone(), pkg.parallel_revision);
            }
        }
        for row in &m.upsert_rows {
            g.rows.insert(row.row_id.clone(), row.clone());
        }
        for rid in &m.delete_rows {
            g.rows.remove(rid);
        }
        let trust_changed = !m.upsert_publishers.is_empty() || !m.delete_publishers.is_empty();
        for p in &m.upsert_publishers {
            g.publishers.insert(p.key_id.clone(), p.clone());
        }
        for k in &m.delete_publishers {
            g.publishers.remove(k);
        }
        for idx in &m.upsert_market_indexes {
            g.indexes.insert(idx.index_id.clone(), idx.clone());
        }
        for id in &m.delete_market_indexes {
            g.indexes.remove(id);
        }
        for ex in &m.upsert_compat_exemptions {
            g.exemptions.insert(ex.plugin_id.clone(), ex.clone());
        }
        for pid in &m.delete_compat_exemptions {
            g.exemptions.remove(pid);
        }
        if let Some(b) = &m.bundles_json {
            g.head.bundles_json = b.clone();
        }
        if let Some(c) = &m.cascade_disabled_json {
            g.head.cascade_disabled_json = c.clone();
        }
        if let Some(bs) = m.bootstrap_status {
            g.head.bootstrap_status = bs;
        }
        if let Some(bm) = &m.bootstrap_meta_json {
            g.head.bootstrap_meta_json = bm.clone();
        }
        g.head.desired_revision += 1;
        if trust_changed {
            g.head.trust_generation += 1;
        }
        g.head.updated_at_ms = g.now_ms;
        Ok(ClusterCommitOutcome::Committed(g.head.clone()))
    }
    async fn reserve_artifact_generation(
        &self,
        input: &ClusterReserveArtifactInput,
    ) -> Result<ClusterReserveArtifactOutcome, String> {
        let mut g = self.inner.lock().unwrap();
        if let Some(existing) = g.artifacts.get(&input.archive_sha256).cloned() {
            if existing.gc_state == ClusterArtifactGcState::Active {
                return Ok(ClusterReserveArtifactOutcome::AlreadyActive(existing));
            }
            return Ok(ClusterReserveArtifactOutcome::MustUpload {
                record: existing,
                reallocated_from_tombstone: false,
            });
        }
        let rec = ClusterArtifactRecord {
            project_id: g.head.project_id.clone(),
            archive_sha256: input.archive_sha256.clone(),
            storage_generation: 1,
            gc_state: ClusterArtifactGcState::Staging,
            dir_sha256: input.dir_sha256.clone(),
            plugin_id: input.plugin_id.clone(),
            version: input.version.clone(),
            schema_version: input.schema_version.clone(),
            runtime_kind: input.runtime_kind.clone(),
            parallel: input.parallel,
            signer_key_id: input.signer_key_id.clone(),
            package_trust_json: input.package_trust_json.clone(),
            manifest_json: input.manifest_json.clone(),
            s3_object_key: format!("plugins/v1/{}.g1.agipkg", input.archive_sha256),
            archive_bytes: input.archive_bytes,
            created_at_ms: g.now_ms,
            gc_after_ms: None,
        };
        g.artifacts
            .insert(input.archive_sha256.clone(), rec.clone());
        Ok(ClusterReserveArtifactOutcome::MustUpload {
            record: rec,
            reallocated_from_tombstone: false,
        })
    }
    async fn get_artifact(
        &self,
        archive_sha256: &str,
    ) -> Result<Option<ClusterArtifactRecord>, String> {
        let g = self.inner.lock().unwrap();
        if g.fail_artifact.as_deref() == Some(archive_sha256) {
            return Err("artifact metadata unavailable".into());
        }
        Ok(g.artifacts.get(archive_sha256).cloned())
    }
    async fn enqueue_task(
        &self,
        input: &ClusterEnqueueTaskInput,
    ) -> Result<ClusterEnqueueTaskOutcome, String> {
        let mut g = self.inner.lock().unwrap();
        if let Some(idem) = input.idempotency_key.as_deref() {
            if let Some(existing) = g
                .tasks
                .iter()
                .find(|t| t.idempotency_key.as_deref() == Some(idem))
            {
                return Ok(ClusterEnqueueTaskOutcome::Deduplicated(existing.clone()));
            }
        }
        if g.tasks.iter().any(|t| {
            t.plugin_id == input.plugin_id
                && matches!(
                    t.status,
                    ClusterTaskStatus::Pending | ClusterTaskStatus::Running
                )
        }) {
            return Ok(ClusterEnqueueTaskOutcome::ActivePluginConflict);
        }
        let rec = ClusterTaskRecord {
            task_id: input.task_id.clone(),
            project_id: g.head.project_id.clone(),
            profile_name: g.head.profile_name.clone(),
            batch_id: input.batch_id.clone(),
            plugin_id: input.plugin_id.clone(),
            operation: input.operation,
            idempotency_key: input.idempotency_key.clone(),
            expected_patch_revision: input.expected_patch_revision,
            request_json: input.request_json.clone(),
            status: ClusterTaskStatus::Pending,
            claimed_by_replica: None,
            lease_epoch: 0,
            lease_expires_at_ms: None,
            attempt_count: 0,
            target_desired_revision: None,
            result_json: None,
            error_message: None,
            log_lines_json: json!([]),
            created_at_ms: g.now_ms,
            started_at_ms: None,
            finished_at_ms: None,
        };
        g.tasks.push(rec.clone());
        Ok(ClusterEnqueueTaskOutcome::Enqueued(rec))
    }
    async fn claim_next_task(
        &self,
        replica_id: &str,
        lease_ttl_ms: i64,
        max_attempts: i32,
    ) -> Result<Option<ClusterTaskRecord>, String> {
        let mut g = self.inner.lock().unwrap();
        let now = g.now_ms;
        if let Some(running) = g
            .tasks
            .iter_mut()
            .find(|t| t.status == ClusterTaskStatus::Running)
        {
            if running.lease_expires_at_ms.is_some_and(|exp| exp >= now)
                || running.attempt_count >= max_attempts
            {
                return Ok(None);
            }
            running.claimed_by_replica = Some(replica_id.into());
            running.lease_epoch += 1;
            running.attempt_count += 1;
            running.lease_expires_at_ms = Some(now + lease_ttl_ms);
            return Ok(Some(running.clone()));
        }
        let Some(pending) = g
            .tasks
            .iter_mut()
            .find(|t| t.status == ClusterTaskStatus::Pending)
        else {
            return Ok(None);
        };
        pending.status = ClusterTaskStatus::Running;
        pending.claimed_by_replica = Some(replica_id.into());
        pending.lease_epoch += 1;
        pending.attempt_count += 1;
        pending.started_at_ms = Some(now);
        pending.lease_expires_at_ms = Some(now + lease_ttl_ms);
        Ok(Some(pending.clone()))
    }
    async fn renew_task_lease(
        &self,
        task_id: &str,
        replica_id: &str,
        expected_epoch: i64,
        lease_ttl_ms: i64,
    ) -> Result<bool, String> {
        let mut g = self.inner.lock().unwrap();
        if g.force_renew_error_once {
            g.force_renew_error_once = false;
            return Err("transient pg timeout".into());
        }
        if g.force_renew_false {
            return Ok(false);
        }
        let now = g.now_ms;
        if let Some(t) = g.tasks.iter_mut().find(|t| {
            t.task_id == task_id
                && t.status == ClusterTaskStatus::Running
                && t.claimed_by_replica.as_deref() == Some(replica_id)
                && t.lease_epoch == expected_epoch
        }) {
            t.lease_expires_at_ms = Some(now + lease_ttl_ms);
            return Ok(true);
        }
        Ok(false)
    }
    async fn append_task_log(
        &self,
        task_id: &str,
        replica_id: &str,
        expected_epoch: i64,
        line: &str,
    ) -> Result<bool, String> {
        let mut g = self.inner.lock().unwrap();
        if let Some(t) = g.tasks.iter_mut().find(|t| {
            t.task_id == task_id
                && t.claimed_by_replica.as_deref() == Some(replica_id)
                && t.lease_epoch == expected_epoch
        }) {
            if let Some(arr) = t.log_lines_json.as_array_mut() {
                arr.push(Value::String(line.into()));
            }
            return Ok(true);
        }
        Ok(false)
    }
    async fn finish_task(
        &self,
        input: &ClusterFinishTaskInput,
    ) -> Result<Option<ClusterTaskRecord>, String> {
        let mut g = self.inner.lock().unwrap();
        let now = g.now_ms;
        if let Some(t) = g.tasks.iter_mut().find(|t| {
            t.task_id == input.task_id
                && t.status == ClusterTaskStatus::Running
                && t.claimed_by_replica.as_deref() == Some(input.replica_id.as_str())
                && t.lease_epoch == input.expected_epoch
        }) {
            t.status = input.final_status;
            t.target_desired_revision = input.target_desired_revision;
            t.result_json = input.result_json.clone();
            t.error_message = input.error_message.clone();
            t.finished_at_ms = Some(now);
            t.lease_expires_at_ms = None;
            return Ok(Some(t.clone()));
        }
        Ok(None)
    }
    async fn cancel_task(
        &self,
        task_id: &str,
        reason: &str,
    ) -> Result<Option<ClusterTaskRecord>, String> {
        let mut g = self.inner.lock().unwrap();
        let now = g.now_ms;
        if let Some(t) = g
            .tasks
            .iter_mut()
            .find(|t| t.task_id == task_id && t.status == ClusterTaskStatus::Pending)
        {
            t.status = ClusterTaskStatus::Cancelled;
            t.error_message = Some(reason.into());
            t.finished_at_ms = Some(now);
            return Ok(Some(t.clone()));
        }
        Ok(None)
    }
    async fn fail_exhausted_expired_tasks(
        &self,
        max_attempts: i32,
        reason: &str,
    ) -> Result<u64, String> {
        let mut g = self.inner.lock().unwrap();
        let now = g.now_ms;
        let mut n = 0;
        for t in &mut g.tasks {
            if t.status == ClusterTaskStatus::Running
                && t.attempt_count >= max_attempts
                && t.lease_expires_at_ms.is_some_and(|exp| exp < now)
            {
                t.status = ClusterTaskStatus::Failed;
                t.error_message = Some(reason.into());
                t.finished_at_ms = Some(now);
                t.lease_expires_at_ms = None;
                n += 1;
            }
        }
        Ok(n)
    }
    async fn get_task(&self, task_id: &str) -> Result<Option<ClusterTaskRecord>, String> {
        Ok(self
            .inner
            .lock()
            .unwrap()
            .tasks
            .iter()
            .find(|t| t.task_id == task_id)
            .cloned())
    }
    async fn list_tasks(&self, limit: i64) -> Result<Vec<ClusterTaskRecord>, String> {
        let g = self.inner.lock().unwrap();
        Ok(g.tasks.iter().rev().take(limit as usize).cloned().collect())
    }
    async fn append_hub_log(
        &self,
        entry: &ClusterNewHubLog,
    ) -> Result<ClusterHubLogRecord, String> {
        let mut g = self.inner.lock().unwrap();
        let rec = ClusterHubLogRecord {
            seq: g.next_log_seq,
            project_id: g.head.project_id.clone(),
            profile_name: g.head.profile_name.clone(),
            replica_id: entry.replica_id.clone(),
            plugin_id: entry.plugin_id.clone(),
            action: entry.action.clone(),
            level: entry.level.clone(),
            message: entry.message.clone(),
            created_at_ms: g.now_ms,
        };
        g.next_log_seq += 1;
        g.hub_logs.push(rec.clone());
        Ok(rec)
    }
    async fn list_hub_logs(&self, limit: i64) -> Result<Vec<ClusterHubLogRecord>, String> {
        let g = self.inner.lock().unwrap();
        Ok(g.hub_logs
            .iter()
            .rev()
            .take(limit as usize)
            .cloned()
            .collect())
    }
    async fn upsert_replica_state(
        &self,
        input: &ClusterUpsertReplicaStateInput,
    ) -> Result<ClusterReplicaStateRecord, String> {
        let mut g = self.inner.lock().unwrap();
        let rec = ClusterReplicaStateRecord {
            project_id: g.head.project_id.clone(),
            profile_name: g.head.profile_name.clone(),
            replica_id: input.replica_id.clone(),
            boot_id: input.boot_id.clone(),
            host_version: input.host_version.clone(),
            applied_revision: input.applied_revision,
            applied_trust_generation: input.applied_trust_generation,
            sync_phase: input.sync_phase,
            plugins_json: input.plugins_json.clone(),
            last_error: input.last_error.clone(),
            last_sync_ms: input.last_sync_ms,
            heartbeat_at_ms: g.now_ms,
            lease_expires_at_ms: g.now_ms + input.lease_ttl_ms,
        };
        g.replicas.insert(input.replica_id.clone(), rec.clone());
        Ok(rec)
    }
    async fn mark_replica_draining(
        &self,
        replica_id: &str,
        _boot_id: &str,
    ) -> Result<bool, String> {
        let mut g = self.inner.lock().unwrap();
        if let Some(r) = g.replicas.get_mut(replica_id) {
            r.sync_phase = ClusterSyncPhase::Draining;
            return Ok(true);
        }
        Ok(false)
    }
    async fn list_live_replicas(&self) -> Result<Vec<ClusterReplicaStateRecord>, String> {
        let g = self.inner.lock().unwrap();
        Ok(g.replicas.values().cloned().collect())
    }
    async fn aggregate_cluster_sync(&self) -> Result<ClusterSyncSummary, String> {
        let g = self.inner.lock().unwrap();
        let replicas: Vec<_> = g.replicas.values().cloned().collect();
        Ok(ClusterSyncSummary {
            desired_revision: g.head.desired_revision,
            active_replicas: replicas.len(),
            synced_replicas: replicas
                .iter()
                .filter(|r| r.sync_phase == ClusterSyncPhase::Synced)
                .count(),
            syncing_replicas: 0,
            degraded_replicas: replicas
                .iter()
                .filter(|r| r.sync_phase == ClusterSyncPhase::Degraded)
                .count(),
            status: ClusterSyncStatus::Synced,
            replicas,
        })
    }
    async fn stage_unreferenced_for_gc(
        &self,
        _opts: ClusterStageGcOptions,
    ) -> Result<Vec<ClusterS3GcQueueEntry>, String> {
        Ok(Vec::new())
    }
    async fn claim_gc_queue_batch(
        &self,
        _worker_id: &str,
        _lease_ttl_ms: i64,
        _limit: i64,
    ) -> Result<Vec<ClusterS3GcQueueEntry>, String> {
        Ok(Vec::new())
    }
    async fn release_gc_lease(
        &self,
        _archive_sha256: &str,
        _storage_generation: i64,
        _worker_id: &str,
    ) -> Result<bool, String> {
        Ok(true)
    }
    async fn confirm_s3_deleted(
        &self,
        _archive_sha256: &str,
        _storage_generation: i64,
    ) -> Result<bool, String> {
        Ok(true)
    }
    async fn count_other_profile_references(&self, plugin_id: &str) -> Result<i64, String> {
        Ok(*self
            .inner
            .lock()
            .unwrap()
            .other_profile_refs
            .get(plugin_id)
            .unwrap_or(&0))
    }
    async fn set_bootstrap_status(
        &self,
        status: ClusterBootstrapStatus,
        meta_json: Value,
    ) -> Result<Option<ClusterHeadRecord>, String> {
        let mut g = self.inner.lock().unwrap();
        if g.head.desired_revision != 0 {
            return Ok(None);
        }
        g.head.bootstrap_status = status;
        g.head.bootstrap_meta_json = meta_json;
        g.head.updated_at_ms = g.now_ms;
        Ok(Some(g.head.clone()))
    }
}
