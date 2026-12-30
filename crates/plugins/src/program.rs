//! Signed, target-specific stdio and native companion programs. Only the CLI looks for
//! build outputs. Installation never resolves a signed entry via PATH or settings.
use agistack_runtime::{
    is_valid_companion_program_name, is_valid_program_target, PluginManifestV2,
    PluginNativeCompanionSpec, PluginRuntimeKind, ProgramVariantSpec, NATIVE_COMPANION_MAX_BYTES,
};
use ring::digest;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

// Preserve the existing archive limits, including for unstripped debug binaries.
const CHUNK: usize = 12 * 1024 * 1024;
const LIMIT: u64 = 48 * 1024 * 1024;
pub const COMPANION_LIMIT: u64 = NATIVE_COMPANION_MAX_BYTES;

#[derive(Debug)]
pub struct Program {
    pub path: PathBuf,
    pub sha256: String,
    _root: tempfile::TempDir,
}

struct StagePolicy<'a> {
    dev_sibling_suffix: &'a str,
    limit: u64,
    label: &'a str,
}

struct StagedVariant {
    size: u64,
    sha256: String,
    chunks: u32,
}

struct ResolveSpec<'a> {
    name: &'a str,
    platform: &'a str,
    size: usize,
    sha256: &'a str,
    declared_chunks: Option<u32>,
    limit: u64,
    prefix: &'a str,
    label: &'a str,
}

fn err(label: &str, e: impl std::fmt::Display) -> String {
    format!("{label} program: {e}")
}

fn target() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

fn valid_target(key: &str) -> bool {
    is_valid_program_target(key)
}

fn filename(name: &str, platform: &str) -> String {
    if platform.starts_with("windows-") {
        format!("{name}.exe")
    } else {
        name.into()
    }
}

fn part_path(name: &str, platform: &str, index: usize) -> String {
    format!("backend/programs/{platform}/{name}/{index}.part")
}

fn checked_program_name<'a>(name: &'a str, label: &str) -> Result<&'a str, String> {
    if !is_valid_companion_program_name(name) {
        return Err(format!("invalid signed {label} program declaration"));
    }
    Ok(name)
}

fn checked_name(raw: &Value) -> Result<&str, String> {
    let name = raw["program"]
        .as_str()
        .ok_or("missing signed MCP program")?;
    if !is_valid_companion_program_name(name)
        || raw["sidecar_bin"] != name
        || raw["transport"] != "stdio"
        || ["command", "program_sha256", "url"]
            .iter()
            .any(|key| raw.get(key).is_some())
    {
        return Err("invalid signed MCP program declaration".into());
    }
    Ok(name)
}

pub(crate) fn check_transport(m: &PluginManifestV2) -> Result<(), String> {
    let signed = m.runtime.parallel && m.runtime.kind == PluginRuntimeKind::Mcp;
    if signed && m.runtime.mcp_servers.is_empty() {
        return Err("missing signed MCP program".into());
    }
    let mut programs = BTreeSet::new();
    for raw in &m.runtime.mcp_servers {
        if !signed {
            if raw.get("program").is_some()
                || raw.get("program_variants").is_some()
                || raw.get("program_sha256").is_some()
            {
                return Err("signed program requires parallel MCP".into());
            }
            continue;
        }
        if !programs.insert(checked_name(raw)?) {
            return Err("duplicate MCP program".into());
        }
    }
    if let Some(companion) = &m.ui.native_companion {
        let name = checked_program_name(&companion.program, "native companion")?;
        if !m.supports_portable_runtime()
            || !m.runtime.parallel
            || m.compatibility.platforms.as_slice() != ["desktop"]
            || !m
                .permissions
                .required
                .iter()
                .any(|p| p == "desktop:surface")
        {
            return Err(
                "ui.native_companion requires Schema 2.1+, platforms=[\"desktop\"], parallel=true, and desktop:surface"
                    .into(),
            );
        }
        if !programs.insert(name) {
            return Err(
                "duplicate program name between mcp_servers and ui.native_companion".into(),
            );
        }
    }
    Ok(())
}

fn stage_named_program(
    source: &Path,
    stage: &Path,
    name: &str,
    policy: &StagePolicy<'_>,
) -> Result<BTreeMap<String, StagedVariant>, String> {
    let supplied = source.join("programs");
    let mut candidates = BTreeMap::new();
    if supplied.try_exists().map_err(|e| err(policy.label, e))? {
        if !supplied
            .symlink_metadata()
            .map_err(|e| err(policy.label, e))?
            .is_dir()
        {
            return Err("invalid programs directory".into());
        }
        for dir in fs::read_dir(&supplied).map_err(|e| err(policy.label, e))? {
            let dir = dir.map_err(|e| err(policy.label, e))?;
            let key = dir
                .file_name()
                .into_string()
                .map_err(|_| "invalid program target")?;
            if !valid_target(&key) || !dir.file_type().map_err(|e| err(policy.label, e))?.is_dir() {
                return Err(format!("invalid {} program target", policy.label));
            }
            let binary = dir.path().join(filename(name, &key));
            if binary.try_exists().map_err(|e| err(policy.label, e))? {
                candidates.insert(key, binary);
            }
        }
    } else if name.starts_with("agistack-") && name.ends_with(policy.dev_sibling_suffix) {
        let bin = std::env::current_exe()
            .map_err(|e| err(policy.label, e))?
            .with_file_name(filename(name, &target()));
        candidates.insert(target(), bin);
    }
    if candidates.is_empty() {
        return Err(format!("missing build output for {name}"));
    }
    let mut rows = BTreeMap::new();
    let mut remaining = crate::archive::MAX_ARCHIVE_TOTAL_BYTES;
    for (platform, path) in candidates {
        let limit = policy.limit.min(remaining);
        let bytes = crate::agipkg::read_file(&path, limit).map_err(|reason| {
            if path
                .symlink_metadata()
                .is_ok_and(|s| s.is_file() && s.len() > limit)
            {
                return format!(
                    "{name} for {platform} exceeds {limit} bytes; strip debug symbols before packing"
                );
            }
            format!(
                "build {name} for {platform} before packing, or supply programs/<os>-<arch>/{name}: {reason}"
            )
        })?;
        if bytes.is_empty() {
            return Err("empty program".into());
        }
        remaining -= bytes.len() as u64;
        for (i, chunk) in bytes.chunks(CHUNK).enumerate() {
            let part = stage.join(part_path(name, &platform, i));
            fs::create_dir_all(part.parent().ok_or("missing staging directory")?)
                .map_err(|e| err(policy.label, e))?;
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(part)
                .map_err(|e| err(policy.label, e))?
                .write_all(chunk)
                .map_err(|e| err(policy.label, e))?;
        }
        let chunks = u32::try_from(bytes.len().div_ceil(CHUNK))
            .map_err(|_| "program chunk count overflow")?;
        rows.insert(
            platform,
            StagedVariant {
                size: bytes.len() as u64,
                sha256: crate::agipkg::sha256(&bytes),
                chunks,
            },
        );
    }
    Ok(rows)
}

/// A publisher may supply multiple targets under programs/<os>-<arch>/. For
/// first party builds the matching sibling of the CLI is the local variant.
/// The lookup is limited to conventional MCP siblings and never searches PATH.
pub fn stage_program(source: &Path, stage: &Path, raw: &mut Value) -> Result<(), String> {
    let name = checked_name(raw)?;
    if raw.get("program_variants").is_some() {
        return Err("program_variants is generated".into());
    }
    let staged = stage_named_program(
        source,
        stage,
        name,
        &StagePolicy {
            dev_sibling_suffix: "-mcp",
            limit: LIMIT,
            label: "MCP",
        },
    )?;
    let rows: BTreeMap<String, Value> = staged
        .into_iter()
        .map(|(platform, variant)| {
            (
                platform,
                json!({ "bytes": variant.size, "sha256": variant.sha256 }),
            )
        })
        .collect();
    raw["program_variants"] = json!(rows);
    Ok(())
}

/// Stage signed multi-platform binaries for `[ui.native_companion]`, enforcing the
/// 9 MiB per-platform cap and preserving the 64 MiB archive budget.
pub fn stage_native_companion(
    source: &Path,
    stage: &Path,
    companion: &mut PluginNativeCompanionSpec,
) -> Result<(), String> {
    stage_companion(source, stage, companion, "-ui")
}

/// Stage a service-only executable using the same size and digest checks as UI companions.
pub fn stage_desktop_helper(
    source: &Path,
    stage: &Path,
    helper: &mut PluginNativeCompanionSpec,
) -> Result<(), String> {
    stage_companion(source, stage, helper, "-helper")
}

fn stage_companion(
    source: &Path,
    stage: &Path,
    companion: &mut PluginNativeCompanionSpec,
    dev_sibling_suffix: &'static str,
) -> Result<(), String> {
    let name = checked_program_name(&companion.program, "native companion")?.to_owned();
    if !companion.program_variants.is_empty() {
        return Err("program_variants is generated".into());
    }
    let staged = stage_named_program(
        source,
        stage,
        &name,
        &StagePolicy {
            dev_sibling_suffix,
            limit: COMPANION_LIMIT,
            label: "native companion",
        },
    )?;
    companion.program_variants = staged
        .into_iter()
        .map(|(platform, variant)| {
            (
                platform,
                ProgramVariantSpec {
                    sha256: variant.sha256,
                    size: variant.size,
                    chunks: variant.chunks,
                },
            )
        })
        .collect();
    Ok(())
}

fn checked_mcp_row(row: &Value) -> Result<(usize, &str, Option<u32>), String> {
    let size = row["bytes"]
        .as_u64()
        .filter(|n| (1..=LIMIT).contains(n))
        .ok_or("invalid MCP program size")?;
    let sha256 = row["sha256"]
        .as_str()
        .filter(|d| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("invalid MCP program digest")?;
    Ok((size as usize, sha256, None))
}

fn checked_companion_variant(
    variant: &ProgramVariantSpec,
) -> Result<(usize, &str, Option<u32>), String> {
    if !(1..=COMPANION_LIMIT).contains(&variant.size) {
        return Err("invalid native companion program size".into());
    }
    if variant.sha256.len() != 64
        || !variant
            .sha256
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err("invalid native companion program digest".into());
    }
    Ok((variant.size as usize, &variant.sha256, Some(variant.chunks)))
}

fn validate_named_program<'a, I>(
    name: &str,
    variants: I,
    per_platform_limit: u64,
    label: &str,
    files: &BTreeMap<String, Vec<u8>>,
    total_bytes: &mut u64,
) -> Result<(), String>
where
    I: IntoIterator<Item = (&'a str, Result<(usize, &'a str, Option<u32>), String>)>,
{
    let mut count = 0usize;
    for (platform, parsed) in variants {
        count += 1;
        if !valid_target(platform) {
            return Err(format!("invalid {label} program target"));
        }
        let (size, sha256, declared_chunks) = parsed?;
        if !(1..=per_platform_limit).contains(&(size as u64)) {
            return Err(format!("invalid {label} program size"));
        }
        let num_chunks = size.div_ceil(CHUNK);
        if declared_chunks.is_some_and(|chunks| chunks as usize != num_chunks) {
            return Err(format!("invalid {label} program chunk count"));
        }
        *total_bytes = total_bytes.saturating_add(size as u64);
        if *total_bytes > crate::archive::MAX_ARCHIVE_TOTAL_BYTES {
            return Err(format!("{label} programs exceed archive size limit"));
        }
        let mut hash = digest::Context::new(&digest::SHA256);
        for i in 0..num_chunks {
            let part = part_path(name, platform, i);
            let bytes = files.get(&part).ok_or("missing program fragment")?;
            hash.update(bytes);
            if bytes.len() != CHUNK.min(size - i * CHUNK) {
                return Err("missing or invalid program fragment".into());
            }
        }
        if sha256 != crate::agipkg::digest_hex(hash.finish()) {
            return Err(format!("signed {label} program digest mismatch"));
        }
    }
    if count == 0 {
        return Err(format!("missing signed {label} program variants"));
    }
    Ok(())
}

pub(crate) fn validate(
    m: &PluginManifestV2,
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<(), String> {
    check_transport(m)?;
    let mut total_bytes = 0u64;
    if m.runtime.kind == PluginRuntimeKind::Mcp && m.runtime.parallel {
        for raw in &m.runtime.mcp_servers {
            let name = checked_name(raw)?;
            let variants = raw["program_variants"]
                .as_object()
                .filter(|v| !v.is_empty())
                .ok_or("missing signed MCP program variants")?;
            validate_named_program(
                name,
                variants
                    .iter()
                    .map(|(platform, row)| (platform.as_str(), checked_mcp_row(row))),
                LIMIT,
                "MCP",
                files,
                &mut total_bytes,
            )?;
        }
    }
    for companion in
        m.ui.native_companion
            .iter()
            .chain(m.runtime.desktop_helper.iter())
    {
        let name = checked_program_name(&companion.program, "native companion")?;
        validate_named_program(
            name,
            companion
                .program_variants
                .iter()
                .map(|(platform, variant)| (platform.as_str(), checked_companion_variant(variant))),
            COMPANION_LIMIT,
            "native companion",
            files,
            &mut total_bytes,
        )?;
    }
    Ok(())
}

fn resolve_named_program(root: &Path, spec: &ResolveSpec<'_>) -> Result<Program, String> {
    if !valid_target(spec.platform) {
        return Err(format!("invalid {} program target", spec.label));
    }
    if !(1..=spec.limit).contains(&(spec.size as u64)) {
        return Err(format!("invalid {} program size", spec.label));
    }
    let num_chunks = spec.size.div_ceil(CHUNK);
    if spec
        .declared_chunks
        .is_some_and(|chunks| chunks as usize != num_chunks)
    {
        return Err(format!("invalid {} program chunk count", spec.label));
    }
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let private = builder
        .prefix(spec.prefix)
        .tempdir()
        .map_err(|e| err(spec.label, e))?;
    let path = private.path().join(filename(spec.name, spec.platform));
    let mut output = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)
        .map_err(|e| err(spec.label, e))?;
    let mut hash = digest::Context::new(&digest::SHA256);
    let base = root.canonicalize().map_err(|e| err(spec.label, e))?;
    for i in 0..num_chunks {
        let part = base.join(part_path(spec.name, spec.platform, i));
        if part.canonicalize().map_err(|e| err(spec.label, e))? != part {
            return Err(format!("unsafe {} program path", spec.label));
        }
        let len = CHUNK.min(spec.size - i * CHUNK);
        let chunk = crate::agipkg::read_file(&part, len as u64)?;
        if chunk.len() != len {
            return Err(format!("truncated {} program", spec.label));
        }
        hash.update(&chunk);
        output.write_all(&chunk).map_err(|e| err(spec.label, e))?;
    }
    let sha256 = crate::agipkg::digest_hex(hash.finish());
    if spec.sha256 != sha256 {
        return Err(format!("signed {} program digest mismatch", spec.label));
    }
    drop(output);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o500))
            .map_err(|e| err(spec.label, e))?;
    }
    Ok(Program {
        path,
        sha256,
        _root: private,
    })
}

/// Read exactly the signed fragments into a private, instance-owned file.
/// No writable executable exists and no installed file is made executable.
pub(crate) fn resolve(root: &Path, raw: &Value) -> Result<Option<Program>, String> {
    if raw.get("program").is_none() {
        return Ok(None);
    }
    let name = checked_name(raw)?;
    let platform = target();
    let row = raw["program_variants"]
        .get(&platform)
        .ok_or("MCP program unavailable on this target")?;
    let (size, sha256, declared_chunks) = checked_mcp_row(row)?;
    resolve_named_program(
        root,
        &ResolveSpec {
            name,
            platform: &platform,
            size,
            sha256,
            declared_chunks,
            limit: LIMIT,
            prefix: "agistack-stdio-",
            label: "MCP",
        },
    )
    .map(Some)
}

/// Materialize and verify the signed native companion binary for the current OS/arch
/// into an instance-owned `0o700` directory with `0o500` executable permissions.
pub fn resolve_native_companion(
    root: &Path,
    companion: &PluginNativeCompanionSpec,
) -> Result<Option<Program>, String> {
    let name = checked_program_name(&companion.program, "native companion")?;
    let platform = target();
    let variant = companion
        .program_variants
        .get(&platform)
        .ok_or("native companion program unavailable on this target")?;
    let (size, sha256, declared_chunks) = checked_companion_variant(variant)?;
    resolve_named_program(
        root,
        &ResolveSpec {
            name,
            platform: &platform,
            size,
            sha256,
            declared_chunks,
            limit: COMPANION_LIMIT,
            prefix: "agistack-companion-",
            label: "native companion",
        },
    )
    .map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn raw() -> Value {
        json!({"name":"example","transport":"stdio","program":"agistack-example-mcp","sidecar_bin":"agistack-example-mcp"})
    }

    #[test]
    fn oversized_program_reports_the_size_limit_before_staging() {
        let stage = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        let folder = source.path().join("programs").join(target());
        fs::create_dir_all(&folder).unwrap();
        fs::File::create(folder.join(filename("agistack-example-mcp", &target())))
            .unwrap()
            .set_len(LIMIT + 1)
            .unwrap();
        let error = stage_program(source.path(), stage.path(), &mut raw()).unwrap_err();
        assert!(error.contains(&format!("exceeds {LIMIT} bytes")), "{error}");
        assert_eq!(fs::read_dir(stage.path()).unwrap().count(), 0);
    }

    #[test]
    fn verified_program_is_owned_by_its_instance_and_rejects_changed_bytes() {
        let stage = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        let file = source
            .path()
            .join("programs")
            .join(target())
            .join(filename("agistack-example-mcp", &target()));
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"example program").unwrap();
        let mut server = raw();
        stage_program(source.path(), stage.path(), &mut server).unwrap();
        let first = resolve(stage.path(), &server).unwrap().unwrap();
        let second = resolve(stage.path(), &server).unwrap().unwrap();
        assert_eq!(first.sha256, second.sha256);
        assert_ne!(first.path, second.path);
        assert_eq!(fs::read(&first.path).unwrap(), b"example program");
        let path = first.path.clone();
        drop(first);
        assert!(!path.exists());
        assert!(second.path.exists());
        let part = part_path("agistack-example-mcp", &target(), 0);
        let mut manifest =
            PluginManifestV2::new("example.mcp", "Example", "1.0.0", PluginRuntimeKind::Mcp);
        manifest.runtime.parallel = true;
        manifest.runtime.mcp_servers = vec![server.clone()];
        let mut files = BTreeMap::from([(part.clone(), b"example program".to_vec())]);
        validate(&manifest, &files).unwrap();
        files.insert(part.clone(), b"changed program".to_vec());
        assert!(validate(&manifest, &files).is_err());
        fs::write(stage.path().join(part), b"changed program").unwrap();
        assert!(resolve(stage.path(), &server).is_err());
        server["program_variants"] = json!({});
        assert!(resolve(stage.path(), &server).is_err());
    }

    #[test]
    fn parallel_stdio_requires_signed_variants_and_forbids_program_override() {
        let mut m =
            PluginManifestV2::new("example.mcp", "Example", "1.0.0", PluginRuntimeKind::Mcp);
        m.runtime.parallel = true;
        m.runtime.mcp_servers = vec![raw()];
        assert!(crate::manifest::check_package_transport(&m).is_ok());
        assert!(validate(&m, &BTreeMap::new()).is_err());
        for key in ["command", "url"] {
            let mut bad = m.clone();
            bad.runtime.mcp_servers[0][key] = json!("/override");
            assert!(crate::manifest::check_package_transport(&bad).is_err());
        }
        m.runtime.mcp_servers[0]["program"] = json!("../untrusted");
        assert!(crate::manifest::check_package_transport(&m).is_err());
    }

    #[test]
    fn desktop_helper_is_signed_verified_and_pinned_until_its_owner_exits() {
        let stage = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        let folder = source.path().join("programs").join(target());
        let name = "agistack-cua-helper";
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join(filename(name, &target())), b"helper one").unwrap();
        let mut m = PluginManifestV2::new(
            "example.service",
            "Service",
            "1.0.0",
            PluginRuntimeKind::WasmModule,
        );
        m.schema_version = agistack_runtime::PLUGIN_SCHEMA_VERSION_V2_1.into();
        m.runtime.parallel = true;
        m.runtime.entry = Some("backend/plugin.wasm".into());
        m.permissions.required = vec!["event:request:host.service.example".into()];
        let helper = m.runtime.desktop_helper.insert(PluginNativeCompanionSpec {
            program: name.into(),
            program_variants: BTreeMap::new(),
        });
        stage_desktop_helper(source.path(), stage.path(), helper).unwrap();
        assert!(stage_desktop_helper(source.path(), stage.path(), helper).is_err());
        let part = part_path(name, &target(), 0);
        let files = BTreeMap::from([(part.clone(), b"helper one".to_vec())]);
        assert!(validate(&m, &BTreeMap::new()).is_err());
        validate(&m, &files).unwrap();
        let helper = m.runtime.desktop_helper.as_ref().unwrap();
        let resolved = resolve_native_companion(stage.path(), helper)
            .unwrap()
            .unwrap();
        let path = resolved.path.clone();
        fs::write(stage.path().join(part), b"helper two").unwrap();
        assert!(resolve_native_companion(stage.path(), helper).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"helper one");
        drop(resolved);
        assert!(!path.exists());
    }

    #[test]
    fn native_companion_stage_validate_resolve_and_reject_over_9mib() {
        let stage = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        let platform = target();
        let file = source
            .path()
            .join("programs")
            .join(&platform)
            .join(filename("agistack-opensky-ui", &platform));
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"synthetic companion binary").unwrap();

        let mut companion = agistack_runtime::PluginNativeCompanionSpec {
            program: "agistack-opensky-ui".into(),
            program_variants: BTreeMap::new(),
        };
        stage_native_companion(source.path(), stage.path(), &mut companion).unwrap();
        let variant = companion.program_variants.get(&platform).unwrap();
        assert_eq!(variant.size, b"synthetic companion binary".len() as u64);
        assert_eq!(variant.chunks, 1);
        assert_eq!(
            variant.sha256,
            crate::agipkg::sha256(b"synthetic companion binary")
        );

        let resolved = resolve_native_companion(stage.path(), &companion)
            .unwrap()
            .unwrap();
        assert_eq!(resolved.sha256, variant.sha256);
        assert_eq!(
            fs::read(&resolved.path).unwrap(),
            b"synthetic companion binary"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&resolved.path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o500);
        }

        let part = part_path("agistack-opensky-ui", &platform, 0);
        let mut manifest = PluginManifestV2::new(
            "example.desktop",
            "Example Desktop",
            "1.0.0",
            PluginRuntimeKind::WasmModule,
        );
        manifest.schema_version = agistack_runtime::PLUGIN_SCHEMA_VERSION_V2_1.into();
        manifest.compatibility.platforms = vec!["desktop".into()];
        manifest.runtime.parallel = true;
        manifest.runtime.entry = Some("backend/plugin.wasm".into());
        manifest.permissions.required = vec!["desktop:surface".into()];
        manifest.ui.native_companion = Some(companion.clone());
        let mut files = BTreeMap::from([(part.clone(), b"synthetic companion binary".to_vec())]);
        validate(&manifest, &files).unwrap();
        files.insert(part.clone(), b"tampered companion binary".to_vec());
        assert!(validate(&manifest, &files).is_err());

        // Over 9 MiB companion binary must fail with the 9 MiB companion size limit before staging.
        let oversize_stage = tempfile::tempdir().unwrap();
        let oversize_source = tempfile::tempdir().unwrap();
        let oversize_file = oversize_source
            .path()
            .join("programs")
            .join(&platform)
            .join(filename("agistack-opensky-ui", &platform));
        fs::create_dir_all(oversize_file.parent().unwrap()).unwrap();
        fs::File::create(&oversize_file)
            .unwrap()
            .set_len(COMPANION_LIMIT + 1)
            .unwrap();
        let mut fresh = agistack_runtime::PluginNativeCompanionSpec {
            program: "agistack-opensky-ui".into(),
            program_variants: BTreeMap::new(),
        };
        let err = stage_native_companion(oversize_source.path(), oversize_stage.path(), &mut fresh)
            .unwrap_err();
        assert!(
            err.contains(&format!("exceeds {COMPANION_LIMIT} bytes")),
            "{err}"
        );
        assert_eq!(fs::read_dir(oversize_stage.path()).unwrap().count(), 0);
    }
}
