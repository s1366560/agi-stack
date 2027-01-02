//! Offline developer commands. Dispatch before loading a profile or opening storage.
mod project;

use agistack_plugins::agipkg;
use agistack_runtime::{PluginManifestV2, PluginRuntimeKind};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

const HELP: &str = "Usage: agistack-plugin <command>
Usage: agistack-host plugin <command>
  init <dir> --template rust-wasm-v3|rust-wasm|rust-process|ts-fullstack|ui-only|mcp-bundle|declarative
  check <dir> [--strict]
  migrate <data-dir> (host CLI only) --profile cloud|desktop|headless|acp [--rollback]
  preview <index.json|package.json> [--base-url <https://...>]
  dev <dir> (host CLI only) [--host http://127.0.0.1:8000] [--once] [--accept-risk]
  pack <dir> [--locked] [--prebuilt] [--out-dir ./dist] [--overwrite]
  bundle-automations --orchestration <signed.agipkg> --workflows <signed.agipkg> --version <version> [--source <plugin-dir>] [--out-dir ./dist]
  bundle <signed-dir> --out-dir <new-dir> --key <publisher.key>
  keygen --out <publisher.key>
  sign <package.agipkg> --key <publisher.key>
  payload-digest <package.agipkg> [--trusted-keys <keys.json>]
  verify <package.agipkg|distribution.agibundle> [--trusted-keys <keys.json>] [--same-payload-as <file>]
  publish <dir-or-agipkg> --key <publisher.key> --target <oci://...|dir://...> [--base-url <https://...>] [--index-out <index.json> --v3-output <v3/index.json> --policy <market-policy.json>] [--locked] [--title <title>] [--sign-index] [--include-prerelease] [--prebuilt] [--dry-run] [--overwrite]
    --dry-run checks the package locally without publishing or updating the index
    --overwrite replaces a different package in a dir:// target
  index-gen --input <sources.yaml> --output <index.json> [--v2-output <v2/index.json>] [--v3-output <v3/index.json>] [--policy <market-policy.json>] [--compat-policy <host-compatibility.json>] [--title <title>] [--sign-key <publisher.key>] [--include-prerelease]
  index-verify <index.json> [--trusted-keys <keys.json>]";

struct Args {
    positional: Option<PathBuf>,
    opts: BTreeMap<String, String>,
    flags: BTreeSet<String>,
}

impl Args {
    fn parse(input: &[String], command: &str) -> Result<Self, String> {
        let (path, options, flags): (bool, &[&str], &[&str]) = match command {
            "init" => (true, &["--template"], &[]),
            "dev" => (true, &["--host"], &["--once", "--accept-risk"]),
            "preview" => (true, &["--base-url"], &[]),
            "check" => (true, &[], &["--strict"]),
            "migrate" => (true, &["--profile"], &["--rollback"]),
            "pack" => (
                true,
                &["--out-dir"],
                &["--prebuilt", "--overwrite", "--locked"],
            ),
            "bundle-automations" => (
                false,
                &[
                    "--orchestration",
                    "--workflows",
                    "--version",
                    "--out-dir",
                    "--source",
                ],
                &[],
            ),
            "bundle" => (true, &["--out-dir", "--key"], &[]),
            "keygen" => (false, &["--out"], &[]),
            "sign" => (true, &["--key"], &[]),
            "payload-digest" => (true, &["--trusted-keys"], &[]),
            "verify" => (true, &["--trusted-keys", "--same-payload-as"], &[]),
            "publish" => (
                true,
                &[
                    "--key",
                    "--target",
                    "--base-url",
                    "--index-out",
                    "--title",
                    "--v3-output",
                    "--policy",
                ],
                &[
                    "--sign-index",
                    "--include-prerelease",
                    "--prebuilt",
                    "--dry-run",
                    "--locked",
                    "--overwrite",
                ],
            ),
            "index-gen" => (
                false,
                &[
                    "--input",
                    "--output",
                    "--v2-output",
                    "--v3-output",
                    "--policy",
                    "--compat-policy",
                    "--title",
                    "--sign-key",
                ],
                &["--include-prerelease"],
            ),
            "index-verify" => (true, &["--trusted-keys"], &[]),
            _ => return Err(HELP.into()),
        };
        let mut result = Self {
            positional: None,
            opts: BTreeMap::new(),
            flags: BTreeSet::new(),
        };
        let mut iter = input.iter();
        while let Some(arg) = iter.next() {
            if flags.contains(&arg.as_str()) {
                if !result.flags.insert(arg.clone()) {
                    return Err(format!("duplicate {arg}"));
                }
            } else if options.contains(&arg.as_str()) {
                let value = iter
                    .next()
                    .filter(|v| !v.trim().is_empty() && !v.starts_with("--"))
                    .ok_or_else(|| format!("missing value for {arg}"))?;
                if result.opts.insert(arg.clone(), value.clone()).is_some() {
                    return Err(format!("duplicate {arg}"));
                }
            } else if path
                && result.positional.is_none()
                && !arg.starts_with('-')
                && !arg.trim().is_empty()
            {
                result.positional = Some(PathBuf::from(arg));
            } else {
                return Err(format!("unexpected argument to plugin {command}\n{HELP}"));
            }
        }
        if path && result.positional.is_none() {
            return Err(format!("missing path for plugin {command}"));
        }
        Ok(result)
    }

    fn require(&self, name: &str) -> Result<&str, String> {
        self.opts
            .get(name)
            .map(String::as_str)
            .ok_or_else(|| format!("missing {name}"))
    }
    fn path(&self) -> &Path {
        self.positional
            .as_deref()
            .expect("positional argument validated")
    }
}

pub async fn run(args: &[String]) -> Result<(), String> {
    run_with_migration(args, |_, _, _| {
        Err("use agistack-host plugin migrate to update a local profile".into())
    })
    .await
}

/// The host owns the single-writer profile lock. Keep all local profile
/// operations behind that lock while sharing argument validation.
pub async fn run_with_migration(
    args: &[String],
    migrate: impl FnOnce(&Path, &str, bool) -> Result<(), String>,
) -> Result<(), String> {
    let Some((command, tail)) = args.split_first() else {
        return Err(HELP.into());
    };
    if matches!(command.as_str(), "--help" | "help" | "-h")
        || matches!(tail, [flag] if matches!(flag.as_str(), "--help" | "-h"))
    {
        println!("{HELP}");
        return Ok(());
    }
    if matches!(command.as_str(), "--version" | "-V") && tail.is_empty() {
        println!(
            "agistack-plugin {} (host_api {})",
            env!("CARGO_PKG_VERSION"),
            agistack_plugins::AGISTACK_PLUGIN_API_VERSION
        );
        return Ok(());
    }
    let args = Args::parse(tail, command).map_err(|e| usage_error(command, e))?;
    let required: &[&str] = match command.as_str() {
        "init" => &["--template"],
        "keygen" => &["--out"],
        "sign" => &["--key"],
        "publish" => &["--key", "--target"],
        "index-gen" => &["--input", "--output"],
        _ => &[],
    };
    for option in required {
        args.require(option).map_err(|e| usage_error(command, e))?;
    }
    match command.as_str() {
        "migrate" => migrate(
            args.path(),
            args.require("--profile")?,
            args.flags.contains("--rollback"),
        )?,
        "init" => {
            project::init(args.path(), args.require("--template")?)?;
            println!("Created {}", args.path().display());
        }
        "preview" => {
            use std::io::Read;
            let mut bytes = Vec::new();
            fs::File::open(args.path())
                .map_err(|e| e.to_string())?
                .take(8 * 1024 * 1024 + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| e.to_string())?;
            if bytes.len() > 8 * 1024 * 1024 {
                return Err("metadata exceeds 8 MiB".into());
            }
            let value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            let base = args.opts.get("--base-url").map_or("", String::as_str);
            println!("{}", agistack_plugins::dsh_preview::preview(&value, base)?);
        }
        "check" | "pack" => {
            let stage = tempfile::tempdir().map_err(|e| e.to_string())?;
            let packing = command == "pack";
            let strict_flag = args.flags.contains("--strict");
            let manifest = if args.flags.contains("--prebuilt") {
                agipkg::stage_prebuilt(args.path(), stage.path())?
            } else {
                project::build_options(
                    args.path(),
                    stage.path(),
                    packing || strict_flag,
                    (!packing && strict_flag) || args.flags.contains("--locked"),
                    args.flags.contains("--locked"),
                )?
            };
            prepare_bytecode(stage.path(), &manifest)?;
            if packing {
                let out = Path::new(
                    args.opts
                        .get("--out-dir")
                        .map(String::as_str)
                        .unwrap_or("./dist"),
                );
                pack_to(
                    stage.path(),
                    out,
                    &manifest,
                    args.flags.contains("--overwrite"),
                )?;
            } else {
                println!("Checked {}@{}", manifest.id, manifest.version);
            }
        }
        #[cfg(not(any(feature = "dev", test)))]
        "dev" => return Err("use agistack-host plugin dev to deploy a local preview".into()),
        #[cfg(any(feature = "dev", test))]
        "dev" => {
            project::dev(
                args.path(),
                args.opts
                    .get("--host")
                    .map(String::as_str)
                    .unwrap_or("http://127.0.0.1:8000"),
                args.flags.contains("--once"),
                args.flags.contains("--accept-risk"),
            )
            .await?
        }
        "bundle-automations" => {
            let stage = tempfile::tempdir().map_err(|e| e.to_string())?;
            let manifest = agipkg::automations::stage_with_source(
                stage.path(),
                args.require("--version")?,
                Path::new(args.require("--orchestration")?),
                Path::new(args.require("--workflows")?),
                project::automation_source(args.opts.get("--source").map(Path::new))?,
            )?;
            let out = args.opts.get("--out-dir").map_or("./dist", String::as_str);
            pack_to(stage.path(), Path::new(out), &manifest, false)?;
        }
        "bundle" => {
            let out = Path::new(args.require("--out-dir")?);
            let count =
                agipkg::bundle::distribute(args.path(), out, Path::new(args.require("--key")?))?;
            println!(
                "Created {count} signed distribution archives in {}",
                out.display()
            );
        }
        "keygen" => {
            let id = agipkg::keygen(Path::new(args.require("--out")?))?;
            println!("Created publisher {id}");
        }
        "sign" => {
            let id = agipkg::sign(args.path(), Path::new(args.require("--key")?))?;
            println!("Signed {} with publisher {id}", args.path().display());
        }
        "payload-digest" => {
            let keys = args.opts.get("--trusted-keys").map(Path::new);
            println!("{}", payload_digest(args.path(), keys)?);
        }
        "verify" => {
            let trusted = args.opts.get("--trusted-keys").map(Path::new);
            let bytes = agipkg::read_archive(args.path())?;
            if args
                .path()
                .extension()
                .is_some_and(|ext| ext == "agibundle")
            {
                if args.opts.contains_key("--same-payload-as") {
                    return Err("compare the original .agipkg releases individually".into());
                }
                let bundle = agipkg::bundle::verify(&bytes, trusted)?;
                if trusted.is_some() && !bundle.trusted {
                    return Err("publisher is not trusted".into());
                }
                println!(
                    "Verified {} {} publisher={} modules={} sha256={:x}",
                    bundle.root,
                    if bundle.trusted {
                        "trusted"
                    } else {
                        "self-signed"
                    },
                    bundle.signer_key_id,
                    bundle.members.keys().cloned().collect::<Vec<_>>().join(","),
                    Sha256::digest(bytes)
                );
                return Ok(());
            }
            let verified = agipkg::verify(&bytes, trusted)?;
            let id = verified.signer_key_id.ok_or("package has no signature")?;
            if trusted.is_some() && !verified.trusted {
                return Err("publisher is not trusted".into());
            }
            if let Some(previous) = args.opts.get("--same-payload-as") {
                let prior = agipkg::verify(&agipkg::read_archive(Path::new(previous))?, trusted)?;
                if prior.signer_key_id.as_ref() != Some(&id)
                    || (trusted.is_some() && !prior.trusted)
                    || prior.files["CHECKSUMS.sha256"] != verified.files["CHECKSUMS.sha256"]
                {
                    return Err(
                        "published payload or signer differs; increment the package version".into(),
                    );
                }
            }
            let trust = if verified.trusted {
                "trusted"
            } else {
                "self-signed"
            };
            println!(
                "Verified {}@{} {trust} publisher={id} sha256={:x}",
                verified.manifest.id,
                verified.manifest.version,
                Sha256::digest(bytes)
            );
        }
        "publish" => {
            publish_package(&args).await?;
        }
        "index-gen" => {
            let input = Path::new(args.require("--input")?);
            let output = Path::new(args.require("--output")?);
            let options = agistack_plugins::IndexGenOptions {
                title: args
                    .opts
                    .get("--title")
                    .cloned()
                    .unwrap_or_else(|| "AGI Stack Market".into()),
                sign_key: args.opts.get("--sign-key").map(PathBuf::from),
                include_prerelease: args.flags.contains("--include-prerelease"),
                compatibility_policy: args.opts.get("--compat-policy").map(PathBuf::from),
                v2_output: args.opts.get("--v2-output").map(PathBuf::from),
            };
            let count = agistack_plugins::generate_market_catalogs(
                input,
                output,
                &options,
                args.opts.get("--v3-output").map(Path::new),
                args.opts.get("--policy").map(Path::new),
            )
            .await?;
            let signed_note = if options.sign_key.is_some() {
                " (signed)"
            } else {
                ""
            };
            println!(
                "Indexed {count} packages in {}{signed_note}",
                output.display()
            );
        }
        "index-verify" => {
            let trusted = args.opts.get("--trusted-keys").map(Path::new);
            let verified = agistack_plugins::verify_market_index(args.path(), trusted)?;
            if trusted.is_some() && !verified.trusted {
                return Err("index signature is missing or publisher is not trusted".into());
            }
            let sig_status = match (&verified.signer_key_id, verified.trusted) {
                (Some(id), true) => format!("trusted publisher={id}"),
                (Some(id), false) => format!("self-signed publisher={id}"),
                (None, _) => "unsigned".into(),
            };
            println!(
                "Verified index ({} packages) {sig_status}",
                verified.package_count
            );
        }
        _ => return Err(HELP.into()),
    }
    Ok(())
}

/// Compare verified file contents without tying equality to signing time.
fn payload_digest(path: &Path, keys: Option<&Path>) -> Result<serde_json::Value, String> {
    let bytes = agipkg::read_archive(path)?;
    let verified = agipkg::verify(&bytes, keys)?;
    if keys.is_some() && (!verified.trusted || verified.signer_key_id.is_none()) {
        return Err("publisher is not trusted".into());
    }
    let mut programs = BTreeMap::new();
    for raw in &verified.manifest.runtime.mcp_servers {
        if let (Some(name), Some(variants)) =
            (raw["program"].as_str(), raw["program_variants"].as_object())
        {
            let mut targets = variants.keys().collect::<Vec<_>>();
            targets.sort();
            programs.insert(name, targets);
        }
    }
    for descriptor in [
        verified.manifest.runtime.desktop_helper.as_ref(),
        verified.manifest.ui.native_companion.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        let targets = descriptor.program_variants.keys().collect::<Vec<_>>();
        if programs
            .insert(descriptor.program.as_str(), targets)
            .is_some()
        {
            return Err("ambiguous bundled program identity".into());
        }
    }
    Ok(serde_json::json!({
        "plugin_id": verified.manifest.id,
        "archive_sha256": format!("{:x}", Sha256::digest(&bytes)),
        "version": verified.manifest.version,
        "checksums_sha256": format!("{:x}", Sha256::digest(&verified.files["CHECKSUMS.sha256"])),
        "signer_key_id": verified.signer_key_id,
        "trusted": verified.trusted,
        "program_variants": programs,
        // Reconstruct the dependency graph of archives from catalogs that
        // predate signed per-version edges. Only report verified contents.
        "dependency_metadata": {
            "platforms": verified.manifest.compatibility.platforms,
            "dependencies": verified.manifest.dependencies,
            "provides": verified.manifest.provides,
            "events": { "handles": verified.manifest.events.handles },
            "delivery": verified.manifest.delivery,
        },
    }))
}

fn usage_error(command: &str, error: String) -> String {
    let example = match command {
        "publish" => "publish . --key publisher.key --target dir://dist --dry-run",
        "init" => "init acme.hello --template declarative",
        "keygen" => "keygen --out publisher.key",
        "sign" => "sign dist/acme.hello-0.1.0.agipkg --key publisher.key",
        "index-gen" => "index-gen --input sources.yaml --output index.json",
        "check" => "check . --strict",
        "pack" => "pack . --out-dir dist",
        _ => return error,
    };
    format!("{error}\nExample: agistack-host plugin {example}")
}

fn check_publish_options(args: &Args, target: &str) -> Result<(), String> {
    if let Some(path) = target.strip_prefix("dir://") {
        if path.trim().is_empty() || path.chars().any(char::is_control) {
            return Err("missing directory in --target".into());
        }
        if path.contains(['?', '#'])
            || path
                .split('/')
                .next()
                .is_some_and(|part| part.contains('@') && part.contains(':'))
        {
            return Err("Use a directory path without credentials, query or fragment.".into());
        }
        if let Some(index) = args.opts.get("--index-out") {
            let base = args.require("--base-url")?;
            agistack_plugins::validate_market_base_url(base).map_err(|_| {
                "Use a public HTTPS --base-url without credentials, query or fragment."
            })?;
            let index = Path::new(index);
            let key = Path::new(args.require("--key")?);
            if index.extension().is_some_and(|ext| ext == "agipkg")
                || index.is_dir()
                || index == key
                || index
                    .canonicalize()
                    .is_ok_and(|out| key.canonicalize().is_ok_and(|input| input == out))
            {
                return Err("Choose a separate index file with --index-out.".into());
            }
        } else if args.flags.contains("--sign-index") {
            return Err("--sign-index needs --index-out and --base-url".into());
        }
    } else if target.starts_with("oci://") {
        if args.opts.contains_key("--index-out")
            || args.flags.contains("--overwrite")
            || args.flags.contains("--sign-index")
        {
            return Err(
                "--index-out, --sign-index and --overwrite are only available for dir:// targets"
                    .into(),
            );
        }
    } else {
        return Err("unsupported publish target (expected oci://... or dir://...)".into());
    }
    Ok(())
}

async fn publish_package(args: &Args) -> Result<(), String> {
    let source = args.path();
    let key = Path::new(args.require("--key")?);
    let target = args.require("--target")?;
    let dry_run = args.flags.contains("--dry-run");
    check_publish_options(args, target).map_err(|e| usage_error("publish", e))?;

    let work = tempfile::tempdir().map_err(|e| e.to_string())?;
    let artifact_path = if source.is_dir() {
        let stage = tempfile::tempdir().map_err(|e| e.to_string())?;
        let manifest = if args.flags.contains("--prebuilt") {
            agipkg::stage_prebuilt(source, stage.path())?
        } else if args.flags.contains("--locked") {
            project::build_options(source, stage.path(), true, true, true)?
        } else {
            project::build(source, stage.path(), true)?
        };
        prepare_bytecode(stage.path(), &manifest)?;
        pack(stage.path(), work.path(), &manifest)?;
        work.path()
            .join(format!("{}-{}.agipkg", manifest.id, manifest.version))
    } else {
        let bytes = agipkg::read_archive(source)?;
        let verified = agipkg::verify(&bytes, None)?;
        let copy = work.path().join(format!(
            "{}-{}.agipkg",
            verified.manifest.id, verified.manifest.version
        ));
        fs::write(&copy, &bytes).map_err(|e| e.to_string())?;
        copy
    };

    let pre_bytes = agipkg::read_archive(&artifact_path)?;
    let pre_verified = agipkg::verify(&pre_bytes, None)?;
    if pre_verified.manifest.id == agipkg::automations::ID && args.opts.contains_key("--index-out")
    {
        return Err(
            "automations requires index-gen --v2-output. Publish without --index-out first".into(),
        );
    }
    let signer_id = if let Some(existing) = pre_verified.signer_key_id {
        existing
    } else {
        agipkg::sign(&artifact_path, key)?
    };
    let bytes = agipkg::read_archive(&artifact_path)?;
    let verified = agipkg::verify(&bytes, None)?;
    let filename = format!(
        "{}-{}.agipkg",
        verified.manifest.id, verified.manifest.version
    );
    let digest = format!("{:x}", Sha256::digest(&bytes));

    let overwrite = args.flags.contains("--overwrite");
    if target.starts_with("oci://") {
        agistack_plugins::validate_oci_publish_target(target, &verified.manifest.version)
            .map_err(|_| "Invalid OCI target. Use --target oci://registry.example/acme/plugin without credentials or query parameters.")?;
    } else if let Some(dir) = target.strip_prefix("dir://") {
        let path = Path::new(dir);
        if path.try_exists().map_err(|e| e.to_string())? && !path.is_dir() {
            return Err("Choose a directory for --target dir://...".into());
        }
        let dest = path.join(&filename);
        if !overwrite && dest.symlink_metadata().is_ok() && !same_package(&dest, &bytes) {
            return Err("Kept existing package. Choose another --target directory or review the existing package before using --overwrite.".into());
        }
    }

    if dry_run {
        eprintln!("Nothing was published. The target and index are unchanged. Review the digest before removing --dry-run.");
        println!(
            "Dry-run publish {}@{} -> {target} publisher={signer_id} sha256={digest}",
            verified.manifest.id, verified.manifest.version
        );
        return Ok(());
    }

    if target.starts_with("oci://") {
        let pushed = agistack_plugins::push_oci_package(target, &bytes).await?;
        println!(
            "Published {}@{} to {pushed} publisher={signer_id} sha256={digest}",
            verified.manifest.id, verified.manifest.version
        );
        return Ok(());
    }

    let Some(dir_target) = target.strip_prefix("dir://") else {
        return Err("unsupported publish target (expected oci://... or dir://...)".into());
    };
    if args.opts.contains_key("--index-out") {
        args.require("--base-url")?;
        if verified.manifest.delivery.is_some() || args.opts.contains_key("--v3-output") {
            args.require("--v3-output")?;
            if !args.flags.contains("--sign-index") {
                return Err("v3 distribution requires --sign-index".into());
            }
        }
    } else if args.opts.contains_key("--v3-output") || args.opts.contains_key("--policy") {
        return Err("--v3-output and --policy require --index-out".into());
    }
    let dest_dir = Path::new(dir_target);
    fs::create_dir_all(dest_dir).map_err(|e| e.to_string())?;
    let dest_file = dest_dir.join(&filename);
    let staging = tempfile::tempdir_in(dest_dir).map_err(|e| e.to_string())?;
    let tmp = staging.path().join("publish.tmp");
    fs::write(&tmp, &bytes).map_err(|e| e.to_string())?;
    save_package_file(&tmp, &dest_file, &bytes, overwrite)?;
    println!(
        "Published {}@{} to {} publisher={signer_id} sha256={digest}",
        verified.manifest.id,
        verified.manifest.version,
        dest_file.display()
    );

    if let Some(index_out) = args.opts.get("--index-out") {
        let base_url = args.require("--base-url")?;
        let sources_file = work.path().join("sources.yaml");
        let abs_dir = dest_dir.canonicalize().map_err(|e| e.to_string())?;
        let yaml = serde_json::json!({
            "sources": [{
                "kind": "directory",
                "path": abs_dir.to_string_lossy(),
                "base_url": base_url,
            }]
        });
        fs::write(&sources_file, yaml.to_string()).map_err(|e| e.to_string())?;
        let options = agistack_plugins::IndexGenOptions {
            title: args
                .opts
                .get("--title")
                .cloned()
                .unwrap_or_else(|| "AGI Stack Market".into()),
            sign_key: args
                .flags
                .contains("--sign-index")
                .then(|| key.to_path_buf()),
            include_prerelease: args.flags.contains("--include-prerelease"),
            ..Default::default()
        };
        let count = agistack_plugins::generate_market_catalogs(
            &sources_file,
            Path::new(index_out),
            &options,
            args.opts.get("--v3-output").map(Path::new),
            args.opts.get("--policy").map(Path::new),
        )
        .await.map_err(|_| "Package published. Index update unconfirmed. Verify the index and signature before running plugin index-gen separately.")?;
        println!("Updated market index {index_out} ({count} packages)");
    }
    Ok(())
}

fn pack(stage: &Path, out: &Path, manifest: &PluginManifestV2) -> Result<(), String> {
    pack_to(stage, out, manifest, false)
}

fn same_package(dest: &Path, bytes: &[u8]) -> bool {
    dest.symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() == bytes.len() as u64)
        && agipkg::read_archive(dest).is_ok_and(|existing| existing == bytes)
}

// The completed temporary file and destination are on the same filesystem.
// Creating a link publishes it atomically without a check-then-rename race.
fn save_package_file(tmp: &Path, dest: &Path, bytes: &[u8], overwrite: bool) -> Result<(), String> {
    if overwrite {
        return fs::rename(tmp, dest).map_err(|e| e.to_string());
    }
    match fs::hard_link(tmp, dest) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            if same_package(dest, bytes) {
                return Ok(());
            }
            Err(format!("Kept existing package {}. A signed or different build may be present. Pack with --out-dir <new-directory> to keep both. Only use --overwrite to intentionally replace the existing package.",dest.display()))
        }
        Err(e) => Err(format!(
            "Cannot publish {} ({e}). Choose --out-dir on a filesystem supporting hard links.",
            dest.display()
        )),
    }
}

fn pack_to(
    stage: &Path,
    out: &Path,
    manifest: &PluginManifestV2,
    overwrite: bool,
) -> Result<(), String> {
    if !agistack_runtime::is_valid_plugin_id(&manifest.id)
        || manifest.version.is_empty()
        || !manifest
            .version
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || b"-.+".contains(&ch))
    {
        return Err("invalid artifact name".into());
    }
    fs::create_dir_all(out).map_err(|e| e.to_string())?;
    let dest = out.join(format!("{}-{}.agipkg", manifest.id, manifest.version));
    let work = tempfile::tempdir_in(out).map_err(|e| e.to_string())?;
    let tmp = work.path().join("build.agipkg");
    agipkg::pack(stage, &tmp)?;
    let bytes = agipkg::read_archive(&tmp)?;
    let package = agipkg::verify(&bytes, None)?;
    if package.manifest.id != manifest.id || package.manifest.version != manifest.version {
        return Err("packaged identity changed during build".into());
    }
    save_package_file(&tmp, &dest, &bytes, overwrite)?;
    println!("{} sha256={:x}", dest.display(), Sha256::digest(&bytes));
    Ok(())
}

/// Compile the same driver that will run inside the sandbox. The stage is
/// disposable and private to this build, never the developer's source tree.
fn prepare_bytecode(stage: &Path, manifest: &PluginManifestV2) -> Result<(), String> {
    if manifest.runtime.kind != PluginRuntimeKind::WasmJs {
        return Ok(());
    }
    let entry = manifest
        .runtime
        .entry
        .as_deref()
        .ok_or("missing JavaScript entry")?;
    if !agistack_runtime::manifest::canonical_ui_path(entry) || entry == "backend/entry.qjsc" {
        return Err("invalid JavaScript entry".into());
    }
    let read = |name: &str| {
        let resolved = stage.join(name).canonicalize().map_err(|e| e.to_string())?;
        if !resolved.starts_with(stage.canonicalize().map_err(|e| e.to_string())?) {
            return Err("build input outside staging directory".to_owned());
        }
        fs::read_to_string(resolved).map_err(|e| e.to_string())
    };
    let source = read(entry)?;
    let script = agistack_plugins::wasm_host::plugin_driver(&source);
    let bytecode =
        agistack_ptc_wasm::WasmtimePtcRuntime::compile_plugin_bytecode(&source, &script)?;
    let name = "backend/entry.qjsc";
    let mut json: serde_json::Value =
        serde_json::from_str(&read("agistack-plugin.json")?).map_err(|e| e.to_string())?;
    json["runtime"]["bytecode_entry"] = name.into();
    if !manifest.supports_portable_runtime() {
        json["schema_version"] = agistack_runtime::PLUGIN_SCHEMA_VERSION_V2_1.into();
    }
    let backend = stage.join("backend");
    fs::create_dir_all(&backend).map_err(|e| e.to_string())?;
    if backend.is_symlink() {
        return Err("symlink in staging directory".into());
    }
    let path = stage.join(name);
    if path.is_symlink() {
        return Err("symlink in staging directory".into());
    }
    fs::write(path, bytecode).map_err(|e| e.to_string())?;
    fs::write(stage.join("agistack-plugin.json"), json.to_string()).map_err(|e| e.to_string())
}
