//! Unit tests for `retired_packages` schema validation in `HostCompatibilityPolicy`.

use std::fs;

use serde_json::json;

use super::v2::HostCompatibilityPolicy;

#[test]
fn loads_valid_retired_packages_policy_and_defaults_preserve_legacy_index() {
    let dir = tempfile::tempdir().unwrap();
    let policy_path = dir.path().join("host-compatibility.json");
    fs::write(
        &policy_path,
        json!({
            "schema_version": 1,
            "host_releases": [],
            "retired_packages": {
                "agistack.plugin-tools": {
                    "replaced_by": "agistack.agent-runtime",
                    "retired_in_host": "0.5.0",
                    "reason": "Consolidated into agent-runtime"
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let policy = HostCompatibilityPolicy::load(&policy_path).unwrap();
    let retired = policy
        .retired_packages
        .get("agistack.plugin-tools")
        .unwrap();
    assert_eq!(
        retired.replaced_by.as_deref(),
        Some("agistack.agent-runtime")
    );
    assert_eq!(retired.retired_in_host.as_deref(), Some("0.5.0"));
    assert!(retired.preserve_legacy_index);
}

#[test]
fn rejects_self_replacing_or_invalid_semver_retired_packages() {
    let dir = tempfile::tempdir().unwrap();
    let self_ref = dir.path().join("self-ref.json");
    fs::write(
        &self_ref,
        json!({
            "schema_version": 1,
            "host_releases": [],
            "retired_packages": {
                "agistack.rightbar": {
                    "replaced_by": "agistack.rightbar"
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let err = HostCompatibilityPolicy::load(&self_ref).unwrap_err();
    assert!(err.contains("must not reference itself"), "{err}");

    let bad_ver = dir.path().join("bad-ver.json");
    fs::write(
        &bad_ver,
        json!({
            "schema_version": 1,
            "host_releases": [],
            "retired_packages": {
                "agistack.rightbar": {
                    "retired_in_host": "not-semver"
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let err = HostCompatibilityPolicy::load(&bad_ver).unwrap_err();
    assert!(err.contains("invalid SemVer"), "{err}");
}
