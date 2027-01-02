//! Distribution policy names exact immutable archives. It is included in
//! the signed v3 catalog even when a release is no longer downloadable.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum State {
    Deprecated,
    Withdrawn,
    Revoked,
    Retired,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Entry {
    plugin_id: String,
    version: String,
    archive_sha256: String,
    state: State,
    reason: String,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub(crate) struct Policy {
    schema_version: u32,
    releases: Vec<Entry>,
    #[serde(skip)]
    index: BTreeMap<(String, String), usize>,
}

impl Policy {
    pub(super) fn load(path: Option<&Path>) -> Result<Self, String> {
        let value = match path {
            Some(path) => serde_json::from_slice(&read_file(path, 1024 * 1024)?)
                .map_err(|e| format!("invalid market policy: {e}"))?,
            None => json!({"schema_version":1,"releases":[]}),
        };
        Self::parse(value)
    }

    pub(crate) fn parse(value: Value) -> Result<Self, String> {
        let mut policy: Self =
            serde_json::from_value(value).map_err(|e| format!("invalid market policy: {e}"))?;
        if policy.schema_version != 1 {
            return Err("unsupported market policy version".into());
        }
        for (i, entry) in policy.releases.iter().enumerate() {
            if !agistack_runtime::is_valid_plugin_id(&entry.plugin_id)
                || Version::parse(&entry.version).is_err()
                || entry.archive_sha256.len() != 64
                || !entry
                    .archive_sha256
                    .bytes()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
                || entry.reason.trim().is_empty()
                || policy
                    .index
                    .insert((entry.plugin_id.clone(), entry.version.clone()), i)
                    .is_some()
            {
                return Err(format!("invalid or duplicate market policy entry {i}"));
            }
        }
        Ok(policy)
    }

    pub(crate) fn allows(&self, id: &str, version: &str, install: bool) -> Result<(), String> {
        if let Some(index) = self.index.get(&(id.to_string(), version.to_string())) {
            let entry = &self.releases[*index];
            if matches!(entry.state, State::Revoked | State::Retired)
                || (install && entry.state == State::Withdrawn)
            {
                return Err(format!(
                    "market policy: {id}@{version} {:?}: {}",
                    entry.state, entry.reason
                ));
            }
        }
        Ok(())
    }

    pub(super) fn visible(&self, id: &str, version: &str, digest: &str) -> Result<bool, String> {
        let Some(index) = self.index.get(&(id.into(), version.into())) else {
            return Ok(true);
        };
        let entry = &self.releases[*index];
        if entry.archive_sha256 != digest {
            return Err(format!("market policy digest mismatch for {id}@{version}"));
        }
        Ok(entry.state == State::Deprecated)
    }

    pub(super) fn check_index(payload: &Value) -> Result<(), String> {
        let policy = Self::parse(payload["release_policy"].clone())?;
        for pkg in payload["packages"]
            .as_array()
            .ok_or("missing v3 packages")?
        {
            let id = pkg["id"].as_str().ok_or("missing v3 package id")?;
            let mut seen = std::collections::BTreeSet::new();
            let mut found = false;
            for release in pkg["versions"].as_array().ok_or("missing v3 versions")? {
                let version = release["version"].as_str().ok_or("missing v3 version")?;
                let digest = release["sha256"].as_str().ok_or("missing v3 sha256")?;
                if !seen.insert(version)
                    || Version::parse(version).is_err()
                    || digest.len() != 64
                    || !digest
                        .bytes()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
                {
                    return Err(format!("invalid or duplicate v3 release: {id}@{version}"));
                }
                // Legacy descriptors have neither of these fields. The signed
                // package itself is validated again before any code is loaded.
                if release.get("delivery").is_some() || release.get("schema_version").is_some() {
                    let spec: agistack_runtime::PluginDeliverySpec =
                        serde_json::from_value(release["delivery"].clone())
                            .map_err(|e| format!("invalid delivery for {id}@{version}: {e}"))?;
                    if release["schema_version"] != agistack_runtime::PLUGIN_SCHEMA_VERSION_V3
                        || spec.abi_major != agistack_plugin_abi::PLUGIN_DELIVERY_ABI
                        || spec.data_read_min == 0
                        || !spec.reads(spec.data_write)
                        || spec
                            .provides
                            .iter()
                            .chain(&spec.requires)
                            .any(|(k, v)| !k.starts_with("capability:") || *v == 0)
                    {
                        return Err(format!("invalid delivery for {id}@{version}"));
                    }
                }
                if !policy.visible(id, version, digest)? {
                    return Err(format!("hidden release in v3 index: {id}@{version}"));
                }
                found |= pkg["version"] == version;
            }
            if !found {
                return Err(format!("missing current release for {id}"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivery_metadata_cannot_be_detached_or_downgraded_in_a_catalog() {
        let mut index = json!({
            "release_policy":{"schema_version":1,"releases":[]},
            "packages":[{"id":"test.notes","version":"1.0.0","versions":[{
                "version":"1.0.0","sha256":"a".repeat(64),"schema_version":"3.0"
            }]}]
        });
        assert!(Policy::check_index(&index).is_err());
        index["packages"][0]["versions"][0]["delivery"] = json!({
            "abi_major":3,"data_read_min":1,"data_read_max":2,"data_write":2
        });
        Policy::check_index(&index).unwrap();
        index["packages"][0]["versions"][0]["delivery"]["abi_major"] = json!(4);
        assert!(Policy::check_index(&index).is_err());
        index["packages"][0]["versions"][0]["delivery"]["abi_major"] = json!(3);
        index["packages"][0]["versions"][0]["schema_version"] = json!("2.1");
        assert!(Policy::check_index(&index).is_err());
    }

    #[test]
    fn policy_binds_exact_bytes_and_rejects_conflicts() {
        let sha = "a".repeat(64);
        let entry = json!({"plugin_id":"test.guest","version":"1.0.0","archive_sha256":sha,"state":"revoked","reason":"withdrawal"});
        let value = json!({"schema_version":1,"releases":[entry]});
        let p = Policy::parse(value.clone()).unwrap();
        assert!(!p.visible("test.guest", "1.0.0", &sha).unwrap());
        assert!(p.visible("test.guest", "1.1.0", &sha).unwrap());
        assert!(p.visible("test.guest", "1.0.0", &"b".repeat(64)).is_err());
        assert!(Policy::parse(json!({"schema_version":1,"releases":[entry,entry]})).is_err());
        let mut index = json!({"version":3,"schema_version":3,"release_policy":value,"packages":[{"id":"test.guest","version":"1.0.0","versions":[{"version":"1.0.0","sha256":sha}]}]});
        assert!(v2::parse_market_index_any(&index, "test", "https://example.com").is_err());
        index["packages"] = json!([]);
        v2::parse_market_index_any(&index, "test", "https://example.com").unwrap();
    }
}
