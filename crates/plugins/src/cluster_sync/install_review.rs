//! A reviewed install identifies extracted contents and publisher trust. The
//! archive digest remains the identity for downloads, object storage and GC.
use agistack_runtime::{manifest::PERM_UI_NOTIFY, PluginManifestV2};
use serde_json::{json, Value};

use super::{control_plane::package_declares_notifications, ClusterPluginRuntime};
use crate::cluster_backend::{ClusterDesiredPackageRecord, ClusterDesiredSnapshot};
use crate::lifecycle::permissions::declares_notifications;
use crate::manager::PluginManager;
use crate::PluginUpdateReviewDto;
use crate::{cluster_backend::ClusterTaskOperation, market_packs::BatchInstallResult};
use std::sync::Arc;

pub(super) const PACKAGE_BINDING: &str = "package_binding_v1";

#[derive(Clone, Copy, Debug)]
pub(super) enum Expected<'a> {
    Unpinned,
    Archive(&'a str),
    Binding(&'a str),
}

impl<'a> Expected<'a> {
    pub(super) fn from_task(request: &'a Value) -> Result<Self, String> {
        let expected = &request["expected_sha256"];
        let kind = &request["sha256_kind"];
        if expected.is_null() && (kind.is_null() || kind == PACKAGE_BINDING) {
            return Ok(Self::Unpinned);
        }
        let digest = expected
            .as_str()
            .filter(|d| valid_digest(d))
            .ok_or("invalid expected package digest")?;
        match kind {
            // Pending tasks from the previous worker pinned raw archive bytes.
            Value::Null => Ok(Self::Archive(digest)),
            Value::String(s) if s == PACKAGE_BINDING => Ok(Self::Binding(digest)),
            _ => Err("unknown package digest kind".into()),
        }
    }
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit())
}

impl PluginManager {
    pub async fn enqueue_batch_install_cluster(
        self: &Arc<Self>,
        specs: &[String],
        accept_risk: bool,
        accept_compat_exception: bool,
        plan_sha256: &str,
        notification_grants: &[String],
        idempotency_key: Option<String>,
    ) -> Result<BatchInstallResult, String> {
        self.ensure_writes_allowed()?;
        if self.external_plugins_disabled() {
            return Err("external plugins disabled".into());
        }
        if !self.is_cluster_mode() {
            return self
                .enqueue_batch_install_with_notifications(
                    specs,
                    accept_risk,
                    accept_compat_exception,
                    plan_sha256,
                    notification_grants,
                )
                .await;
        }
        let mut checked = self
            .reviewed_batch(
                specs,
                accept_risk,
                accept_compat_exception,
                Some(plan_sha256),
                notification_grants,
            )
            .await?;
        let batch_id = format!("batch-{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        for (i, install) in checked.installs.into_iter().enumerate() {
            let item_idem = idempotency_key.as_ref().map(|k| format!("{k}:{i}"));
            let task = self
                .enqueue_cluster_task_record(
                    &install.plugin_id,
                    ClusterTaskOperation::Install,
                    item_idem,
                    None,
                    Some(batch_id.clone()),
                    json!({
                        "spec": install.request.spec,
                        "only_missing": true,
                        "bundle_member": install.bundle_member,
                        "expected_sha256": install.binding,
                        "sha256_kind": PACKAGE_BINDING,
                        "allow_notifications": install.allow_notifications,
                    }),
                )
                .await?;
            checked.result.enqueued_tasks.push(task);
        }
        Ok(checked.result)
    }

    // A queued decision cannot undo a subsequent grant edit. Ordinary
    // installs with no explicit notification choice retain the usual FIFO.
    pub(super) async fn cluster_review_revision(
        &self,
        choice: Option<bool>,
        digest: Option<&str>,
        review: Option<&PluginUpdateReviewDto>,
    ) -> Result<Option<i64>, String> {
        if choice.is_none() && review.is_none() {
            return Ok(None);
        }
        if !digest.is_some_and(valid_digest) {
            return Err("notification selection requires a package preview".into());
        }
        let revision = self.cluster_load_snapshot().await?.head.desired_revision;
        if let Some(review) = review {
            self.validate_review(review, revision.max(0) as u64)?;
        }
        Ok(Some(revision))
    }
}

pub(super) fn notification_choice(
    request: &Value,
    expected: Expected<'_>,
) -> Result<Option<bool>, String> {
    match &request["allow_notifications"] {
        Value::Null => Ok(None),
        Value::Bool(value) if matches!(expected, Expected::Binding(_)) => Ok(Some(*value)),
        _ => Err("notification selection requires a package preview".into()),
    }
}

// A different member of a batch may advance the global revision. Recheck
// this plugin's installation and effective permissions on every CAS attempt.
pub(super) fn update_basis(snap: &ClusterDesiredSnapshot, id: &str) -> Result<Value, String> {
    let pkg = snap
        .packages
        .iter()
        .find(|p| p.plugin_id == id)
        .ok_or("reviewed plugin no longer installed")?;
    let row = snap
        .rows
        .iter()
        .find(|r| r.row_id == id)
        .ok_or("reviewed plugin row missing")?;
    Ok(json!({
        "installation":pkg.installation_id, "release":pkg.parallel_revision,
        "archive":pkg.current_archive_sha256, "enabled":row.enabled,"grants":row.granted_permissions_json,
    }))
}

pub(super) async fn notification_grants(
    rt: &ClusterPluginRuntime,
    pkg: Option<&ClusterDesiredPackageRecord>,
    manifest: &PluginManifestV2,
    existing: Option<&Value>,
    choice: Option<bool>,
) -> Result<Option<Value>, String> {
    let declares = declares_notifications(manifest);
    if choice.is_some() && !declares {
        return Err("notification selection requires a reviewed notification declaration".into());
    }
    if existing.is_none() && choice != Some(true) {
        return Ok(None);
    }
    let mut grants: Vec<String> = match existing {
        Some(value) => {
            serde_json::from_value(value.clone()).map_err(|_| "invalid saved permissions")?
        }
        None => manifest.permissions.required.clone(),
    };
    let was_granted = grants.iter().any(|p| p == PERM_UI_NOTIFY);
    let allow = match (choice, pkg) {
        (Some(allow), _) => allow,
        (None, Some(pkg)) if declares && was_granted => {
            package_declares_notifications(rt, pkg).await?
        }
        _ => false,
    };
    if allow && !was_granted {
        grants.push(PERM_UI_NOTIFY.into());
    } else if !allow {
        grants.retain(|p| p != PERM_UI_NOTIFY);
    }
    Ok(Some(json!(grants)))
}
