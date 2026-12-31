use super::*;
use crate::agipkg::sha256;
use serde_json::{json, Value};
use std::{fs, path::Path};

const OWNER: &str = "agistack.agent-runtime";
const CHILD: &str = "agistack.deliverables";
const FILE: &str = "installed-versions.json";

fn record(id: &str, version: &str) -> Value {
    json!({
        "plugin_id": id, "version": version, "source": "market:local",
        "installed_at_ms": 10, "updated_at_ms": 20,
        "sha256": format!("{id}:{version}"),
        "package_trust": {
            "portable": true, "signer_key_id": "signer", "trusted": true,
            "risk_accepted": false, "curated": false
        }
    })
}

fn legacy(ids: &[&str]) -> Value {
    let mut flat = json!({"packages": {}, "parallel": {}});
    for id in ids {
        let mut current = record(id, "2.0.0");
        current["previous_version"] = json!("1.0.0");
        flat["packages"][id] = current;
        flat["parallel"][id] = json!({
            "installation": format!("installation-{id}"), "revision": u64::MAX,
            "previous": record(id, "1.0.0"), "unavailable_optional": ["optional.tool"]
        });
    }
    flat
}

fn read(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn migrate(dir: &Path, rollback: bool) -> Option<std::path::PathBuf> {
    InstalledVersionsLedger::migrate_offline(dir, rollback).unwrap()
}

#[test]
fn eight_legacy_records_become_three_owners_with_independent_parallel_history() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let path = root.join(FILE);
    let patch = root.join("profile.patch.yaml");
    let storage = root.join(CHILD).join("data");
    fs::create_dir(storage.parent().unwrap()).unwrap();
    fs::write(&storage, b"local state").unwrap();
    let grants = b"plugins:
  agistack.agent-runtime:
    enabled: true
    granted_permissions: ['event:publish:agent.result']
  agistack.deliverables:
    enabled: false
    granted_permissions: []
    config: {view: compact}
";
    fs::write(&patch, grants).unwrap();
    let check_scopes = || {
        let policy = crate::ProfilePatchFile::try_load(&patch).unwrap();
        policy.validate_supported().unwrap();
        let defaults = [
            "event:publish:agent.result".into(),
            "storage:journal:self".into(),
        ];
        assert!(policy.is_enabled(OWNER, false));
        assert!(!policy.is_enabled(CHILD, true));
        assert_eq!(
            policy.granted_permissions_for(OWNER, &defaults),
            ["event:publish:agent.result"]
        );
        assert!(policy.granted_permissions_for(CHILD, &defaults).is_empty());
        assert_eq!(
            policy.plugins[CHILD].config,
            Some(json!({"view": "compact"}))
        );
        assert!(policy.plugins[OWNER].config.is_none());
        assert_eq!(fs::read(&patch).unwrap(), grants);
        assert_eq!(fs::read(&storage).unwrap(), b"local state");
    };
    check_scopes();
    let ids: Vec<_> = PLUGIN_FAMILIES
        .iter()
        .flat_map(|group| group.iter().copied())
        .collect();
    assert_eq!(ids.len(), 8);
    let original = legacy(&ids);
    let raw = serde_json::to_vec(&original).unwrap();
    fs::write(&path, &raw).unwrap();

    let mut startup = InstalledVersionsLedger::load(&path);
    assert_eq!(fs::read(&path).unwrap(), raw);
    assert!(serde_json::to_vec(&startup).is_err());
    startup.migrate_locked(&path).unwrap();
    startup.migrate_locked(&path).unwrap();
    assert!(migrate(root, false).is_none());
    let backup = root.join(format!("installed-versions.upgrade.{}.bak", sha256(&raw)));
    assert_eq!(fs::read(backup).unwrap(), raw);
    check_scopes();
    let grouped = read(&path);
    assert_eq!(grouped["packages"].as_object().unwrap().len(), 3);
    assert!(grouped.get("parallel").is_none());
    for id in ids {
        let mut component = grouped["packages"][plugin_owner(id)]["components"][id].clone();
        let release = component
            .as_object_mut()
            .unwrap()
            .remove("parallel")
            .unwrap();
        assert_eq!(component, original["packages"][id]);
        assert_eq!(release, original["parallel"][id]);
    }
    let restarted = InstalledVersionsLedger::load(&path);
    assert_eq!(restarted.packages, startup.packages);
    assert_eq!(restarted.parallel, startup.parallel);
    assert_eq!(
        serde_json::to_vec_pretty(&restarted).unwrap(),
        fs::read(&path).unwrap()
    );
    assert_eq!(read(&migrate(root, true).unwrap()), grouped);
    assert_eq!(read(&path), original);
    assert!(migrate(root, true).is_none());
    check_scopes();
}

#[test]
fn partial_group_does_not_create_owner_and_rollback_uses_latest_writes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let path = root.join(FILE);
    let similar = "agistack.deliverables.custom";
    let original = legacy(&[CHILD, similar]);
    fs::write(&path, original.to_string()).unwrap();
    let backup = migrate(root, false).unwrap();
    let grouped = read(&path);
    assert_eq!(grouped["packages"][similar], original["packages"][similar]);
    assert_eq!(grouped["parallel"][similar], original["parallel"][similar]);
    assert!(grouped["packages"][OWNER]["components"]
        .get(OWNER)
        .is_none());

    let mut ledger = InstalledVersionsLedger::load(&path);
    assert!(!ledger.packages.contains_key(OWNER));
    let mut latest = record(CHILD, "3.0.0");
    latest["previous_version"] = json!("2.0.0");
    let prior = ledger.packages.insert(
        CHILD.into(),
        serde_json::from_value(latest.clone()).unwrap(),
    );
    ledger.parallel.get_mut(CHILD).unwrap().previous = prior;
    ledger.save(&path).unwrap();
    let current = read(&path);
    assert_eq!(read(&migrate(root, true).unwrap()), current);
    let flat = read(&path);
    assert_eq!(flat["packages"][CHILD], latest);
    assert_eq!(
        flat["parallel"][CHILD]["previous"],
        original["packages"][CHILD]
    );
    assert!(flat["packages"].get(OWNER).is_none());
    assert_eq!(read(&backup), original);
    migrate(root, false).unwrap();
    assert_eq!(read(&path), current);
}

#[test]
fn conflicting_snapshot_or_backup_never_replaces_the_authoritative_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let path = root.join(FILE);
    let original = legacy(&[CHILD]).to_string();
    fs::write(&path, &original).unwrap();
    let mut stale = InstalledVersionsLedger::load(&path);
    let changed = legacy(&[OWNER, CHILD]).to_string();
    fs::write(&path, &changed).unwrap();
    assert!(stale.migrate_locked(&path).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), changed);

    // Simulate a crash on either side of the atomic ledger replacement.
    let backup = root.join(format!(
        "installed-versions.upgrade.{}.bak",
        sha256(changed.as_bytes())
    ));
    fs::write(&backup, b"different").unwrap();
    assert!(InstalledVersionsLedger::migrate_offline(root, false).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), changed);
    assert_eq!(fs::read(&backup).unwrap(), b"different");
    fs::write(&backup, &changed).unwrap();
    let mut second = InstalledVersionsLedger::load(&path);
    assert_eq!(migrate(root, false), Some(backup));
    second.migrate_locked(&path).unwrap();
    assert!(migrate(root, false).is_none());
    assert!(stale.migrate_locked(&path).is_err());
}

#[test]
fn unreadable_mixed_duplicate_or_misassigned_ledger_cannot_be_saved_as_empty() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let path = root.join(FILE);
    let item = record(CHILD, "1");
    let grouped = json!({"packages": {OWNER: {"components": {CHILD: &item}}}});
    let mut mixed = grouped.clone();
    mixed["packages"][CHILD] = item.clone();
    let mut parallel = grouped.clone();
    parallel["parallel"] = legacy(&[CHILD])["parallel"].clone();
    let mut wrong = legacy(&[CHILD]);
    wrong["parallel"][CHILD]["previous"]["plugin_id"] = json!(OWNER);
    let mut future = legacy(&[CHILD]);
    future["packages"][CHILD]["package_trust"]["future"] = json!("unsupported");
    let duplicate = format!(r#""{CHILD}":{item},"{CHILD}":{item}"#);
    for broken in [
        "{".to_string(),
        "{}".into(),
        mixed.to_string(),
        parallel.to_string(),
        wrong.to_string(),
        future.to_string(),
        format!(r#"{{"packages":{{{duplicate}}}}}"#),
        format!(r#"{{"packages":{{"{OWNER}":{{"components":{{{duplicate}}}}}}}}}"#),
        json!({"packages": {"third.party": {"components": {CHILD: &item}}}}).to_string(),
        json!({"packages": {OWNER: &item}}).to_string(),
        json!({"packages": {OWNER: {"components": {}}}}).to_string(),
        json!({"packages": {OWNER: {"components": {CHILD: &item}, "version": "1"}}}).to_string(),
    ] {
        fs::write(&path, &broken).unwrap();
        let mut loaded = InstalledVersionsLedger::load(&path);
        assert!(loaded.migrate_locked(&path).is_err(), "{broken}");
        assert!(serde_json::to_vec(&loaded).is_err());
        assert!(loaded.save(&path).is_err());
        assert!(InstalledVersionsLedger::default().save(&path).is_err());
        for rollback in [false, true] {
            assert!(InstalledVersionsLedger::migrate_offline(root, rollback).is_err());
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), broken);
    }
}

#[test]
fn offline_operation_waits_for_profile_recovery_and_exclusive_lock() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    assert!(migrate(root, false).is_none());
    let path = root.join(FILE);
    let raw = legacy(&[CHILD]).to_string();
    fs::write(&path, &raw).unwrap();
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .open(root.join("profile.patch.lock"))
        .unwrap();
    fs2::FileExt::try_lock_exclusive(&lock).unwrap();
    assert!(InstalledVersionsLedger::migrate_offline(root, false).is_err());
    drop(lock);
    for kind in ["cleanup", "rollback", "policy-change"] {
        let marker = root.join(format!("profile.patch.{kind}"));
        fs::write(&marker, b"pending").unwrap();
        assert!(InstalledVersionsLedger::migrate_offline(root, false).is_err());
        assert!(InstalledVersionsLedger::load(&path)
            .migrate_locked(&path)
            .is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), raw);
        fs::remove_file(marker).unwrap();
    }
    assert!(migrate(root, false).is_some());
}

#[cfg(unix)]
#[test]
fn never_follow_a_ledger_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let raw = legacy(&[CHILD]).to_string();
    let target = root.join("other");
    fs::write(&target, &raw).unwrap();
    std::os::unix::fs::symlink(&target, root.join(FILE)).unwrap();
    assert!(InstalledVersionsLedger::migrate_offline(root, false).is_err());
    assert_eq!(fs::read_to_string(&target).unwrap(), raw);
    assert!(root.join(FILE).is_symlink());
}

#[test]
fn migration_preserves_cloud_claims_pending_retirements_and_legacy_automation_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let path = root.join(FILE);
    let id = "agistack.workflows";
    let mut flat = legacy(&[id]);
    flat["packages"][id]["seed_installation"] = json!({"id":"seed:w","revision":0});
    flat["parallel"][id]["installation"] = json!("seed:w");
    flat["parallel"][id]["previous"]["seed_installation"] = json!({"id":"seed:old","revision":17});
    flat["pending_seed_retirement"] =
        json!({"plugin_id":"agistack.orchestration","installation":"seed:s"});
    fs::write(&path, flat.to_string()).unwrap();
    let mut startup = InstalledVersionsLedger::load(&path);
    startup.migrate_locked(&path).unwrap();
    let current = read(&path);
    let group = &current["packages"]["agistack.automations"]["components"];
    assert_eq!(group.as_object().unwrap().len(), 1);
    assert_eq!(group[id]["source"], "market:local");
    assert_eq!(
        group[id]["seed_installation"],
        flat["packages"][id]["seed_installation"]
    );
    assert_eq!(group[id]["parallel"], flat["parallel"][id]);
    assert_eq!(
        current["pending_seed_retirement"],
        flat["pending_seed_retirement"]
    );
    assert!(!startup.packages.contains_key("agistack.automations"));
    migrate(root, true).unwrap();
    assert_eq!(read(&path), flat);
}

#[test]
fn retirement_stays_with_exact_member_through_migration_and_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FILE);
    let mut original = legacy(&[OWNER]);
    original["retired"][CHILD] = json!({
        "generation": "retirement-one", "version": "1.0.0",
        "signer_key_id": "publisher", "dir_sha256": "aa".repeat(32),
        "data_write": 3, "requires_vault": true, "phase": "cleanup_pending",
        "installed_dir_digest": null, "artifacts": ["bb".repeat(32)]
    });
    fs::write(&path, original.to_string()).unwrap();
    for rollback in [false, true] {
        assert!(migrate(dir.path(), rollback).is_some());
        let ledger = InstalledVersionsLedger::try_load(&path).unwrap();
        assert!(ledger.packages.contains_key(OWNER));
        assert!(!ledger.packages.contains_key(CHILD));
        assert_eq!(read(&path)["retired"], original["retired"]);
    }
    let mut conflict = legacy(&[OWNER, CHILD]);
    conflict["retired"] = original["retired"].clone();
    fs::write(&path, conflict.to_string()).unwrap();
    assert!(InstalledVersionsLedger::migrate_offline(dir.path(), false).is_err());
    assert_eq!(read(&path), conflict);
}
