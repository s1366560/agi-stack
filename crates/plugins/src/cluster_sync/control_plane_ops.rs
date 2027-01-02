//! Authoritative cluster-aware management reads/writes (tasks, trusted publishers,
//! market indexes, compatibility exemptions, hub logs, and async lifecycle task enqueue).

use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::{json, Value};

use super::{
    cluster_hub_log_to_entry, cluster_task_to_snapshot,
    install_review::{update_basis, PACKAGE_BINDING},
    now_millis,
};
use crate::agipkg::{self, TrustedPublisherEntry};
use crate::cluster_backend::{
    ClusterCompatExemptionRecord, ClusterDesiredMutation, ClusterEnqueueTaskInput,
    ClusterEnqueueTaskOutcome, ClusterMarketIndexRecord, ClusterSyncHintKind, ClusterTaskOperation,
    ClusterTrustedPublisherRecord, ERR_ACTIVE_TASK_CONFLICT,
};
use crate::fiber_bridge::{PluginInstallRequest, PluginUpdateRequest, PluginUpdateReviewDto};
use crate::log_store::{PluginLogEntry, PluginLogQuery};
use crate::manager::PluginManager;
use crate::manifest::{CompatibilityExemption, AGISTACK_PLUGIN_API_VERSION};
use crate::market::{MarketIndexConfig, MarketIndexKind};
use crate::task_queue::PluginTaskSnapshot;

impl PluginManager {
    // --- Authoritative cluster-aware management endpoints (fallback to local when unattached) ---

    pub async fn list_tasks_cluster(&self) -> Result<Vec<PluginTaskSnapshot>, String> {
        let Some(rt) = self.cluster_runtime() else {
            return Ok(self.tasks.list());
        };
        let rows = rt.backend.state.list_tasks(100).await?;
        Ok(rows.iter().map(cluster_task_to_snapshot).collect())
    }

    pub async fn get_task_cluster(
        &self,
        task_id: &str,
    ) -> Result<Option<PluginTaskSnapshot>, String> {
        let Some(rt) = self.cluster_runtime() else {
            return Ok(self.tasks.get(task_id));
        };
        let row = rt.backend.state.get_task(task_id).await?;
        Ok(row.as_ref().map(cluster_task_to_snapshot))
    }

    pub async fn cancel_task_cluster(&self, task_id: &str) -> Result<PluginTaskSnapshot, String> {
        self.ensure_writes_allowed()?;
        let Some(rt) = self.cluster_runtime() else {
            return self.tasks.cancel(task_id);
        };
        if let Some(cancelled) = rt
            .backend
            .state
            .cancel_task(task_id, "cancelled by operator")
            .await?
        {
            return Ok(cluster_task_to_snapshot(&cancelled));
        }
        let existing = rt
            .backend
            .state
            .get_task(task_id)
            .await?
            .ok_or_else(|| format!("unknown plugin task '{task_id}'"))?;
        Ok(cluster_task_to_snapshot(&existing))
    }

    pub async fn list_trusted_publishers_cluster(
        &self,
    ) -> Result<Vec<TrustedPublisherEntry>, String> {
        if !self.is_cluster_mode() {
            return self.list_trusted_publishers();
        }
        let snap = self.cluster_load_snapshot().await?;
        Ok(snap
            .trusted_publishers
            .into_iter()
            .map(|p| TrustedPublisherEntry {
                key_id: p.key_id,
                public_key_ed25519: p.public_key_ed25519,
                label: if p.label.trim().is_empty() {
                    None
                } else {
                    Some(p.label)
                },
            })
            .collect())
    }

    pub async fn add_trusted_publisher_cluster(
        &self,
        public_key_ed25519: &str,
        label: Option<String>,
    ) -> Result<TrustedPublisherEntry, String> {
        self.ensure_writes_allowed()?;
        if !self.is_cluster_mode() {
            return self.add_trusted_publisher(public_key_ed25519, label);
        }
        let trimmed = public_key_ed25519.trim();
        let bytes = agipkg::parse_public_key_b64(trimmed)?;
        let key_id = agipkg::key_id_from_public(&bytes);
        let clean_label = label
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let snap = self.cluster_load_snapshot().await?;
        let mutation = ClusterDesiredMutation {
            expected_desired_revision: snap.head.desired_revision,
            upsert_publishers: vec![ClusterTrustedPublisherRecord {
                key_id: key_id.clone(),
                public_key_ed25519: trimmed.to_string(),
                label: clean_label.clone().unwrap_or_default(),
                created_at_ms: now_millis(),
            }],
            ..Default::default()
        };
        self.cluster_commit_and_sync(&mutation, ClusterSyncHintKind::TrustPublishers)
            .await?;
        self.record_cluster_hub_log(
            "info",
            "publishers",
            None,
            format!("Added trusted publisher '{key_id}'"),
        )
        .await;
        Ok(TrustedPublisherEntry {
            key_id,
            public_key_ed25519: trimmed.to_string(),
            label: clean_label,
        })
    }

    pub async fn remove_trusted_publisher_cluster(&self, key_id: &str) -> Result<bool, String> {
        self.ensure_writes_allowed()?;
        if !self.is_cluster_mode() {
            return self.remove_trusted_publisher(key_id);
        }
        let trimmed = key_id.trim();
        if trimmed.is_empty() {
            return Err("publisher key_id must not be empty".into());
        }
        let snap = self.cluster_load_snapshot().await?;
        if !snap.trusted_publishers.iter().any(|p| p.key_id == trimmed) {
            return Ok(false);
        }
        let mutation = ClusterDesiredMutation {
            expected_desired_revision: snap.head.desired_revision,
            delete_publishers: vec![trimmed.to_string()],
            ..Default::default()
        };
        self.cluster_commit_and_sync(&mutation, ClusterSyncHintKind::TrustPublishers)
            .await?;
        self.record_cluster_hub_log(
            "warn",
            "publishers",
            None,
            format!("Removed trusted publisher '{trimmed}'"),
        )
        .await;
        Ok(true)
    }

    pub async fn list_indexes_cluster(&self) -> Result<Vec<MarketIndexConfig>, String> {
        if !self.is_cluster_mode() {
            return Ok(self.list_indexes());
        }
        let snap = self.cluster_load_snapshot().await?;
        if snap.market_indexes.is_empty() && snap.head.desired_revision == 0 {
            return Ok(self.list_indexes());
        }
        Ok(snap
            .market_indexes
            .into_iter()
            .map(|r| MarketIndexConfig {
                id: r.index_id.clone(),
                name: r.index_id,
                url: r.url,
                kind: match r.kind.as_str() {
                    "builtin" => MarketIndexKind::Builtin,
                    "dsh_hub_api" => MarketIndexKind::DshHubApi,
                    "local_dir" => MarketIndexKind::LocalDir,
                    _ => MarketIndexKind::DshV1,
                },
                enabled: r.enabled,
                priority: r.priority,
                public_key: r.public_key,
            })
            .collect())
    }

    pub async fn replace_indexes_cluster(
        &self,
        next: Vec<MarketIndexConfig>,
    ) -> Result<Vec<MarketIndexConfig>, String> {
        self.ensure_writes_allowed()?;
        if !self.is_cluster_mode() {
            return self.replace_indexes(next);
        }
        // [I7] Validate candidate indexes purely without mutating local disk/memory prior to PG commit.
        let validated = self.market.validate_indexes(next)?;
        let snap = self.cluster_load_snapshot().await?;
        let new_ids: BTreeSet<&str> = validated.iter().map(|i| i.id.as_str()).collect();
        let delete_market_indexes: Vec<String> = snap
            .market_indexes
            .iter()
            .filter(|old| !new_ids.contains(old.index_id.as_str()))
            .map(|old| old.index_id.clone())
            .collect();
        let upsert_market_indexes: Vec<ClusterMarketIndexRecord> = validated
            .iter()
            .map(|i| ClusterMarketIndexRecord {
                index_id: i.id.clone(),
                kind: match i.kind {
                    MarketIndexKind::Builtin => "builtin",
                    MarketIndexKind::DshV1 => "dsh_v1",
                    MarketIndexKind::DshHubApi => "dsh_hub_api",
                    MarketIndexKind::LocalDir => "local_dir",
                }
                .to_string(),
                url: i.url.clone(),
                public_key: i.public_key.clone(),
                enabled: i.enabled,
                priority: i.priority,
                updated_at_ms: now_millis(),
            })
            .collect();
        let mutation = ClusterDesiredMutation {
            expected_desired_revision: snap.head.desired_revision,
            upsert_market_indexes,
            delete_market_indexes,
            ..Default::default()
        };
        self.cluster_commit_and_sync(&mutation, ClusterSyncHintKind::DesiredRevision)
            .await?;
        Ok(self.market.list_indexes())
    }

    pub async fn list_exemptions_cluster(&self) -> Result<Vec<CompatibilityExemption>, String> {
        if !self.is_cluster_mode() {
            return Ok(self.list_exemptions());
        }
        let snap = self.cluster_load_snapshot().await?;
        Ok(snap
            .compat_exemptions
            .into_iter()
            .map(|r| CompatibilityExemption {
                plugin_id: r.plugin_id,
                allowed_version: r.allowed_version,
                host_api_version: r.host_api_version,
                reason: "cluster exemption".into(),
                granted_at_ms: r.created_at_ms,
            })
            .collect())
    }

    pub async fn set_exemption_cluster(
        &self,
        plugin_id: &str,
        allowed_version: &str,
        accept_risk: bool,
        reason: &str,
    ) -> Result<CompatibilityExemption, String> {
        self.ensure_writes_allowed()?;
        if !self.is_cluster_mode() {
            return self.set_exemption(plugin_id, allowed_version, accept_risk, reason);
        }
        if !accept_risk {
            return Err(
                "granting a compatibility exemption strictly requires accept_risk=true".into(),
            );
        }
        let ver = allowed_version.trim();
        if ver.is_empty() || ver == "*" {
            return Err(
                "compatibility exemption must specify an exact plugin version (wildcards are forbidden)"
                    .into(),
            );
        }
        let snap = self.cluster_load_snapshot().await?;
        let now = now_millis();
        let mutation = ClusterDesiredMutation {
            expected_desired_revision: snap.head.desired_revision,
            upsert_compat_exemptions: vec![ClusterCompatExemptionRecord {
                plugin_id: plugin_id.to_string(),
                allowed_version: ver.to_string(),
                host_api_version: AGISTACK_PLUGIN_API_VERSION.to_string(),
                created_at_ms: now,
            }],
            ..Default::default()
        };
        self.cluster_commit_and_sync(&mutation, ClusterSyncHintKind::DesiredRevision)
            .await?;
        Ok(CompatibilityExemption {
            plugin_id: plugin_id.to_string(),
            allowed_version: ver.to_string(),
            host_api_version: AGISTACK_PLUGIN_API_VERSION.to_string(),
            reason: if reason.trim().is_empty() {
                "operator accepted compatibility risk".into()
            } else {
                reason.trim().to_string()
            },
            granted_at_ms: now,
        })
    }

    pub async fn revoke_exemption_cluster(&self, plugin_id: &str) -> Result<bool, String> {
        self.ensure_writes_allowed()?;
        if !self.is_cluster_mode() {
            return self.revoke_exemption(plugin_id);
        }
        let snap = self.cluster_load_snapshot().await?;
        if !snap
            .compat_exemptions
            .iter()
            .any(|e| e.plugin_id == plugin_id)
        {
            return Ok(false);
        }
        let mutation = ClusterDesiredMutation {
            expected_desired_revision: snap.head.desired_revision,
            delete_compat_exemptions: vec![plugin_id.to_string()],
            ..Default::default()
        };
        self.cluster_commit_and_sync(&mutation, ClusterSyncHintKind::DesiredRevision)
            .await?;
        Ok(true)
    }

    pub async fn query_logs_cluster(
        &self,
        q: &PluginLogQuery,
    ) -> Result<Vec<PluginLogEntry>, String> {
        let Some(rt) = self.cluster_runtime() else {
            return Ok(self.query_logs(q));
        };
        let limit = if q.limit == 0 { 200 } else { q.limit as i64 };
        let rows = rt.backend.state.list_hub_logs(limit.min(2_000)).await?;
        Ok(rows
            .iter()
            .filter(|r| {
                q.level.as_deref().is_none_or(|l| r.level == l)
                    && q.category.as_deref().is_none_or(|c| r.action == c)
                    && q.plugin_id
                        .as_deref()
                        .is_none_or(|p| r.plugin_id.as_deref() == Some(p))
            })
            .map(cluster_hub_log_to_entry)
            .collect())
    }

    /// Cluster-aware retry for first-boot default plugin bootstrap (C2 & I3).
    pub async fn retry_bootstrap_cluster(
        self: &Arc<Self>,
    ) -> Result<crate::lifecycle::first_boot::BootstrapState, String> {
        self.ensure_writes_allowed()?;
        let Some(rt) = self.cluster_runtime() else {
            return Ok(self.start_bootstrap_retry());
        };
        if self.external_plugins_disabled() {
            return Err("external plugins disabled".into());
        }
        let defaults = rt
            .boot_default_plugins
            .read()
            .map(|v| v.clone())
            .unwrap_or_default();
        let snap = self.cluster_load_snapshot().await?;
        if snap.head.desired_revision > 0
            || snap.head.bootstrap_status
                == crate::cluster_backend::ClusterBootstrapStatus::Completed
        {
            return Ok(crate::lifecycle::first_boot::BootstrapState {
                completed: true,
                status: crate::lifecycle::first_boot::BootstrapStatus::Completed,
                requested_plugins: defaults,
                updated_at_ms: now_millis(),
                ..Default::default()
            });
        }
        if defaults.is_empty() {
            return Ok(crate::lifecycle::first_boot::BootstrapState {
                completed: true,
                status: crate::lifecycle::first_boot::BootstrapStatus::Completed,
                skip_reason: Some("no default plugins configured".into()),
                updated_at_ms: now_millis(),
                ..Default::default()
            });
        }
        if snap.head.bootstrap_status == crate::cluster_backend::ClusterBootstrapStatus::Failed {
            let _ = rt
                .backend
                .state
                .set_bootstrap_status(
                    crate::cluster_backend::ClusterBootstrapStatus::Pending,
                    json!({}),
                )
                .await;
        }
        self.enqueue_cluster_bootstrap_task(&defaults).await?;
        Ok(crate::lifecycle::first_boot::BootstrapState {
            completed: false,
            status: crate::lifecycle::first_boot::BootstrapStatus::Running,
            requested_plugins: defaults,
            updated_at_ms: now_millis(),
            ..Default::default()
        })
    }

    // --- Cluster Task Enqueue Endpoints (with Idempotency-Key & ActivePluginConflict) ---

    pub(super) async fn enqueue_cluster_task_record(
        &self,
        plugin_id: &str,
        operation: ClusterTaskOperation,
        idempotency_key: Option<String>,
        expected_patch_revision: Option<i64>,
        batch_id: Option<String>,
        mut request_json: Value,
    ) -> Result<PluginTaskSnapshot, String> {
        use ClusterTaskOperation::{Rollback, Uninstall, Update};
        self.ensure_writes_allowed()?;
        let rt = self
            .cluster_runtime()
            .ok_or_else(|| "cluster backend unavailable".to_string())?;
        if matches!(operation, Update | Rollback | Uninstall) {
            let snap = self.cluster_load_snapshot().await?;
            let Some(pkg) = snap.packages.iter().find(|p| p.plugin_id == plugin_id) else {
                return Err(format!("plugin '{plugin_id}' is not installed"));
            };
            if operation == Uninstall
                && snap
                    .rows
                    .iter()
                    .any(|r| r.plugin_id == plugin_id && r.row_id != plugin_id)
            {
                return Err("plugin_manager/row_conflict".into());
            }
            request_json["expected_installation"] = json!(pkg.installation_id);
            if operation != Rollback {
                request_json["expected_release"] = json!(pkg.parallel_revision);
            }
        }
        let task_id = format!("ptask-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        let outcome = rt
            .backend
            .state
            .enqueue_task(&ClusterEnqueueTaskInput {
                task_id,
                batch_id,
                plugin_id: plugin_id.to_string(),
                operation,
                idempotency_key,
                expected_patch_revision,
                request_json,
            })
            .await?;
        match outcome {
            ClusterEnqueueTaskOutcome::Enqueued(rec) => {
                rt.trigger_task_worker();
                let snap = rt.readiness_snapshot();
                self.notify_cluster_hint(
                    snap.desired_revision,
                    snap.applied_trust_generation.max(1),
                    ClusterSyncHintKind::TaskUpdated,
                )
                .await;
                Ok(cluster_task_to_snapshot(&rec))
            }
            ClusterEnqueueTaskOutcome::Deduplicated(rec) => Ok(cluster_task_to_snapshot(&rec)),
            ClusterEnqueueTaskOutcome::ActivePluginConflict => {
                Err(ERR_ACTIVE_TASK_CONFLICT.to_string())
            }
        }
    }

    pub async fn enqueue_install_cluster(
        self: &Arc<Self>,
        req: PluginInstallRequest,
        opts: ClusterInstallOptions,
    ) -> Result<PluginTaskSnapshot, String> {
        self.ensure_writes_allowed()?;
        if self.external_plugins_disabled() {
            return Err("external plugins disabled".into());
        }
        if !self.is_cluster_mode() {
            return self.enqueue_install_with_notifications(
                req,
                opts.expected_sha256,
                opts.session_document_migration,
                opts.ui_module_migration,
                opts.allow_notifications,
            );
        }
        let spec = req.spec.trim().to_string();
        if spec.is_empty() {
            return Err("install spec must not be empty".into());
        }
        let plugin_id = infer_cluster_plugin_id(&spec);
        let revision = self
            .cluster_review_revision(
                opts.allow_notifications,
                opts.expected_sha256.as_deref(),
                None,
            )
            .await?;
        self.enqueue_cluster_task_record(
            &plugin_id,
            ClusterTaskOperation::Install,
            opts.idempotency_key,
            revision,
            None,
            json!({
                "spec": spec,
                "expected_sha256": opts.expected_sha256,
                "sha256_kind": PACKAGE_BINDING,
                "allow_notifications": opts.allow_notifications,
                "allow_incompatible": req.allow_incompatible,
            }),
        )
        .await
    }

    pub async fn enqueue_update_cluster(
        self: &Arc<Self>,
        plugin_id: &str,
        req: PluginUpdateRequest,
        opts: ClusterUpdateOptions,
    ) -> Result<PluginTaskSnapshot, String> {
        self.ensure_writes_allowed()?;
        if self.external_plugins_disabled() {
            return Err("external plugins disabled".into());
        }
        if !self.is_cluster_mode() {
            return if let Some(review) = opts.review {
                self.enqueue_confirmed_update(plugin_id, req, review)
            } else {
                self.enqueue_update_with_notifications(
                    plugin_id,
                    req,
                    opts.session_document_migration,
                    opts.ui_module_migration,
                    opts.allow_notifications,
                )
            };
        }
        if let Some(review) = &opts.review {
            if review.plugin_id != plugin_id
                || req.expected_sha256.as_ref() != Some(&review.expected_sha256)
                || req
                    .target_version
                    .as_ref()
                    .is_some_and(|v| v != &review.target_version)
            {
                return Err("update does not match the reviewed release".into());
            }
        }
        let choice = opts
            .review
            .as_ref()
            .and_then(|r| r.allow_notifications)
            .or(opts.allow_notifications);
        let revision = self
            .cluster_review_revision(choice, req.expected_sha256.as_deref(), opts.review.as_ref())
            .await?;
        let spec = req
            .local_spec
            .clone()
            .or_else(|| {
                req.target_version
                    .as_deref()
                    .map(|v| format!("{plugin_id}@{v}"))
            })
            .unwrap_or_else(|| plugin_id.to_string());
        self.enqueue_cluster_task_record(
            plugin_id,
            ClusterTaskOperation::Update,
            opts.idempotency_key,
            revision,
            None,
            json!({
                "spec": spec,
                "target_version": req.target_version,
                "expected_sha256": req.expected_sha256,
                "review": opts.review,
                "review_revision": revision,
                "sha256_kind": PACKAGE_BINDING,
                "allow_notifications": choice,
                "allow_incompatible": req.allow_incompatible,
                "allow_downgrade": req.allow_downgrade,
                "force": req.force,
            }),
        )
        .await
    }

    pub async fn enqueue_batch_update_cluster(
        self: &Arc<Self>,
        plugin_ids: Option<Vec<String>>,
        idempotency_key: Option<String>,
    ) -> Result<Vec<PluginTaskSnapshot>, String> {
        self.ensure_writes_allowed()?;
        if self.external_plugins_disabled() {
            return Err("external plugins disabled".into());
        }
        if !self.is_cluster_mode() {
            return self.enqueue_batch_update(plugin_ids).await;
        }
        let candidates = self.check_updates(false).await?;
        let filter: Option<BTreeSet<String>> =
            plugin_ids.map(|ids| ids.into_iter().map(|s| s.trim().to_owned()).collect());
        let batch_id = format!(
            "ubatch-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..10]
        );
        let mut tasks = Vec::new();
        for c in candidates {
            if let Some(ref set) = filter {
                if !set.contains(&c.plugin_id) {
                    continue;
                }
            }
            let spec = format!("{}@{}", c.plugin_id, c.latest_version);
            let item_idem = idempotency_key
                .as_ref()
                .map(|k| format!("{k}:{}", c.plugin_id));
            let snap = self
                .enqueue_cluster_task_record(
                    &c.plugin_id,
                    ClusterTaskOperation::Update,
                    item_idem,
                    None,
                    Some(batch_id.clone()),
                    json!({
                        "spec": spec,
                        "target_version": c.latest_version,
                    }),
                )
                .await?;
            tasks.push(snap);
        }
        Ok(tasks)
    }

    pub async fn enqueue_confirmed_updates_cluster(
        self: &Arc<Self>,
        reviews: Vec<PluginUpdateReviewDto>,
        idempotency_key: Option<String>,
    ) -> Result<Vec<PluginTaskSnapshot>, String> {
        self.ensure_writes_allowed()?;
        if self.external_plugins_disabled() {
            return Err("external plugins disabled".into());
        }
        if !self.is_cluster_mode() {
            return self.enqueue_confirmed_updates(reviews).await;
        }
        let mut seen = BTreeSet::new();
        if reviews.is_empty() || !reviews.iter().all(|r| seen.insert(&r.plugin_id)) {
            return Err("expected a non-empty selection of distinct plugin updates".into());
        }
        let batch_id = format!(
            "ubatch-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..10]
        );
        let snapshot = self.cluster_load_snapshot().await?;
        let revision = snapshot.head.desired_revision.max(0) as u64;
        let bases = reviews
            .iter()
            .map(|r| {
                self.validate_review(r, revision)?;
                update_basis(&snapshot, &r.plugin_id)
            })
            .collect::<Result<Vec<_>, String>>()?;
        let mut tasks = Vec::with_capacity(reviews.len());
        for (review, basis) in reviews.into_iter().zip(bases) {
            let spec = format!("{}@{}", review.plugin_id, review.target_version);
            let item_idem = idempotency_key
                .as_ref()
                .map(|k| format!("{k}:{}", review.plugin_id));
            let snap = self
                .enqueue_cluster_task_record(
                    &review.plugin_id,
                    ClusterTaskOperation::Update,
                    item_idem,
                    None,
                    Some(batch_id.clone()),
                    json!({
                        "spec": spec,
                        "target_version": review.target_version,
                        "expected_sha256": review.expected_sha256,
                        "review": review,
                        "review_revision": revision,
                        "allow_notifications": review.allow_notifications,
                        "review_basis":basis,
                        "sha256_kind": PACKAGE_BINDING,
                    }),
                )
                .await?;
            tasks.push(snap);
        }
        Ok(tasks)
    }

    pub async fn enqueue_rollback_cluster(
        self: &Arc<Self>,
        plugin_id: &str,
        revision: u64,
        review: Option<PluginUpdateReviewDto>,
        idempotency_key: Option<String>,
    ) -> Result<PluginTaskSnapshot, String> {
        self.ensure_writes_allowed()?;
        if !self.is_cluster_mode() {
            return if let Some(review) = review {
                self.enqueue_confirmed_rollback(plugin_id, revision, review)
            } else {
                self.enqueue_rollback(plugin_id, revision)
            };
        }
        if revision == 0 || i64::try_from(revision).is_err() {
            return Err("invalid rollback revision".into());
        }
        self.enqueue_cluster_task_record(
            plugin_id,
            ClusterTaskOperation::Rollback,
            idempotency_key,
            None,
            None,
            json!({
                "expected_release": revision,
                "review": review,
                "review_revision": self.patch_revision()?,
            }),
        )
        .await
    }

    pub async fn enqueue_uninstall_cluster(
        self: &Arc<Self>,
        plugin_id: &str,
        idempotency_key: Option<String>,
    ) -> Result<PluginTaskSnapshot, String> {
        self.ensure_writes_allowed()?;
        if !self.is_cluster_mode() {
            return self.enqueue_uninstall(plugin_id);
        }
        self.enqueue_cluster_task_record(
            plugin_id,
            ClusterTaskOperation::Uninstall,
            idempotency_key,
            None,
            None,
            json!({ "plugin_id": plugin_id }),
        )
        .await
    }
}

/// Optional install arguments for [`PluginManager::enqueue_install_cluster`].
#[derive(Debug, Clone, Default)]
pub struct ClusterInstallOptions {
    pub expected_sha256: Option<String>,
    pub session_document_migration: Option<String>,
    pub ui_module_migration: Option<String>,
    pub allow_notifications: Option<bool>,
    pub idempotency_key: Option<String>,
}

/// Optional update arguments for [`PluginManager::enqueue_update_cluster`].
#[derive(Debug, Clone, Default)]
pub struct ClusterUpdateOptions {
    pub review: Option<PluginUpdateReviewDto>,
    pub session_document_migration: Option<String>,
    pub ui_module_migration: Option<String>,
    pub allow_notifications: Option<bool>,
    pub idempotency_key: Option<String>,
}

pub(crate) fn infer_cluster_plugin_id(spec: &str) -> String {
    let trimmed = spec.trim();
    if let Ok(Some(crate::lifecycle::install::LocalPluginSource::Archive(path))) =
        crate::lifecycle::install::resolve_local_source(trimmed)
    {
        if let Ok(bytes) = crate::lifecycle::install::read_local_archive_bounded(&path) {
            if let Ok(v) = agipkg::verify(&bytes, None) {
                return v.manifest.id;
            }
        }
    }
    if let Some((base, _)) = trimmed.split_once('@') {
        if !base.is_empty() {
            return base.to_string();
        }
    }
    trimmed.to_string()
}
