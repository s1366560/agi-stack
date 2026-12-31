//! Durable per-application consent store and system-input policy (mirroring DSH `permission-store.ts`).
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use agistack_cua_contracts::{
    CuaApplicationDecision, CuaApplicationGrantDto, CuaApplicationStateDto, CuaSystemInputConfigDto,
};
use serde::{Deserialize, Serialize};

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Requested application access. An explicit control grant also admits reads.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CuaAccess {
    #[default]
    View,
    Control,
}

/// Access check outcome before dispatching a CUA operation for an application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CuaAccessOutcome {
    Allowed,
    Denied,
    NeedsConsent,
}

/// Consent choice recorded by a user or unattended harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CuaConsentChoice {
    AlwaysView,
    AlwaysAllow,
    SessionOnly,
    AlwaysDeny,
    DenyOnce,
}

/// Application identity metadata supplied at selection time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CuaAppDescriptor {
    pub id: String,
    pub app_name: String,
    pub executable_path: Option<String>,
    pub icon_target: Option<String>,
    /// Provider-qualified attributes for connected-component matching (excluding reserved `cua.id`).
    pub attributes: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedGrantRecord {
    id: String,
    app_name: String,
    executable_path: Option<String>,
    icon_target: Option<String>,
    decision: CuaApplicationDecision,
    #[serde(default)]
    attributes: BTreeMap<String, Vec<String>>,
    updated_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedStoreFile {
    #[serde(default)]
    revision: String,
    // An old Host recognizes IDs only. Hide both view-only decisions and
    // signature-bound control grants from it. Split only on disk.
    #[serde(
        default,
        alias = "view_records",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    scoped_records: BTreeMap<String, PersistedGrantRecord>,
    #[serde(default = "default_system_input_blocked")]
    system_input_blocked: bool,
    #[serde(default)]
    records: BTreeMap<String, PersistedGrantRecord>,
}

fn default_system_input_blocked() -> bool {
    true
}

impl Default for PersistedStoreFile {
    fn default() -> Self {
        Self {
            revision: "initial".to_owned(),
            scoped_records: BTreeMap::new(),
            system_input_blocked: true,
            records: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Default)]
struct StoreInner {
    persisted: PersistedStoreFile,
    /// Session-only grants: session_id -> set of app IDs (never persisted to disk).
    session_grants: BTreeMap<String, BTreeSet<String>>,
    /// Session refusals (cleared on retry_approval or session reset).
    session_refusals: BTreeMap<String, BTreeSet<String>>,
}

/// Thread-safe, atomic-JSON durable permission store for Computer Use.
pub struct CuaPermissionStore {
    path: Option<PathBuf>,
    system_input_locked: bool,
    inner: Mutex<StoreInner>,
}

impl CuaPermissionStore {
    /// Open a durable permission store backed by `path` (creating parent dirs on write).
    pub fn open(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let persisted = load_file(&path).unwrap_or_default();
        Self {
            path: Some(path),
            system_input_locked: false,
            inner: Mutex::new(StoreInner {
                persisted,
                ..Default::default()
            }),
        }
    }

    /// Create an in-memory store (reports `persistence_available: false`).
    pub fn in_memory() -> Self {
        Self {
            path: None,
            system_input_locked: false,
            inner: Mutex::new(StoreInner::default()),
        }
    }

    #[must_use]
    pub fn with_system_input_locked(mut self, locked: bool) -> Self {
        self.system_input_locked = locked;
        self
    }

    pub fn persistence_available(&self) -> bool {
        self.path.is_some()
    }

    pub fn system_input_config(&self) -> CuaSystemInputConfigDto {
        let guard = self.inner.lock().expect("permission store lock");
        CuaSystemInputConfigDto {
            blocked: guard.persisted.system_input_blocked,
            writable: !self.system_input_locked,
            supported: true,
        }
    }

    pub fn system_input_blocked(&self) -> bool {
        let guard = self.inner.lock().expect("permission store lock");
        guard.persisted.system_input_blocked
    }

    pub fn set_system_input_blocked(
        &self,
        blocked: bool,
    ) -> Result<CuaSystemInputConfigDto, String> {
        if self.system_input_locked {
            return Err(
                "system_input_blocked is read-only under the active provider policy".into(),
            );
        }
        let mut guard = self.inner.lock().expect("permission store lock");
        let mut updated = guard.persisted.clone();
        updated.system_input_blocked = blocked;
        self.flush_locked(&updated)?;
        guard.persisted = updated;
        Ok(CuaSystemInputConfigDto {
            blocked,
            writable: true,
            supported: true,
        })
    }

    pub fn revision(&self) -> String {
        self.inner
            .lock()
            .expect("permission store lock")
            .persisted
            .revision
            .clone()
    }

    pub(crate) fn saved_identity(&self, id: &str) -> Option<String> {
        self.inner
            .lock()
            .expect("permission store lock")
            .persisted
            .records
            .get(id)?
            .attributes
            .get("cua.identity")?
            .first()
            .cloned()
    }

    /// Legacy callers require the full permission.
    pub fn check_access(
        &self,
        session_id: &str,
        app_id: &str,
        attributes: &BTreeMap<String, Vec<String>>,
    ) -> CuaAccessOutcome {
        self.check_access_for(session_id, app_id, attributes, CuaAccess::Control)
    }

    /// Check authorization precedence matching DSH:
    /// saved denial -> saved grant -> session refusal -> session grant -> NeedsConsent.
    pub fn check_access_for(
        &self,
        session_id: &str,
        app_id: &str,
        attributes: &BTreeMap<String, Vec<String>>,
        access: CuaAccess,
    ) -> CuaAccessOutcome {
        let guard = self.inner.lock().expect("permission store lock");
        // Ordinary native calls have no aliases. Keep this path a single indexed
        // lookup with no snapshot clone, allocation, I/O or helper request.
        if attributes.is_empty() {
            if let Some(record) = guard.persisted.records.get(app_id) {
                return match record.decision {
                    CuaApplicationDecision::AlwaysDeny => CuaAccessOutcome::Denied,
                    CuaApplicationDecision::AlwaysView if access == CuaAccess::Control => {
                        CuaAccessOutcome::NeedsConsent
                    }
                    _ => CuaAccessOutcome::Allowed,
                };
            }
        }
        let matched = find_connected_records(&guard.persisted.records, app_id, attributes);
        if matched
            .iter()
            .any(|r| r.decision == CuaApplicationDecision::AlwaysDeny)
        {
            return CuaAccessOutcome::Denied;
        }
        if let Some(expected) = attributes.get("cua.identity") {
            if matched.iter().any(|r| {
                r.id == app_id
                    && r.attributes
                        .get("cua.identity")
                        .is_some_and(|saved| saved != expected)
            }) {
                return CuaAccessOutcome::NeedsConsent;
            }
        }
        if matched
            .iter()
            .any(|r| r.decision == CuaApplicationDecision::AlwaysView)
        {
            return if access == CuaAccess::View {
                CuaAccessOutcome::Allowed
            } else {
                CuaAccessOutcome::NeedsConsent
            };
        }
        if let Some(launch) = attributes.get("cua.launch") {
            return if matched.iter().any(|r| {
                r.decision == CuaApplicationDecision::AlwaysAllow
                    && r.id == app_id
                    && r.attributes.get("cua.launch") == Some(launch)
            }) {
                CuaAccessOutcome::Allowed
            } else {
                CuaAccessOutcome::NeedsConsent
            };
        }
        if matched
            .iter()
            .any(|r| r.decision == CuaApplicationDecision::AlwaysAllow)
        {
            return CuaAccessOutcome::Allowed;
        }
        if guard
            .session_refusals
            .get(session_id)
            .is_some_and(|set| set.contains(app_id))
        {
            return CuaAccessOutcome::Denied;
        }
        if guard
            .session_grants
            .get(session_id)
            .is_some_and(|set| set.contains(app_id))
        {
            return CuaAccessOutcome::Allowed;
        }
        CuaAccessOutcome::NeedsConsent
    }

    /// Record a consent decision for an application.
    pub fn record_decision(
        &self,
        session_id: &str,
        app: &CuaAppDescriptor,
        choice: CuaConsentChoice,
    ) -> Result<(), String> {
        self.record_if_current(session_id, app, choice, None)
            .map(|_| ())
    }

    pub(crate) fn record_if_current(
        &self,
        session_id: &str,
        app: &CuaAppDescriptor,
        choice: CuaConsentChoice,
        expected: Option<&str>,
    ) -> Result<Vec<String>, String> {
        let mut guard = self.inner.lock().expect("permission store lock");
        check_revision(&guard.persisted, expected)?;
        match choice {
            CuaConsentChoice::DenyOnce => Ok(Vec::new()),
            CuaConsentChoice::SessionOnly => {
                guard
                    .session_refusals
                    .entry(session_id.to_string())
                    .or_default()
                    .remove(&app.id);
                guard
                    .session_grants
                    .entry(session_id.to_string())
                    .or_default()
                    .insert(app.id.clone());
                Ok(Vec::new())
            }
            _ => {
                let decision = match choice {
                    CuaConsentChoice::AlwaysAllow => CuaApplicationDecision::AlwaysAllow,
                    CuaConsentChoice::AlwaysView => CuaApplicationDecision::AlwaysView,
                    _ => CuaApplicationDecision::AlwaysDeny,
                };
                let mut updated = guard.persisted.clone();
                let keys = connected_keys_for_id(&updated.records, &app.id);
                let old = updated.records.get(&app.id);
                let existing = old.filter(|_| app.app_name == app.id);
                let mut sanitized_attrs = old.map(|r| r.attributes.clone()).unwrap_or_default();
                if app
                    .attributes
                    .get("cua.identity")
                    .is_some_and(|id| Some(id) != sanitized_attrs.get("cua.identity"))
                {
                    sanitized_attrs.remove("cua.launch");
                }
                sanitized_attrs.extend(app.attributes.clone());
                sanitized_attrs.remove("cua.id");
                if choice != CuaConsentChoice::AlwaysAllow {
                    sanitized_attrs.remove("cua.launch");
                }
                let record = PersistedGrantRecord {
                    id: app.id.clone(),
                    app_name: existing.map_or_else(|| app.app_name.clone(), |r| r.app_name.clone()),
                    executable_path: app
                        .executable_path
                        .clone()
                        .or_else(|| existing.and_then(|r| r.executable_path.clone())),
                    icon_target: app
                        .icon_target
                        .clone()
                        .or_else(|| existing.and_then(|r| r.icon_target.clone())),
                    decision,
                    attributes: sanitized_attrs,
                    updated_at_ms: now_ms(),
                };
                if choice != CuaConsentChoice::AlwaysAllow {
                    updated.records.retain(|key, r| {
                        !keys.contains(key) || r.decision == CuaApplicationDecision::AlwaysDeny
                    });
                }
                updated.records.insert(app.id.clone(), record);
                self.commit(&mut guard, updated)?;
                for grants in guard.session_grants.values_mut() {
                    grants.retain(|id| !keys.contains(id));
                }
                Ok(keys)
            }
        }
    }

    /// List persisted grants and refusals (session-only grants are intentionally omitted).
    pub fn application_state(&self) -> CuaApplicationStateDto {
        let guard = self.inner.lock().expect("permission store lock");
        let mut grants = Vec::new();
        let mut refusals = Vec::new();
        for rec in guard.persisted.records.values() {
            let dto = CuaApplicationGrantDto {
                id: rec.id.clone(),
                app_name: rec.app_name.clone(),
                executable_path: rec.executable_path.clone(),
                icon_target: rec.icon_target.clone(),
                decision: rec.decision,
                updated_at_ms: rec.updated_at_ms,
            };
            match rec.decision {
                CuaApplicationDecision::AlwaysAllow | CuaApplicationDecision::AlwaysView => {
                    grants.push(dto)
                }
                CuaApplicationDecision::AlwaysDeny => refusals.push(dto),
            }
        }
        grants.sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms).then(a.id.cmp(&b.id)));
        refusals.sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms).then(a.id.cmp(&b.id)));
        CuaApplicationStateDto {
            revision: guard.persisted.revision.clone(),
            grants,
            refusals,
            persistence_available: self.persistence_available(),
        }
    }

    /// Forget saved grants and their connected identities in one atomic update.
    pub fn revoke(&self, app_id: &str) -> Result<bool, String> {
        self.remove_if_current(app_id, false, None).map(|r| r.0)
    }

    /// Clear saved refusals so future selections prompt again.
    pub fn retry_approval(&self, app_id: &str) -> Result<bool, String> {
        self.remove_if_current(app_id, true, None).map(|r| r.0)
    }

    pub(crate) fn remove_if_current(
        &self,
        app_id: &str,
        refusal: bool,
        expected: Option<&str>,
    ) -> Result<(bool, Vec<String>), String> {
        let mut guard = self.inner.lock().expect("permission store lock");
        check_revision(&guard.persisted, expected)?;
        let keys = connected_keys_for_id(&guard.persisted.records, app_id);
        let mut updated = guard.persisted.clone();
        updated.records.retain(|key, rec| {
            (rec.decision == CuaApplicationDecision::AlwaysDeny) != refusal || !keys.contains(key)
        });
        let mut removed = updated.records.len() != guard.persisted.records.len();
        if removed {
            self.commit(&mut guard, updated)?;
        }
        let sessions = if refusal {
            &mut guard.session_refusals
        } else {
            &mut guard.session_grants
        };
        for set in sessions.values_mut() {
            let before = set.len();
            set.retain(|key| !keys.contains(key));
            removed |= before != set.len();
        }
        Ok((removed, keys))
    }

    fn commit(
        &self,
        guard: &mut StoreInner,
        mut updated: PersistedStoreFile,
    ) -> Result<(), String> {
        let mut nonce = [0; 16];
        getrandom::getrandom(&mut nonce).map_err(|e| format!("permission revision: {e}"))?;
        updated.revision = format!("{:032x}", u128::from_le_bytes(nonce));
        self.flush_locked(&updated)?;
        guard.persisted = updated;
        Ok(())
    }

    /// Clear session-only grants and refusals for a disposed session.
    pub fn clear_session(&self, session_id: &str) {
        let mut guard = self.inner.lock().expect("permission store lock");
        guard.session_grants.remove(session_id);
        guard.session_refusals.remove(session_id);
    }

    fn flush_locked(&self, persisted: &PersistedStoreFile) -> Result<(), String> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create permission store dir: {e}"))?;
        }
        let mut disk = persisted.clone();
        disk.records.retain(|id, r| {
            if r.decision == CuaApplicationDecision::AlwaysView
                || (r.decision == CuaApplicationDecision::AlwaysAllow
                    && (r.attributes.contains_key("cua.identity")
                        || r.attributes.contains_key("cua.launch")))
            {
                disk.scoped_records.insert(id.clone(), r.clone());
                return false;
            }
            true
        });
        let body = serde_json::to_vec_pretty(&disk)
            .map_err(|e| format!("failed to serialize permission store: {e}"))?;
        let mut suffix = [0; 16];
        getrandom::getrandom(&mut suffix).map_err(|e| format!("permission store nonce: {e}"))?;
        let tmp = path.with_extension(format!("{:032x}.tmp", u128::from_le_bytes(suffix)));
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&tmp)
            .map_err(|e| format!("failed to create permission store tmp file: {e}"))?;
        let result = file.write_all(&body).and_then(|()| file.sync_all());
        drop(file);
        if let Err(e) = result.and_then(|()| std::fs::rename(&tmp, path)) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!(
                "failed to atomically replace permission store: {e}"
            ));
        }
        Ok(())
    }
}

fn load_file(path: &Path) -> Option<PersistedStoreFile> {
    let raw = std::fs::read(path).ok()?;
    let mut disk: PersistedStoreFile = serde_json::from_slice(&raw).ok()?;
    if disk.revision.is_empty() {
        use sha2::{Digest, Sha256};
        disk.revision = format!("{:x}", Sha256::digest(&raw));
    }
    for (key, record) in std::mem::take(&mut disk.scoped_records) {
        let identity = record.attributes.get("cua.identity");
        let signed_control = record.decision == CuaApplicationDecision::AlwaysAllow
            && identity.is_some_and(|ids| ids.len() == 1 && valid_signature(&ids[0]))
            && record
                .attributes
                .get("cua.launch")
                .is_none_or(|launch| Some(launch) == identity);
        if key == record.id
            && (record.decision == CuaApplicationDecision::AlwaysView || signed_control)
            && !disk
                .records
                .get(&key)
                .is_some_and(|r| r.decision == CuaApplicationDecision::AlwaysDeny)
        {
            disk.records.insert(key, record);
        }
    }
    Some(disk)
}

pub(crate) fn valid_signature(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn check_revision(store: &PersistedStoreFile, expected: Option<&str>) -> Result<(), String> {
    if expected.is_some_and(|revision| revision != store.revision) {
        return Err("CUA_PERMISSION_CONFLICT".to_string());
    }
    Ok(())
}

fn shares_attribute(a: &BTreeMap<String, Vec<String>>, b: &BTreeMap<String, Vec<String>>) -> bool {
    a.iter().any(|(k, vals)| {
        !matches!(k.as_str(), "cua.id" | "cua.identity" | "cua.launch")
            && b.get(k)
                .is_some_and(|other| vals.iter().any(|v| other.contains(v)))
    })
}

fn find_connected_records<'a>(
    records: &'a BTreeMap<String, PersistedGrantRecord>,
    app_id: &str,
    attributes: &BTreeMap<String, Vec<String>>,
) -> Vec<&'a PersistedGrantRecord> {
    if attributes
        .keys()
        .all(|key| matches!(key.as_str(), "cua.id" | "cua.identity" | "cua.launch"))
    {
        return records.get(app_id).into_iter().collect();
    }
    records
        .values()
        .filter(|rec| rec.id == app_id || shares_attribute(&rec.attributes, attributes))
        .collect()
}

fn connected_keys_for_id(
    records: &BTreeMap<String, PersistedGrantRecord>,
    app_id: &str,
) -> Vec<String> {
    let mut keys = BTreeSet::new();
    if let Some(root) = records.get(app_id) {
        keys.insert(root.id.clone());
        for rec in records.values() {
            if shares_attribute(&root.attributes, &rec.attributes) {
                keys.insert(rec.id.clone());
            }
        }
    } else {
        keys.insert(app_id.to_string());
    }
    keys.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_app(id: &str, name: &str) -> CuaAppDescriptor {
        CuaAppDescriptor {
            id: id.into(),
            app_name: name.into(),
            executable_path: Some(format!("/Applications/{name}.app")),
            icon_target: Some(format!("/Applications/{name}.app")),
            attributes: BTreeMap::new(),
        }
    }

    #[test]
    fn persistence_errors_do_not_change_authorization() {
        let dir =
            std::env::temp_dir().join(format!("cua-failure-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("state.json");
        let store = CuaPermissionStore::open(&path);
        let app = sample_app("com.example.App", "Test");
        store
            .record_decision("s", &app, CuaConsentChoice::AlwaysDeny)
            .unwrap();
        // Force a failed atomic replace, even as a privileged test user.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(store.set_system_input_blocked(false).is_err());
        assert!(store.system_input_blocked());
        assert!(store.retry_approval(&app.id).is_err());
        assert!(store
            .record_decision("s", &app, CuaConsentChoice::AlwaysAllow)
            .is_err());
        assert_eq!(
            store.check_access("s", &app.id, &BTreeMap::new()),
            CuaAccessOutcome::Denied
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn durable_decision_supersedes_old_session_grants() {
        let store = CuaPermissionStore::in_memory();
        let app = sample_app("com.example.App", "Test");
        for choice in [CuaConsentChoice::SessionOnly, CuaConsentChoice::AlwaysAllow] {
            store.record_decision("s", &app, choice).unwrap();
        }
        assert!(store.revoke(&app.id).unwrap());
        assert_eq!(
            store.check_access("s", &app.id, &BTreeMap::new()),
            CuaAccessOutcome::NeedsConsent
        );
    }

    #[test]
    fn durable_grants_refusals_and_session_isolation() {
        let dir = std::env::temp_dir().join(format!("cua-perm-test-{}", now_ms()));
        let path = dir.join("cua_permissions.json");
        let store = CuaPermissionStore::open(&path);

        assert!(store.system_input_blocked());
        assert_eq!(
            store.check_access("s1", "com.apple.TextEdit", &BTreeMap::new()),
            CuaAccessOutcome::NeedsConsent
        );

        // Session-only grant is invisible to other sessions and omitted from saved state.
        store
            .record_decision(
                "s1",
                &sample_app("com.apple.TextEdit", "TextEdit"),
                CuaConsentChoice::SessionOnly,
            )
            .unwrap();
        assert_eq!(
            store.check_access("s1", "com.apple.TextEdit", &BTreeMap::new()),
            CuaAccessOutcome::Allowed
        );
        assert_eq!(
            store.check_access("s2", "com.apple.TextEdit", &BTreeMap::new()),
            CuaAccessOutcome::NeedsConsent
        );
        assert!(store.application_state().grants.is_empty());

        // Always allow persists across reopen and can be revoked.
        store
            .record_decision(
                "s1",
                &sample_app("com.apple.Notes", "Notes"),
                CuaConsentChoice::AlwaysAllow,
            )
            .unwrap();
        store
            .record_decision(
                "s1",
                &sample_app("com.apple.Mail", "Mail"),
                CuaConsentChoice::AlwaysDeny,
            )
            .unwrap();
        store.set_system_input_blocked(false).unwrap();

        let reopened = CuaPermissionStore::open(&path);
        assert!(!reopened.system_input_blocked());
        assert_eq!(
            reopened.check_access("s2", "com.apple.Notes", &BTreeMap::new()),
            CuaAccessOutcome::Allowed
        );
        assert_eq!(
            reopened.check_access("s2", "com.apple.Mail", &BTreeMap::new()),
            CuaAccessOutcome::Denied
        );
        let state = reopened.application_state();
        assert_eq!(state.grants.len(), 1);
        assert_eq!(state.refusals.len(), 1);
        assert!(state.persistence_available);

        assert!(reopened.revoke("com.apple.Notes").unwrap());
        assert_eq!(
            reopened.check_access("s2", "com.apple.Notes", &BTreeMap::new()),
            CuaAccessOutcome::NeedsConsent
        );
        assert!(reopened.retry_approval("com.apple.Mail").unwrap());
        assert_eq!(
            reopened.check_access("s2", "com.apple.Mail", &BTreeMap::new()),
            CuaAccessOutcome::NeedsConsent
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
