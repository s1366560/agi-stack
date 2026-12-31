//! Keep the signed source bytes outside the replaceable display cache. A
//! custom market cannot revoke another publisher's releases. On restart,
//! recheck the pinned key before trusting even a locally saved policy.
use super::*;
use crate::market_index::{output::verify_index_bytes, release_policy::Policy};
use chrono::{DateTime, Utc};

#[derive(Debug)]
struct Snapshot {
    at: DateTime<Utc>,
    digest: String,
    policy: Policy,
}

impl Snapshot {
    fn parse(raw: &[u8], payload: &Value) -> Result<Self, String> {
        if payload["schema_version"] != 3 || payload["version"] != 3 {
            return Err("market policy: expected v3".into());
        }
        let at = serde_json::from_value(payload["generated_at"].clone())
            .map_err(|_| "market policy: invalid generation timestamp")?;
        let policy = Policy::parse(payload["release_policy"].clone())?;
        Ok(Self {
            at,
            digest: crate::market_download::sha256_hex(raw),
            policy,
        })
    }
}

pub(super) struct OfficialPolicy {
    path: PathBuf,
    current: RwLock<Result<Option<Snapshot>, String>>,
}

impl OfficialPolicy {
    pub(super) fn open(profile: &Path) -> Self {
        let path = profile.join("official-market-v3.signed");
        let snapshot = Self::read(&path, default_github_index().public_key.as_deref());
        Self {
            path,
            current: RwLock::new(snapshot),
        }
    }

    fn read(path: &Path, public_key: Option<&str>) -> Result<Option<Snapshot>, String> {
        if !path.try_exists().map_err(|e| e.to_string())? {
            return Ok(None);
        }
        let bytes = crate::agipkg::read_file(path, (MARKET_MAX_INDEX_BYTES + 4100) as u64)?;
        let invalid = "market policy: invalid signed snapshot";
        let size = u32::from_be_bytes(
            bytes
                .get(..4)
                .ok_or(invalid)?
                .try_into()
                .map_err(|_| invalid)?,
        ) as usize;
        if size > 4096 || bytes.len() < size + 4 {
            return Err(invalid.into());
        }
        let (sig, raw) = bytes[4..].split_at(size);
        let key = public_key.ok_or(invalid)?;
        if !verify_index_bytes(raw, sig, None, Some(key))?.1 {
            return Err(invalid.into());
        }
        let payload = serde_json::from_slice(raw).map_err(|_| invalid)?;
        Snapshot::parse(raw, &payload).map(Some)
    }

    pub(super) fn observed(&self) -> bool {
        !self
            .current
            .read()
            .is_ok_and(|state| matches!(*state, Ok(None)))
    }

    // Called only after remote signature and schema validation.
    pub(super) fn store(
        &self,
        raw: &[u8],
        signature: &[u8],
        payload: &Value,
    ) -> Result<(), String> {
        let next = Snapshot::parse(raw, payload)?;
        let mut guard = self
            .current
            .write()
            .map_err(|_| "market policy unavailable")?;
        if let Ok(Some(current)) = &*guard {
            if next.digest == current.digest {
                return Ok(());
            }
            if next.at <= current.at {
                return Err("market policy: stale or conflicting catalog".into());
            }
        }
        let mut bytes = (signature.len() as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(signature);
        bytes.extend_from_slice(raw);
        crate::agipkg::write_atomic(&self.path, &bytes)
            .map_err(|e| format!("market policy: {e}"))?;
        *guard = Ok(Some(next));
        Ok(())
    }
}

impl PluginMarketService {
    pub(crate) fn check_official_release(
        &self,
        manifest: &agistack_runtime::PluginManifestV2,
        trust: &crate::agipkg::PackageTrust,
        install: bool,
    ) -> Result<(), String> {
        let Some(signer) = trust.signer_key_id.as_deref() else {
            return Ok(());
        };
        if !crate::market_packs::official_key_id().is_ok_and(|id| id == signer) {
            return Ok(());
        }
        let state = self
            .official_policy
            .current
            .read()
            .map_err(|_| "market policy unavailable")?;
        if let Some(snapshot) = state
            .as_ref()
            .map_err(|err| format!("market policy: {err}"))?
        {
            snapshot
                .policy
                .allows(&manifest.id, &manifest.version, install)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn signed_policy_survives_restart_and_rejects_replay_and_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("demo.key");
        crate::agipkg::keygen(&key).unwrap();
        let pk = std::fs::read_to_string(key.with_extension("pub")).unwrap();
        let mut payload = json!({"schema_version":3, "version":3, "generated_at":"2026-01-02T00:00:00Z",
        "packages":[],"release_policy":{"schema_version":1,"releases":[
          {"plugin_id":"demo.test","version":"1.0.0","archive_sha256":"a".repeat(64),"state":"withdrawn","reason":"sunset"},
          {"plugin_id":"demo.test","version":"1.1.0","archive_sha256":"b".repeat(64),"state":"revoked","reason":"revoked"}
        ]}});
        let bytes = serde_json::to_vec(&payload).unwrap();
        let (_, signature) = crate::agipkg::sign_detached(&bytes, &key).unwrap();
        let state = OfficialPolicy::open(dir.path());
        state.store(&bytes, &signature, &payload).unwrap();
        let policy = OfficialPolicy::read(&state.path, Some(pk.trim()))
            .unwrap()
            .unwrap()
            .policy;
        assert!(policy.allows("demo.test", "1.0.0", false).is_ok());
        assert!(policy.allows("demo.test", "1.0.0", true).is_err());
        assert!(policy.allows("demo.test", "1.1.0", false).is_err());
        payload["generated_at"] = json!("2026-01-01T00:00:00Z");
        assert!(state
            .store(&serde_json::to_vec(&payload).unwrap(), &signature, &payload)
            .is_err());
        std::fs::write(&state.path, b"broken").unwrap();
        assert!(OfficialPolicy::read(&state.path, Some(pk.trim())).is_err());
    }
}
