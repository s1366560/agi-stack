//! A read-only inventory for removing a compiled service adapter. Do not
//! infer that a disabled row or an unreadable rollback slot has no users.
use std::collections::BTreeMap;

use agistack_runtime::{scoped_api::service::service_name, PluginManifestV2};
use serde_json::{json, Value};

use crate::{log_store::InstalledVersionRecord, manager::PluginManager, task_queue::package_step};

fn inspect_service(manifest: Option<&PluginManifestV2>) -> (&'static str, Option<&str>) {
    match manifest.map(service_name) {
        Some(Ok(Some(name))) => ("requires_adapter", Some(name)),
        Some(Ok(None)) => ("independent", None),
        _ => ("unverified", None),
    }
}

impl PluginManager {
    /// Evidence is scoped to this profile on this replica at a single release
    /// revision. It never grants permission to delete a slot or an artifact.
    pub async fn adapter_usage(&self) -> Result<Value, String> {
        let _read = self.lock_release_read().await?;
        let ledger = self
            .ledger
            .read()
            .map_err(|_| "package ledger unavailable")?
            .clone();
        let active: BTreeMap<_, _> = self
            .kernel
            .active_manifests()
            .into_iter()
            .map(|m| (m.id.clone(), m))
            .collect();
        let mut slots = Vec::new();
        let mut append = |id: &str, role: &str, record: &InstalledVersionRecord, parallel: bool| {
            let inspected = package_step(|| {
                if parallel {
                    self.open_artifact_fresh(id, record).map(|pkg| pkg.manifest)
                } else {
                    self.read_installed(&self.installed_dir.join(id))
                        .map(|(m, _)| m)
                }
            });
            let manifest = inspected
                .ok()
                .filter(|m| m.id == id && m.version == record.version);
            let (state, service) = inspect_service(manifest.as_ref());
            slots.push(json!({
                "plugin_id": id, "slot":role, "version":record.version,
                "artifact":record.sha256,"state":state,"service":service,
                "ui_pinned":self.has_ui_references(id,&record.sha256),
                "retired_generations":self.kernel.retired_generations(id),
            }));
        };
        for (id, record) in &ledger.packages {
            append(id, "current", record, ledger.parallel.contains_key(id));
        }
        for (id, release) in &ledger.parallel {
            if let Some(previous) = &release.previous {
                append(id, "previous", previous, true)
            }
        }
        let mounted: Vec<_> = active
            .values()
            .filter_map(|m| {
                let (state, service) = inspect_service(Some(m));
                (state != "independent").then(|| {
                    json!({
                        "plugin_id":m.id,"version":m.version,"state":state,"service":service,
                    })
                })
            })
            .collect();
        let synced = self.cluster_readiness().is_none_or(|r| {
            r.boot_synced && !r.degraded && r.applied_revision == r.desired_revision
        });
        // Safe mode deliberately omits external packages from the cluster
        // projection. An empty local ledger cannot attest to the durable slots.
        let complete = !self.external_plugins_disabled()
            && synced
            && slots
                .iter()
                .chain(&mounted)
                .all(|s| s["state"] != "unverified");
        Ok(json!({
            "scope":"local_profile_replica","revision":self.patch_revision()?,
            "complete":complete,"mounted":mounted,"slots":slots,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_and_malformed_releases_are_not_independent() {
        assert_eq!(inspect_service(None), ("unverified", None));
        let mut m = PluginManifestV2::new(
            "test.demo",
            "Demo",
            "1.0.0",
            agistack_runtime::PluginRuntimeKind::WasmModule,
        );
        assert_eq!(inspect_service(Some(&m)), ("independent", None));
        m.permissions
            .required
            .push("event:request:host.service.demo".into());
        assert_eq!(
            inspect_service(Some(&m)),
            ("requires_adapter", Some("demo"))
        );
        m.permissions
            .required
            .push("event:request:host.service.other".into());
        assert_eq!(inspect_service(Some(&m)), ("unverified", None));
    }
}
