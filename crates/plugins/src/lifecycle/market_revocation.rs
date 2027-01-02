//! React to a newly persisted official policy without uninstalling a package,
//! editing the user's configuration, or reclaiming any data.

use crate::log_store::InstalledVersionRecord;
use crate::PluginManager;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

impl PluginManager {
    fn market_blocks_run(&self, record: &InstalledVersionRecord) -> bool {
        record.package_trust.as_ref().is_some_and(|trust| {
            self.market()
                .check_official_version(&record.plugin_id, &record.version, trust, false)
                .is_err()
        })
    }

    pub(crate) async fn apply_market_revocations(&self) -> Result<(), String> {
        // Re-evaluate the ledger after any concurrent publication. If profile
        // recovery is blocked, still revoke in-memory access under the local
        // mutex, but do not write leases without the exclusive file lock.
        let (profile, serial) = match self.lock_profile().await {
            Ok((file, serial)) => (Ok(file), serial),
            Err(error) => (Err(error), self.config_serial.lock().await),
        };
        let (mut blocked, mut previous) = {
            let ledger = self
                .ledger
                .read()
                .map_err(|_| "package ledger unavailable")?;
            let current: BTreeSet<_> = ledger
                .packages
                .iter()
                .filter(|(_, record)| self.market_blocks_run(record))
                .map(|(id, _)| id.clone())
                .collect();
            let previous: BTreeMap<_, _> = ledger
                .parallel
                .iter()
                .filter_map(|(id, release)| {
                    let record = release.previous.as_ref()?;
                    self.market_blocks_run(record)
                        .then(|| (id.clone(), record.sha256.clone()))
                })
                .collect();
            (current, previous)
        };
        if blocked.is_empty() && previous.is_empty() {
            return Ok(());
        }
        {
            let patch = self.patch.read().map_err(|_| "profile patch unavailable")?;
            for (alias, package) in patch.instances() {
                if blocked.contains(package) {
                    blocked.insert(alias.to_owned());
                }
                if let Some(digest) = previous.get(package).cloned() {
                    previous.insert(alias.to_owned(), digest);
                }
            }
        }
        // An old release can still be pinned by a request or a panel. Do not
        // interrupt the healthy current release merely to retire the old slot.
        for id in previous.keys() {
            self.kernel.revoke_retired_executions(id);
        }
        let registry = self.runtime().plugin_registry();
        let mut affected = blocked.clone();
        for id in &blocked {
            if registry.is_active(id) {
                affected.extend(registry.teardown_order(id));
            }
        }
        let notify = if affected.is_empty() {
            None
        } else {
            let change = self.stage_lifecycle(affected.iter().map(String::as_str))?;
            let notify = change
                .view()
                .run(async {
                    for id in &blocked {
                        if self.runtime().plugin_registry().is_active(id) {
                            if let Err(error) = self.kernel.unload_plugin(id, true).await {
                                change.rollback().await;
                                return Err(error.to_string());
                            }
                        }
                    }
                    for id in &affected {
                        self.kernel.permissions().revoke_plugin_grants(id);
                    }
                    Ok(change.commit())
                })
                .await?;
            for id in &affected {
                self.kernel.events().revoke_executions(id);
                self.kernel.revoke_retired_executions(id);
            }
            Some(notify)
        };
        // UI storage can be offline. A failed lease write must never restore
        // execution privileges. The next verified refresh retries the cleanup.
        let ui_result = profile.and_then(|_file| {
            self.stage_ui_revocation(affected.iter().map(String::as_str))?;
            for (id, digest) in &previous {
                self.revoke_ui_artifact(id, digest)?;
            }
            Ok(())
        });
        drop(serial);
        if let Some(notify) = notify {
            notify.await;
        }
        let affected = affected.into_iter().collect::<Vec<_>>();
        self.revoke_desktop_leases_if_applicable(&affected).await;
        for id in &affected {
            if self.manifest_has_native_companion(id) {
                self.notify_companion_disabled(id).await;
            }
        }
        self.logs.record(
            "warn",
            "market",
            None,
            None,
            "Enforced signed market policy on installed releases",
            json!({"blocked":blocked,"affected":affected,"previous":previous}),
        );
        self.kernel.notify_ui_changed().await;
        ui_result
    }
}
