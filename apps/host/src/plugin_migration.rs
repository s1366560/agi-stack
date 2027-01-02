//! Downgrade before launching a pre-family host. Opening the normal stores
//! here could trigger automatic migration again or run plugin code.
use crate::{cli::HostProfile, profile_lock};
use agistack_plugins::InstalledVersionsLedger;
use std::{fs, path::Path};

pub(super) fn run(data_dir: &Path, profile: &str, rollback: bool) -> Result<(), String> {
    let profile =
        HostProfile::parse(profile).ok_or("expected --profile cloud|desktop|headless|acp")?;
    let _ownership = profile_lock::acquire(profile, data_dir).map_err(|e| e.to_string())?;
    let profiles = data_dir.join("profiles");
    let dir = profiles.join(profile.as_str());
    for path in [&profiles, &dir] {
        if !fs::symlink_metadata(path)
            .map_err(|e| format!("{}: {e}", path.display()))?
            .is_dir()
        {
            return Err(format!("expected profile directory: {}", path.display()));
        }
    }
    let layout = if rollback { "legacy" } else { "grouped" };
    match InstalledVersionsLedger::migrate_offline(&dir, rollback)? {
        Some(backup) => println!(
            "Updated {} to {layout} layout. Backup: {}",
            profile.as_str(),
            backup.display()
        ),
        None => println!(
            "No changes required for {} ({layout} layout).",
            profile.as_str()
        ),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_conversion_rejects_a_running_host_and_keeps_the_selected_profile() {
        let data = tempfile::tempdir().unwrap();
        let root = data.path();
        let profile = root.join("profiles/desktop");
        fs::create_dir_all(&profile).unwrap();
        let path = profile.join("installed-versions.json");
        let id = "agistack.workflows";
        let flat = serde_json::json!({"packages": {id: {
            "plugin_id": id, "version": "1", "source": "local", "sha256": "digest",
            "installed_at_ms": 1, "updated_at_ms": 2
        }}});
        fs::write(&path, flat.to_string()).unwrap();
        let active = profile_lock::acquire(HostProfile::Cloud, root).unwrap();
        assert!(run(root, "desktop", false)
            .unwrap_err()
            .contains("already holds"));
        drop(active);
        assert!(run(root, "../desktop", false).is_err());
        assert!(run(root, "cloud", false).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), flat.to_string());
        let read =
            || serde_json::from_slice::<serde_json::Value>(&fs::read(&path).unwrap()).unwrap();
        run(root, "desktop", false).unwrap();
        assert_eq!(
            read()["packages"]["agistack.automations"]["components"][id],
            flat["packages"][id]
        );
        run(root, "desktop", true).unwrap();
        assert_eq!(read(), flat);
    }
}
