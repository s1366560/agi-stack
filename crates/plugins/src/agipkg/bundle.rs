//! Signed distribution units. The inner packages stay byte-identical so older
//! installs, independent grants, private data, leases and rollback still work.
use super::{
    canonical, codec, err, read_archive, sha256, sign_detached, verify_detached, Files, SIGNATURE,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

/// First member names the distribution. Only explicit pack requests expand it.
pub use agistack_runtime::PLUGIN_FAMILIES as GROUPS;
const DESCRIPTOR: &str = "backend/bundle.json";

pub(crate) fn group(id: &str) -> Option<&'static [&'static str]> {
    GROUPS
        .iter()
        .copied()
        .find(|g| g[0] != super::automations::ID && g.contains(&id))
}

pub(crate) fn seed(dir: &Path, id: &str) -> Option<PathBuf> {
    let path = dir.join(format!("{}.agibundle", group(id)?[0]));
    path.is_file().then_some(path)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Descriptor {
    format: String,
    root: String,
    members: BTreeMap<String, String>,
}

pub struct VerifiedBundle {
    pub root: String,
    pub signer_key_id: String,
    pub trusted: bool,
    pub members: BTreeMap<String, Vec<u8>>,
}

fn member_name(id: &str) -> String {
    format!("backend/{id}.agipkg")
}

fn check_member(id: &str, bytes: &[u8], signer: &str) -> Result<(), String> {
    let member = super::verify(bytes, None)?;
    if member.manifest.id != id || member.signer_key_id.as_deref() != Some(signer) {
        return Err(format!(
            "bundle member identity or publisher mismatch: {id}"
        ));
    }
    Ok(())
}

/// Verify every nested archive before returning even one member. Never apply
/// outer package grants to the guest or treat a valid signature as trust.
pub fn verify(bytes: &[u8], trusted_keys: Option<&Path>) -> Result<VerifiedBundle, String> {
    let mut files = codec::decode(bytes)?;
    let data = files
        .remove(DESCRIPTOR)
        .ok_or("missing bundle descriptor")?;
    let signature = files.remove(SIGNATURE).ok_or("missing bundle signature")?;
    let (signer_key_id, trusted) = verify_detached(&data, &signature, trusted_keys, None)?;
    let doc: Descriptor = serde_json::from_slice(&data).map_err(err)?;
    let members = group(&doc.root).ok_or("unknown bundle")?;
    if doc.format != "agistack.bundle.v1"
        || doc.root != members[0]
        || data != canonical(&doc)?
        || files.len() != members.len()
        || doc.members.len() != members.len()
    {
        return Err("invalid bundle descriptor or membership".into());
    }
    let mut payload = BTreeMap::new();
    for &id in members {
        let bytes = files
            .remove(&member_name(id))
            .ok_or("missing bundle member")?;
        if doc.members.get(id) != Some(&sha256(&bytes)) {
            return Err(format!("bundle member digest mismatch: {id}"));
        }
        check_member(id, &bytes, &signer_key_id)?;
        payload.insert(id.to_owned(), bytes);
    }
    Ok(VerifiedBundle {
        root: doc.root,
        signer_key_id,
        trusted,
        members: payload,
    })
}

fn encode(
    group: &[&str],
    packages: &mut BTreeMap<String, PathBuf>,
    key: &Path,
) -> Result<Vec<u8>, String> {
    let mut files = Files::new();
    let mut doc = Descriptor {
        format: "agistack.bundle.v1".into(),
        root: group[0].into(),
        members: BTreeMap::new(),
    };
    for &id in group {
        let path = packages
            .remove(id)
            .ok_or_else(|| format!("missing bundle member {id}"))?;
        let bytes = read_archive(&path)?;
        doc.members.insert(id.to_owned(), sha256(&bytes));
        files.insert(member_name(id), bytes);
    }
    let data = canonical(&doc)?;
    let (signer, signature) = sign_detached(&data, key)?;
    for &id in group {
        check_member(id, &files[&member_name(id)], &signer)?;
    }
    files.insert(DESCRIPTOR.into(), data);
    files.insert(SIGNATURE.into(), signature);
    codec::encode(&files)
}

/// Combine complete groups and copy all remaining signed archives unchanged.
/// Staging in a sibling directory prevents publishing partial distributions.
pub fn distribute(input: &Path, output: &Path, key: &Path) -> Result<usize, String> {
    if output.try_exists().map_err(err)? {
        return Err("choose a new distribution directory".into());
    }
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut packages = BTreeMap::new();
    for item in fs::read_dir(input).map_err(err)? {
        let path = item.map_err(err)?.path();
        if path.extension().is_none_or(|ext| ext != "agipkg") {
            continue;
        }
        let member = super::verify(&read_archive(&path)?, None)?;
        let id = member.manifest.id;
        if member.signer_key_id.is_none()
            || !agistack_runtime::is_valid_plugin_id(&id)
            || packages.insert(id.clone(), path).is_some()
        {
            return Err(format!("expected one signed package per ID: {id}"));
        }
    }
    if packages.is_empty() {
        return Err("no signed packages found".into());
    }
    fs::create_dir_all(parent).map_err(err)?;
    let stage = tempfile::tempdir_in(parent).map_err(err)?;
    let mut count = 0;
    // Automations is already an independently signed release envelope.
    // Never ship a second copy, nor replace a different signed child with
    // whichever bytes happened to be embedded in the parent.
    if let Some(path) = packages.remove(super::automations::ID) {
        let bytes = read_archive(&path)?;
        let pkg = super::verify(&bytes, None)?;
        if pkg.manifest.id != super::automations::ID || pkg.signer_key_id.is_none() {
            return Err("automation distribution input changed".into());
        }
        for id in super::automations::COMPONENTS {
            if let Some(path) = packages.remove(id) {
                let child = read_archive(&path)?;
                if pkg.files.get(&member_name(id)) != Some(&child) {
                    return Err(format!(
                        "automation release has different signed bytes for {id}"
                    ));
                }
            }
        }
        let name = format!("{}-{}.agipkg", pkg.manifest.id, pkg.manifest.version);
        fs::write(stage.path().join(name), bytes).map_err(err)?;
        count += 1;
    }
    for &members in GROUPS {
        if members[0] == super::automations::ID {
            // Legacy standalone children remain separately installable.
            continue;
        }
        if members.iter().any(|id| packages.contains_key(*id)) {
            let bytes = encode(members, &mut packages, key)?;
            let name = format!("{}.agibundle", members[0]);
            fs::write(stage.path().join(name), bytes).map_err(err)?;
            count += 1;
        }
    }
    for (id, path) in packages {
        let bytes = read_archive(&path)?;
        let pkg = super::verify(&bytes, None)?;
        if pkg.manifest.id != id || pkg.signer_key_id.is_none() {
            return Err(format!("distribution input changed: {id}"));
        }
        let name = format!("{id}-{}.agipkg", pkg.manifest.version);
        fs::write(stage.path().join(name), bytes).map_err(err)?;
        count += 1;
    }
    fs::rename(stage.path(), output).map_err(err)?;
    Ok(count)
}

pub(crate) fn load(path: &Path, profile: &Path) -> Result<VerifiedBundle, String> {
    let keys = profile.join(super::publishers::TRUSTED_PUBLISHERS_FILE);
    let trusted = keys.try_exists().map_err(err)?.then_some(keys.as_path());
    let bundle = verify(&read_archive(path)?, trusted)?;
    if !bundle.trusted {
        return Err("untrusted bundle publisher".into());
    }
    Ok(bundle)
}

pub(crate) fn read_member(path: &Path, profile: &Path, id: &str) -> Result<Vec<u8>, String> {
    load(path, profile)?
        .members
        .remove(id)
        .ok_or_else(|| format!("missing bundle member {id}"))
}
