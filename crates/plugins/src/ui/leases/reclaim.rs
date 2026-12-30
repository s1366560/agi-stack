//! Administrative reclamation of expired or idle UI leases blocking upgrades.
use serde::{Deserialize, Serialize};

use std::collections::{BTreeMap, BTreeSet};

use super::*;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiLeaseReclaimReport {
    pub reclaimed_expired: usize,
    pub reclaimed_idle: usize,
    pub remaining: usize,
}

/// Redacted per-plugin summary of active UI leases and retired executions
/// that may block a parallel plugin replacement. Contains counts and idle age
/// only — never owner hashes, user IDs, or foreign session IDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiLeaseBlockingSummary {
    pub plugin_id: String,
    pub previous_artifact_leases: usize,
    pub current_artifact_leases: usize,
    pub renderer_leases: usize,
    pub session_leases: usize,
    pub durable_leases: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_idle_ms: Option<u64>,
    pub has_retired_executions: bool,
}

impl PluginManager {
    /// Release one or all UI leases owned by `owner`, returning the number of
    /// remaining active leases still owned by `owner` after the mutation.
    pub async fn release_ui_leases(
        &self,
        owner: &UiLeaseOwner,
        key: Option<&str>,
    ) -> Result<usize, UiLeaseError> {
        let _guard = self.lock_lease_profile().await?;
        self.ui_leases.mutate_synced(
            || UiLeaseError::Unavailable,
            |rows, _| {
                let before = rows.len();
                rows.retain(|id, row| &row.owner != owner || key.is_some_and(|k| k != id));
                let remaining = rows.values().filter(|row| &row.owner == owner).count();
                if rows.len() != before {
                    Ok((true, remaining))
                } else if key.is_some() {
                    Err(UiLeaseError::Missing)
                } else {
                    Ok((false, remaining))
                }
            },
        )
    }

    /// Renew a batch of UI leases owned by `owner` under a single profile lock
    /// and a single persisted `mutate_synced` transaction, preserving per-lease
    /// partial error responses in input order.
    pub async fn renew_ui_leases_batch(
        &self,
        owner: &UiLeaseOwner,
        keys: &[String],
        principal: &PrincipalContext,
    ) -> Result<Vec<(String, Result<UiLeaseSnapshot, UiLeaseError>)>, UiLeaseError> {
        let _guard = self.lock_lease_profile().await?;
        let current = self.ui_leases.read_synced()?;
        let mut verified: BTreeMap<String, Option<session::DocumentScope>> = BTreeMap::new();
        let mut pre_errors: BTreeMap<String, UiLeaseError> = BTreeMap::new();
        for key in keys {
            if verified.contains_key(key) || pre_errors.contains_key(key) {
                continue;
            }
            let Some(row) = current.get(key).filter(|row| &row.owner == owner) else {
                pre_errors.insert(key.clone(), UiLeaseError::Missing);
                continue;
            };
            match self.verify_document(row, principal).await {
                Ok(()) => {
                    verified.insert(key.clone(), row.session.clone());
                }
                Err(err) => {
                    pre_errors.insert(key.clone(), err);
                }
            }
        }

        let mut updated: BTreeMap<String, Result<UiLeaseSnapshot, UiLeaseError>> = if verified
            .is_empty()
        {
            BTreeMap::new()
        } else {
            self.ui_leases.mutate_synced(
                || UiLeaseError::Unavailable,
                |rows, now| {
                    let mut dirty = false;
                    let mut outcomes = BTreeMap::new();
                    for (key, expected_session) in &verified {
                        let Some(row) = rows.get_mut(key).filter(|row| &row.owner == owner) else {
                            outcomes.insert(key.clone(), Err(UiLeaseError::Missing));
                            continue;
                        };
                        if &row.session != expected_session {
                            outcomes.insert(key.clone(), Err(UiLeaseError::Conflict));
                            continue;
                        }
                        let prev_owner = row.owner.clone();
                        let prev_expires = row.expires_at_ms;
                        let prev_active = row.last_active_at_ms;
                        row.owner = owner.clone();
                        row.expires_at_ms = now + TTL_MS;
                        row.last_active_at_ms = now;
                        match self.lease_snapshot(key, row) {
                            Some(snapshot) => {
                                dirty = true;
                                outcomes.insert(key.clone(), Ok(snapshot));
                            }
                            None => {
                                row.owner = prev_owner;
                                row.expires_at_ms = prev_expires;
                                row.last_active_at_ms = prev_active;
                                outcomes.insert(key.clone(), Err(UiLeaseError::Missing));
                            }
                        }
                    }
                    Ok((dirty, outcomes))
                },
            )?
        };

        let mut out = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(res) = updated.remove(key) {
                out.push((key.clone(), res));
            } else if let Some(err) = pre_errors.remove(key) {
                out.push((key.clone(), Err(err)));
            } else {
                out.push((key.clone(), Err(UiLeaseError::Missing)));
            }
        }
        Ok(out)
    }

    /// Return redacted per-plugin summaries of active UI leases and retired
    /// executions that can block parallel upgrades.
    pub async fn blocking_ui_leases(
        &self,
        plugin_id: Option<&str>,
    ) -> Result<Vec<UiLeaseBlockingSummary>, UiLeaseError> {
        if let Some(id) = plugin_id {
            if !agistack_runtime::is_valid_plugin_id(id) {
                return Err(UiLeaseError::Invalid);
            }
        }
        let _guard = self.lock_lease_profile().await?;
        let rows = self.ui_leases.read_synced()?;
        let now = now_ms().map_err(|_| UiLeaseError::Unavailable)?;
        let (current_shas, previous_shas): (BTreeMap<String, String>, BTreeMap<String, String>) = {
            let ledger = self.ledger.read().map_err(|_| UiLeaseError::Unavailable)?;
            let current = ledger
                .packages
                .iter()
                .map(|(id, rec)| (id.clone(), rec.sha256.clone()))
                .collect();
            let previous = ledger
                .parallel
                .iter()
                .filter_map(|(id, rel)| {
                    rel.previous
                        .as_ref()
                        .map(|rec| (id.clone(), rec.sha256.clone()))
                })
                .collect();
            (current, previous)
        };

        let mut plugin_ids = BTreeSet::new();
        if let Some(id) = plugin_id {
            plugin_ids.insert(id.to_string());
        } else {
            for row in rows.values() {
                if row.expires_at_ms <= now {
                    continue;
                }
                for pid in row.pins.keys() {
                    plugin_ids.insert(pid.clone());
                }
            }
            for pid in current_shas.keys().chain(previous_shas.keys()) {
                if self.kernel.has_retired_executions(pid) {
                    plugin_ids.insert(pid.clone());
                }
            }
        }

        let mut summaries = Vec::with_capacity(plugin_ids.len());
        for pid in plugin_ids {
            let current_sha = current_shas.get(&pid).map(String::as_str);
            let previous_sha = previous_shas.get(&pid).map(String::as_str);
            let mut previous_artifact_leases = 0usize;
            let mut current_artifact_leases = 0usize;
            let mut renderer_leases = 0usize;
            let mut session_leases = 0usize;
            let mut durable_leases = 0usize;
            let mut oldest_idle_ms: Option<u64> = None;

            for row in rows.values() {
                if row.expires_at_ms <= now {
                    continue;
                }
                let Some(pin) = row.pins.get(&pid) else {
                    continue;
                };
                if previous_sha.is_some_and(|sha| pin.artifact == sha)
                    || current_sha.is_some_and(|sha| pin.artifact != sha)
                {
                    previous_artifact_leases += 1;
                } else {
                    current_artifact_leases += 1;
                }
                if row.renderer_scoped() {
                    renderer_leases += 1;
                } else {
                    durable_leases += 1;
                }
                if row.session.is_some() {
                    session_leases += 1;
                }
                let last_active = if row.last_active_at_ms > 0 {
                    row.last_active_at_ms
                } else {
                    row.expires_at_ms.saturating_sub(TTL_MS)
                };
                let idle = now.saturating_sub(last_active);
                oldest_idle_ms = Some(oldest_idle_ms.map_or(idle, |prev| prev.max(idle)));
            }

            summaries.push(UiLeaseBlockingSummary {
                has_retired_executions: self.kernel.has_retired_executions(&pid),
                plugin_id: pid,
                previous_artifact_leases,
                current_artifact_leases,
                renderer_leases,
                session_leases,
                durable_leases,
                oldest_idle_ms,
            });
        }
        Ok(summaries)
    }

    /// Reclaim expired UI leases and, when `idle_ms` is specified, active leases
    /// (optionally filtered by `plugin_id`) whose `last_active_at_ms` age meets
    /// or exceeds `idle_ms`.
    pub async fn reclaim_ui_leases(
        &self,
        plugin_id: Option<&str>,
        idle_ms: Option<u64>,
    ) -> Result<UiLeaseReclaimReport, UiLeaseError> {
        if let Some(id) = plugin_id {
            if !agistack_runtime::is_valid_plugin_id(id) {
                return Err(UiLeaseError::Invalid);
            }
        }
        let _guard = self.lock_lease_profile().await?;
        let report = self.ui_leases.mutate_raw_synced(
            || UiLeaseError::Unavailable,
            |rows| {
                let now = now_ms()?;
                let mut reclaimed_expired = 0usize;
                let mut reclaimed_idle = 0usize;
                rows.retain(|_, row| {
                    if row.expires_at_ms <= now {
                        reclaimed_expired += 1;
                        return false;
                    }
                    if let Some(threshold) = idle_ms {
                        let matches_plugin = plugin_id.is_none_or(|id| row.pins.contains_key(id));
                        let last_active = if row.last_active_at_ms > 0 {
                            row.last_active_at_ms
                        } else {
                            row.expires_at_ms.saturating_sub(TTL_MS)
                        };
                        if matches_plugin && now.saturating_sub(last_active) >= threshold {
                            reclaimed_idle += 1;
                            return false;
                        }
                    }
                    true
                });
                let dirty = reclaimed_expired > 0 || reclaimed_idle > 0;
                Ok((
                    dirty,
                    UiLeaseReclaimReport {
                        reclaimed_expired,
                        reclaimed_idle,
                        remaining: rows.len(),
                    },
                ))
            },
        )?;
        if report.reclaimed_expired > 0 || report.reclaimed_idle > 0 {
            self.logs.record(
                "info",
                "ui_leases",
                plugin_id,
                None,
                format!(
                    "Reclaimed {} expired and {} idle UI lease(s)",
                    report.reclaimed_expired, report.reclaimed_idle
                ),
                serde_json::json!({
                    "reclaimed_expired": report.reclaimed_expired,
                    "reclaimed_idle": report.reclaimed_idle,
                    "remaining": report.remaining,
                    "idle_ms": idle_ms,
                }),
            );
        }
        Ok(report)
    }

    /// Reclaim expired leases and idle non-session UI leases pinning `evicted_sha`
    /// while the caller already holds `config_serial` and the exclusive profile lock.
    ///
    /// Acquires ONLY `ui-leases.lock` (preserving `config_serial -> patch_path ->
    /// ui-leases.lock` ordering without self-deadlock). Session-bound leases
    /// (`row.session.is_some()`) and leases pinning other artifacts are untouched.
    pub(crate) fn reclaim_evicted_idle_leases_locked(
        &self,
        plugin_id: &str,
        evicted_sha: &str,
        min_idle_ms: u64,
    ) -> Result<usize, String> {
        let _leases_lock = crate::config::transaction::lock_file(
            &self.profile_dir.join("ui-leases.lock"),
        )?;
        let (reclaimed_expired, reclaimed_idle, remaining) = self
            .ui_leases
            .mutate_raw_synced(
                || "ui leases unavailable".to_string(),
                |rows| {
                    let now = now_ms().map_err(|_| "system clock unavailable".to_string())?;
                    let mut reclaimed_expired = 0usize;
                    let mut reclaimed_idle = 0usize;
                    rows.retain(|_, row| {
                        if row.expires_at_ms <= now {
                            reclaimed_expired += 1;
                            return false;
                        }
                        if row.session.is_none()
                            && row
                                .pins
                                .get(plugin_id)
                                .is_some_and(|pin| pin.artifact == evicted_sha)
                        {
                            let last_active = if row.last_active_at_ms > 0 {
                                row.last_active_at_ms
                            } else {
                                row.expires_at_ms.saturating_sub(TTL_MS)
                            };
                            if now.saturating_sub(last_active) >= min_idle_ms {
                                reclaimed_idle += 1;
                                return false;
                            }
                        }
                        true
                    });
                    let dirty = reclaimed_expired > 0 || reclaimed_idle > 0;
                    Ok((dirty, (reclaimed_expired, reclaimed_idle, rows.len())))
                },
            )?;
        let total = reclaimed_expired + reclaimed_idle;
        if total > 0 {
            self.logs.record(
                "info",
                "ui_leases",
                Some(plugin_id),
                None,
                format!(
                    "Auto-reclaimed {reclaimed_expired} expired and {reclaimed_idle} idle UI lease(s) blocking slot eviction"
                ),
                serde_json::json!({
                    "reclaimed_expired": reclaimed_expired,
                    "reclaimed_idle": reclaimed_idle,
                    "remaining": remaining,
                    "evicted_sha": evicted_sha,
                    "min_idle_ms": min_idle_ms,
                }),
            );
        }
        Ok(total)
    }
}
