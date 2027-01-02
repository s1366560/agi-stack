//! One release envelope, two independently authorized execution identities.
//! The no-op outer manifest cannot grant either guest additional authority.
use super::{codec, err, verify_envelope, VerifiedPackage, CHECKSUMS, MANIFEST, SIGNATURE};
use crate::archive::{MAX_ARCHIVE_FILES, MAX_ARCHIVE_TOTAL_BYTES};
use agistack_runtime::{CompatibilityContracts, PluginManifestV2, PluginRuntimeKind};
use std::path::Path;

pub const ID: &str = "agistack.automations";
pub const COMPONENTS: [&str; 2] = ["agistack.orchestration", "agistack.workflows"];
pub(crate) const SOURCE: &str = "component:agistack.automations";
const CAPABILITY: &str = "package:automations-v1";

// The envelope owns its presentation. Rebuild the rest of the manifest from
// protocol defaults so a new label cannot smuggle in an execution surface.
fn manifest(version: &str, presentation: Option<&PluginManifestV2>) -> PluginManifestV2 {
    let mut package = PluginManifestV2::new(ID, ID, version, PluginRuntimeKind::Declarative);
    package.schema_version = "2.1".to_owned();
    if let Some(source) = presentation {
        package.name.clone_from(&source.name);
        package.description.clone_from(&source.description);
        package.category.clone_from(&source.category);
    }
    package.runtime.parallel = true;
    package.compatibility.host_api = Some("^0.2.0".to_owned());
    package
}

fn contracts() -> CompatibilityContracts {
    CompatibilityContracts {
        required_capabilities: vec![CAPABILITY.to_owned()],
        ..Default::default()
    }
}

fn path(id: &str) -> String {
    format!("backend/{id}.agipkg")
}

/// Prepare a private stage. Use the regular pack/sign/verify pipeline afterwards.
pub fn stage(
    stage: &Path,
    version: &str,
    orchestration: &Path,
    workflows: &Path,
) -> Result<PluginManifestV2, String> {
    stage_with_source(stage, version, orchestration, workflows, None)
}

/// Verify the publisher's source against the same protocol as a loaded
/// envelope. The release planner supplies the independently allocated version.
pub fn stage_with_source(
    stage: &Path,
    version: &str,
    orchestration: &Path,
    workflows: &Path,
    source: Option<(PluginManifestV2, CompatibilityContracts)>,
) -> Result<PluginManifestV2, String> {
    semver::Version::parse(version).map_err(err)?;
    let package = if let Some((mut source, claims)) = source {
        source.version = version.to_owned();
        if source != manifest(version, Some(&source)) || claims != contracts() {
            return Err("invalid automations source envelope".into());
        }
        source
    } else {
        manifest(version, None)
    };
    let mut raw = serde_json::to_value(&package).map_err(err)?;
    contracts().merge_into_manifest_value(&mut raw);
    let mut files = super::Files::new();
    files.insert(MANIFEST.into(), super::canonical(&raw)?);
    for (id, source) in COMPONENTS.into_iter().zip([orchestration, workflows]) {
        files.insert(path(id), super::read_archive(source)?);
    }
    codec::materialize(&files, stage)?;
    Ok(package)
}

/// Never recurse into an embedded archive. Bind the two component identities to
/// the same publisher as the parent before either can enter the registry.
pub(super) fn verify(package: &VerifiedPackage, trusted_keys: Option<&Path>) -> Result<(), String> {
    if package.manifest.id != ID {
        return Ok(());
    }
    if package.manifest != manifest(&package.manifest.version, Some(&package.manifest))
        || package.contracts != contracts()
        || package.files.keys().any(|name| {
            !matches!(name.as_str(), MANIFEST | CHECKSUMS | SIGNATURE)
                && !COMPONENTS.iter().any(|id| path(id) == *name)
        })
    {
        return Err("invalid automations release envelope".into());
    }
    let mut publisher = package.signer_key_id.clone();
    let mut size = package.files.values().map(|b| b.len() as u64).sum::<u64>();
    let mut count = package.files.len();
    for id in COMPONENTS {
        let bytes = package
            .files
            .get(&path(id))
            .ok_or("missing automation component")?;
        let child = verify_envelope(codec::decode(bytes)?, trusted_keys)?;
        crate::manifest::check_package_transport(&child.manifest)?;
        let signer = child.signer_key_id.ok_or("unsigned automation component")?;
        if publisher.get_or_insert_with(|| signer.clone()) != &signer
            || (package.trusted && !child.trusted)
        {
            return Err("automation component publisher mismatch".into());
        }
        let service =
            agistack_runtime::scoped_api::service::service_name(&child.manifest).map_err(err)?;
        if child.manifest.id != id
            || child.manifest.multi_instance
            || child.manifest.ui.native_companion.is_some()
            || !child.manifest.runtime.parallel
            || child.manifest.runtime.kind != PluginRuntimeKind::WasmModule
            || service.is_some_and(|s| Some(s) != id.strip_prefix("agistack."))
        {
            return Err(format!("unexpected automation component for {id}"));
        }
        count += child.files.len();
        size += child.files.values().map(|b| b.len() as u64).sum::<u64>();
        if count > MAX_ARCHIVE_FILES || size > MAX_ARCHIVE_TOTAL_BYTES {
            return Err("automation components exceed archive budget".into());
        }
    }
    Ok(())
}

// Use the same canonical, ordered files as diagnostics::compute_dir_sha256.
// Verification and extraction must refer to exactly the same signed bytes.
fn digest(files: &super::Files) -> String {
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    for (path, bytes) in files {
        hash.update(path.as_bytes());
        hash.update(b"\0");
        hash.update(bytes);
        hash.update(b"\0");
    }
    super::digest_hex(hash.finish())
}

pub(crate) fn open(
    source: &Path,
    profile: &Path,
    expected: &str,
    signer: &str,
) -> Result<VerifiedPackage, String> {
    let package = super::verified_directory(source, profile)?;
    if package.manifest.id != ID
        || !package.trusted
        || package.signer_key_id.as_deref() != Some(signer)
        || digest(&package.files) != expected
    {
        return Err("automation release changed after inspection".into());
    }
    Ok(package)
}

pub(crate) fn extract(
    package: &VerifiedPackage,
    destination: &Path,
    id: &str,
) -> Result<String, String> {
    let files = component_files(package, id)?;
    codec::materialize(&files, destination)?;
    Ok(digest(&files))
}

pub(crate) fn component_digest(package: &VerifiedPackage, id: &str) -> Result<String, String> {
    component_files(package, id).map(|files| digest(&files))
}

fn component_files(package: &VerifiedPackage, id: &str) -> Result<super::Files, String> {
    codec::decode(
        package
            .files
            .get(&path(id))
            .ok_or("missing automation component")?,
    )
}

/// Consume the nested bytes only after verify() has checked both member identities
/// and their signatures against this authenticated envelope.
pub(crate) fn take_components(
    package: &mut VerifiedPackage,
) -> Result<Vec<(String, Vec<u8>)>, String> {
    if package.manifest.id != ID {
        return Ok(Vec::new());
    }
    COMPONENTS
        .into_iter()
        .map(|id| {
            let bytes = package
                .files
                .remove(&path(id))
                .ok_or("missing automation component")?;
            Ok((id.to_owned(), bytes))
        })
        .collect()
}
