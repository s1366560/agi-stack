//! SemVer constraint matching, compatibility evaluation, per-profile
//! `compatibility.json` exemptions, and minimal-diff `profile.patch.yaml`.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::path::Path;

pub use crate::config::patch::{PluginPatchOverride, ProfilePatchFile};
use serde::{Deserialize, Serialize};

pub const AGISTACK_PLUGIN_API_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Normalized SemVer (`major.minor.patch[-pre]`) with total ordering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<String>,
}

impl SemVer {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim().trim_start_matches('v');
        let no_build = trimmed.split('+').next().unwrap_or(trimmed);
        let (core, pre) = match no_build.split_once('-') {
            Some((c, p)) => (c, Some(p.to_string())),
            None => (no_build, None),
        };
        let parts: Vec<&str> = core.split('.').collect();
        if parts.is_empty() || parts.len() > 3 {
            return Err(format!("invalid semver '{raw}'"));
        }
        let major = parts[0]
            .parse::<u64>()
            .map_err(|_| format!("invalid semver major in '{raw}'"))?;
        let minor = if parts.len() >= 2 {
            parts[1]
                .parse::<u64>()
                .map_err(|_| format!("invalid semver minor in '{raw}'"))?
        } else {
            0
        };
        let patch = if parts.len() == 3 {
            parts[2]
                .parse::<u64>()
                .map_err(|_| format!("invalid semver patch in '{raw}'"))?
        } else {
            0
        };
        Ok(Self {
            major,
            minor,
            patch,
            pre,
        })
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                // Keep legacy non-SemVer suffixes ordered, but compare valid
                // prerelease identifiers numerically just like the catalog.
                (Some(a), Some(b)) => semver::Prerelease::new(a)
                    .ok()
                    .cmp(&semver::Prerelease::new(b).ok())
                    .then_with(|| a.cmp(b)),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

pub use agistack_runtime::dependency_version_matches as semver_matches_range;

/// Compatibility evaluation status for a plugin version against the running host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompatibilityState {
    Compatible,
    Exempted,
    Incompatible,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompatibilityReport {
    pub state: CompatibilityState,
    pub host_api_version: String,
    pub required_engine: Option<String>,
    pub current_platform: String,
    pub reason: Option<String>,
}

/// Per-profile compatibility exemption persisted in `compatibility.json`.
/// Bound to exact `(plugin_id, allowed_version, host_api_version)` so neither
/// plugin nor host upgrades silently inherit an old risk acceptance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompatibilityExemption {
    pub plugin_id: String,
    pub allowed_version: String,
    #[serde(default)]
    pub host_api_version: String,
    pub reason: String,
    pub granted_at_ms: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompatibilityStore {
    #[serde(default)]
    pub exemptions: BTreeMap<String, CompatibilityExemption>,
}

impl CompatibilityStore {
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("create dir: {e}"))?;
        }
        let body = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(path, body).map_err(|e| format!("write {}: {e}", path.display()))
    }

    pub fn evaluate(
        &self,
        plugin_id: &str,
        version: &str,
        engine_range: Option<&str>,
        platforms: &[String],
    ) -> CompatibilityReport {
        self.evaluate_for_profile(plugin_id, version, engine_range, platforms, None)
    }

    pub fn evaluate_for_profile(
        &self,
        plugin_id: &str,
        version: &str,
        engine_range: Option<&str>,
        platforms: &[String],
        runtime_profile: Option<&str>,
    ) -> CompatibilityReport {
        let os_platform = current_host_platform();
        let active_profile = runtime_profile
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let current_platform = match active_profile.as_deref() {
            Some(prof) => format!("{os_platform}/{prof}"),
            None => os_platform.to_string(),
        };
        let mut issues = Vec::new();

        if let Some(range) = engine_range {
            match semver_matches_range(AGISTACK_PLUGIN_API_VERSION, range) {
                Ok(true) => {}
                Ok(false) => issues.push(format!(
                    "requires engine '{range}', current host API is '{AGISTACK_PLUGIN_API_VERSION}'"
                )),
                Err(e) => issues.push(format!("invalid engine constraint '{range}': {e}")),
            }
        }

        if !platforms.is_empty()
            && !platforms.iter().any(|p| {
                let norm = p.trim().to_ascii_lowercase();
                if norm == "*" || norm == "all" || norm == os_platform {
                    return true;
                }
                match active_profile.as_deref() {
                    Some(prof) => {
                        norm == prof || (norm == "web" && matches!(prof, "cloud" | "desktop"))
                    }
                    None => matches!(norm.as_str(), "web" | "desktop" | "cloud"),
                }
            })
        {
            issues.push(format!(
                "supports platforms [{}], current host is '{current_platform}'",
                platforms.join(", ")
            ));
        }

        if issues.is_empty() {
            return CompatibilityReport {
                state: CompatibilityState::Compatible,
                host_api_version: AGISTACK_PLUGIN_API_VERSION.to_string(),
                required_engine: engine_range.map(str::to_string),
                current_platform,
                reason: None,
            };
        }

        let combined = issues.join("; ");
        if let Some(ex) = self.exemptions.get(plugin_id) {
            if ex.allowed_version != "*"
                && ex.allowed_version == version
                && ex.host_api_version == AGISTACK_PLUGIN_API_VERSION
            {
                return CompatibilityReport {
                    state: CompatibilityState::Exempted,
                    host_api_version: AGISTACK_PLUGIN_API_VERSION.to_string(),
                    required_engine: engine_range.map(str::to_string),
                    current_platform,
                    reason: Some(format!("exempted ({}) despite: {combined}", ex.reason)),
                };
            }
        }

        CompatibilityReport {
            state: CompatibilityState::Incompatible,
            host_api_version: AGISTACK_PLUGIN_API_VERSION.to_string(),
            required_engine: engine_range.map(str::to_string),
            current_platform,
            reason: Some(combined),
        }
    }
}

pub fn current_host_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_constraints_match_mount_and_contract_checks() {
        for (version, range, expected) in [
            ("1.2.3-beta.1", ">=1.2.3", false),
            ("1.2.3-beta.1", "*", false),
            ("1.2.3-beta.1", ">=1.2.3-beta.0 <1.2.3", true),
            ("0.2.0", "^0", true),
            ("0.3.0", "^0.2", false),
        ] {
            assert_eq!(semver_matches_range(version, range).unwrap(), expected);
            assert_eq!(
                agistack_runtime::dependency_version_satisfies(version, range),
                expected
            );
            assert_eq!(
                agistack_runtime::contract_version_satisfies(version, range).unwrap(),
                expected
            );
        }
        assert!(semver_matches_range("1.0.0", "* || invalid").is_err());
    }

    #[test]
    fn prerelease_order_matches_the_local_catalog() {
        let older = SemVer::parse("1.0.0-rc.2").unwrap();
        let newer = SemVer::parse("1.0.0-rc.10").unwrap();
        assert!(older < newer);
        assert!(newer < SemVer::parse("1.0.0").unwrap());
        assert_eq!(newer, SemVer::parse("1.0.0-rc.10+build.1").unwrap());
    }

    #[test]
    fn semver_range_evaluation_handles_caret_tilde_and_compounds() {
        assert!(semver_matches_range("0.2.0", "^0.2.0").unwrap());
        assert!(!semver_matches_range("0.3.0", "^0.2.0").unwrap());
        assert!(semver_matches_range("1.4.2", "^1.2.0").unwrap());
        assert!(!semver_matches_range("2.0.0", "^1.2.0").unwrap());
        assert!(semver_matches_range("1.2.9", "~1.2.3").unwrap());
        assert!(!semver_matches_range("1.3.0", "~1.2.3").unwrap());
        assert!(semver_matches_range("0.2.0", ">=0.1.0 <1.0.0").unwrap());
        assert!(semver_matches_range("0.2.0", ">=2.0.0 || ^0.2.0").unwrap());
        assert!(!semver_matches_range("0.2.0", ">=9.0.0").unwrap());
    }

    #[test]
    fn compatibility_store_enforces_engine_range_and_exemptions() {
        let mut store = CompatibilityStore::default();
        let r1 = store.evaluate("demo", "2.0.0", Some(">=9.0.0"), &[]);
        assert_eq!(r1.state, CompatibilityState::Incompatible);

        store.exemptions.insert(
            "demo".into(),
            CompatibilityExemption {
                plugin_id: "demo".into(),
                allowed_version: "2.0.0".into(),
                host_api_version: AGISTACK_PLUGIN_API_VERSION.to_string(),
                reason: "operator accepted risk".into(),
                granted_at_ms: 100,
            },
        );
        let r2 = store.evaluate("demo", "2.0.0", Some(">=9.0.0"), &[]);
        assert_eq!(r2.state, CompatibilityState::Exempted);

        // Mismatched host API version or wildcard version must NOT be exempted.
        store.exemptions.insert(
            "demo".into(),
            CompatibilityExemption {
                plugin_id: "demo".into(),
                allowed_version: "*".into(),
                host_api_version: AGISTACK_PLUGIN_API_VERSION.to_string(),
                reason: "wildcard attempt".into(),
                granted_at_ms: 101,
            },
        );
        assert_eq!(
            store.evaluate("demo", "2.0.0", Some(">=9.0.0"), &[]).state,
            CompatibilityState::Incompatible
        );
        store.exemptions.insert(
            "demo".into(),
            CompatibilityExemption {
                plugin_id: "demo".into(),
                allowed_version: "2.0.0".into(),
                host_api_version: "0.1.0".into(),
                reason: "stale host version".into(),
                granted_at_ms: 102,
            },
        );
        assert_eq!(
            store.evaluate("demo", "2.0.0", Some(">=9.0.0"), &[]).state,
            CompatibilityState::Incompatible
        );
    }

    #[test]
    fn profile_patch_records_only_minimal_departures_from_defaults() {
        let mut patch = ProfilePatchFile::default();
        patch.set_enabled("bundle-lsp", false, true);
        assert_eq!(patch.plugins["bundle-lsp"].enabled, Some(false));

        // Returning to default prunes the entry completely.
        patch.set_enabled("bundle-lsp", true, true);
        assert!(!patch.plugins.contains_key("bundle-lsp"));
    }
}
