//! Revoke before publishing. Keep the inverse only while the caller holds
//! the exclusive profile lock. Crashes, cancellation and ambiguous results
//! leave leases revoked, as do explicit grant changes.
use super::*;
use crate::config::patch::ProfilePatchFile;
use std::{collections::BTreeSet, fs};

pub(crate) struct RevokedLeases {
    removed: Rows,
    remaining: Vec<u8>,
    revision: u64,
}

impl PluginManager {
    pub(crate) fn revoke_ui_leases(&self, id: &str) -> Result<(), String> {
        self.stage_ui_revocation([id]).map(drop)
    }

    /// A revoked rollback slot invalidates only leases pinning that digest.
    /// Panels on the current release keep their existing generation.
    pub(crate) fn revoke_ui_artifact(&self, id: &str, digest: &str) -> Result<(), String> {
        self.revoke_ui_pins(id, |pin| pin.artifact == digest)
    }

    /// A pod catching up to a reinstallation must not remove panels already
    /// issued on the new owner, including leases in dependent UI modules.
    pub(crate) fn revoke_prior_ui_installations(&self, id: &str) -> Result<(), String> {
        let current = self.current_ui_pin(id);
        self.revoke_ui_pins(id, |pin| {
            current
                .as_ref()
                .is_none_or(|new| pin.installation != new.installation)
        })
    }

    fn revoke_ui_pins(&self, id: &str, revoke: impl Fn(&Pin) -> bool + Sync) -> Result<(), String> {
        self.ui_leases.mutate_synced(
            || UNAVAILABLE.to_string(),
            |rows, _| {
                let before = rows.len();
                rows.retain(|_, lease| !lease.pins.get(id).is_some_and(&revoke));
                Ok((rows.len() != before, ()))
            },
        )
    }

    pub(crate) fn stage_ui_revocation<'a>(
        &self,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<Option<RevokedLeases>, String> {
        let ids: BTreeSet<&str> = ids.into_iter().collect();
        if ids.is_empty() {
            return Ok(None);
        }
        let revision = self.patch.read().map_err(|_| UNAVAILABLE)?.revision;
        // Revoke the whole batch in one atomic transaction, including consumers that
        // pin an affected dependency. A failed write cannot leave a partial batch.
        self.ui_leases.mutate_synced(
            || UNAVAILABLE.to_string(),
            |rows, _| {
                let mut removed = Rows::new();
                rows.retain(|key, row| {
                    if row.pins.keys().any(|name| ids.contains(name.as_str())) {
                        removed.insert(key.clone(), row.clone());
                        false
                    } else {
                        true
                    }
                });
                if removed.is_empty() {
                    return Ok((false, None));
                }
                let remaining = serde_json::to_vec(&*rows).map_err(|_| UNAVAILABLE.to_string())?;
                Ok((
                    true,
                    Some(RevokedLeases {
                        removed,
                        remaining,
                        revision,
                    }),
                ))
            },
        )
    }

    /// Called only after rolling back the draft, restoring staged files and
    /// completing any vault recovery. Never try to repair an uncertain profile.
    pub(crate) fn restore_ui_revocation(
        &self,
        undo: Option<RevokedLeases>,
        error: &str,
    ) -> Result<(), String> {
        let Some(undo) = undo else { return Ok(()) };
        // publish_patch returns CONFIG_SAVE_FAILED on I/O failure. The
        // install variant can also return the atomic ledger writer's error.
        if !(error == "CONFIG_SAVE_FAILED" || error.starts_with("agipkg: "))
            || !self.unpublished(&undo)
        {
            return Ok(());
        }
        self.artifact_cache.bump_trust_store_generation();
        let expected_remaining = undo.remaining;
        let removed = undo.removed;
        self.ui_leases.mutate_raw_synced(
            || UNAVAILABLE.to_string(),
            |rows| {
                let current_bytes =
                    serde_json::to_vec(&*rows).map_err(|_| UNAVAILABLE.to_string())?;
                if current_bytes != expected_remaining {
                    return Ok((false, ()));
                }
                let now = now_ms()?;
                let before = rows.len();
                for (key, lease) in &removed {
                    if lease.expires_at_ms > now && self.lease_snapshot(key, lease).is_some() {
                        rows.insert(key.clone(), lease.clone());
                    }
                }
                Ok((rows.len() != before, ()))
            },
        )
    }

    fn unpublished(&self, undo: &RevokedLeases) -> bool {
        let absent = |suffix| {
            matches!(
                fs::symlink_metadata(self.patch_path.with_extension(suffix)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound
            )
        };
        if !absent("rollback") || !absent("cleanup") || self.patch_revision() != Ok(undo.revision) {
            return false;
        }
        let disk_unchanged = {
            let (Ok(patch), Ok(ledger)) = (self.patch.read(), self.ledger.read()) else {
                return false;
            };
            ProfilePatchFile::try_load(&self.patch_path).is_ok_and(|p| p == patch.current)
                && serde_json::to_vec_pretty(&*ledger)
                    .is_ok_and(|v| fs::read(&self.ledger_path).is_ok_and(|disk| disk == v))
        };
        disk_unchanged && self.ui_leases.matches_persisted(&undo.remaining)
    }
}

#[cfg(test)]
#[tokio::test]
async fn revoked_old_dependency_removes_only_its_panel_generation() {
    let temp = tempfile::tempdir().unwrap();
    let manager = PluginManager::new(
        "test",
        temp.path(),
        agistack_runtime::HostKernel::new("test"),
        Arc::new(agistack_ptc_wasm::WasmtimePtcRuntime::new()),
    );
    let principal = PrincipalContext::local_desktop();
    let owner = UiLeaseOwner::new("proj", &principal, "session");
    let _lock = manager.lock_profile().await.unwrap();
    manager
        .ui_leases
        .mutate_synced(
            || UNAVAILABLE.to_string(),
            |rows, now| {
                for (key, artifact, installation) in [
                    ("old", "old", "one"),
                    ("current", "current", "one"),
                    ("reinstalled", "current", "two"),
                ] {
                    let pin = Pin {
                        installation: installation.into(),
                        artifact: artifact.into(),
                        revision: 1,
                        parallel: true,
                    };
                    rows.insert(
                        key.to_string(),
                        Lease {
                            session: None,
                            owner: owner.clone(),
                            tenant_id: Some("default".into()),
                            plugin_id: "test.panel".into(),
                            scope: "tab-scope".into(),
                            entry: "ui/main.mjs".into(),
                            generation: artifact.into(),
                            expires_at_ms: now + TTL_MS,
                            last_active_at_ms: now,
                            pins: BTreeMap::from([("test.dependency".into(), pin)]),
                            configs: BTreeMap::new(),
                        },
                    );
                }
                Ok((true, ()))
            },
        )
        .unwrap();
    manager
        .revoke_ui_artifact("test.dependency", "old")
        .unwrap();
    let rows = manager.ui_leases.read_synced().unwrap();
    assert!(!rows.contains_key("old"));
    assert!(rows.contains_key("current"));
    assert!(rows.contains_key("reinstalled"));

    // Same artifact, different installation. Only the successor survives.
    let id = "test.dependency";
    {
        let mut ledger = manager.ledger.write().unwrap();
        ledger.packages.insert(
            id.into(),
            serde_json::from_value(serde_json::json!({
                "plugin_id":id, "version":"1.0.0", "source":"market", "sha256":"current",
                "installed_at_ms":1, "updated_at_ms":1,
            }))
            .unwrap(),
        );
        ledger.parallel.insert(
            id.into(),
            crate::log_store::ParallelRelease {
                installation: "two".into(),
                revision: 3,
                previous: None,
                unavailable_optional: Vec::new(),
            },
        );
    }
    manager.revoke_prior_ui_installations(id).unwrap();
    let rows = manager.ui_leases.read_synced().unwrap();
    assert!(!rows.contains_key("current"));
    assert!(rows.contains_key("reinstalled"));
}
