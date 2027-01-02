//! Rebuild locally and submit the verified artifact through the normal install
//! task queue. Only a host on this machine can open the private temporary file.
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, SystemTime};

use agistack_api::contracts_plugins::{
    PluginInspectDto, PluginInspectRequest, PluginInstallRequestDto, PluginTaskDto,
};
use agistack_net_guard::{
    read_response_json_strict, reqwest,
    url::{Host, Url},
    NetGuardPolicy, ValidatedHttpClient,
};
use tokio::time::sleep;

use super::super::{pack, prepare_bytecode};
use super::{build, io, visit};

const INVALID_HOST: &str = "plugin dev requires a loopback HTTP(S) origin without credentials";

fn local_origin(raw: &str) -> Result<Url, String> {
    let mut url = Url::parse(raw).map_err(|_| INVALID_HOST)?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(INVALID_HOST.into());
    }
    match url.host() {
        Some(Host::Ipv4(ip)) if ip.is_loopback() => {}
        Some(Host::Ipv6(ip)) if ip.is_loopback() => {}
        Some(Host::Domain("localhost")) => {
            url.set_host(Some("127.0.0.1")).map_err(io)?;
        }
        _ => return Err(INVALID_HOST.into()),
    }
    Ok(url)
}

async fn fetch<T: serde::de::DeserializeOwned>(req: reqwest::RequestBuilder) -> Result<T, String> {
    let req = match std::env::var("AGISTACK_API_TOKEN") {
        Ok(token) => req.bearer_auth(token),
        Err(_) => req,
    };
    let response = req.send().await.map_err(io)?;
    if !response.status().is_success() {
        return Err(format!("host returned HTTP {}", response.status()));
    }
    read_response_json_strict(response, 1024 * 1024)
        .await
        .map_err(io)
}

fn compile(dir: &Path) -> Result<(tempfile::TempDir, String, String, String), String> {
    let stage = tempfile::tempdir().map_err(io)?;
    let package = tempfile::tempdir().map_err(io)?;
    let manifest = build(dir, stage.path(), false)?;
    prepare_bytecode(stage.path(), &manifest)?;
    pack(stage.path(), package.path(), &manifest)?;
    let path = package
        .path()
        .join(format!("{}-{}.agipkg", manifest.id, manifest.version));
    let spec = path
        .canonicalize()
        .map_err(io)?
        .to_str()
        .ok_or("package path must be UTF-8")?
        .to_owned();
    Ok((package, spec, manifest.id, manifest.version))
}

// Do not copy arbitrary server logs, credentials or paths into the terminal.
fn describe(task: &PluginTaskDto) -> String {
    let id = if task.id.len() <= 128
        && !task.id.is_empty()
        && task
            .id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
    {
        task.id.as_str()
    } else {
        "unknown"
    };
    let status = match task.status.as_str() {
        "done" if task.needs_restart => {
            "installed. Please restart the host when convenient to activate".into()
        }
        "done" if task.needs_reload => "installed. Please reload the client to activate".into(),
        "done" => "installed and active".into(),
        "cancelled" => "installation cancelled. Rebuild when ready.".into(),
        "failed" => {
            let reason = match task.error.as_deref() {
                Some("task runner panicked or aborted") => {
                    "the install worker stopped. Check host availability"
                }
                Some("PLUGIN_INCOMPATIBLE") => {
                    "incompatible package. Check the supported host version"
                }
                Some(message) if message.starts_with("untrusted publisher:") || message == "PLUGIN_UNTRUSTED" =>
                    "publisher not trusted. Verify the signing key. Use --accept-risk only for a reviewed local development build",
                Some("PERMISSION_DENIED" | "FORBIDDEN") => {
                    "access denied. Check installation permissions"
                }
                _ => "installation failed. Inspect this task in Plugin Center before retrying",
            };
            format!(
                "host rejected installation at {}%. {reason}",
                task.progress.min(100)
            )
        }
        "pending" | "running" => {
            let stage = match task.stage.as_str() {
                "staging" | "extracting" | "downloading" | "validating" | "compatibility"
                | "backup" | "preparing" | "committing" | "mounting" | "verifying" => {
                    task.stage.as_str()
                }
                _ => task.status.as_str(),
            };
            format!("{stage} {}%", task.progress.min(100))
        }
        _ => "status unknown. Check this task before retrying.".into(),
    };
    format!("Task {id} · {status}")
}

async fn deploy(dir: &Path, host: &Url, accept_risk: bool) -> Result<(), String> {
    let root = dir.to_owned();
    let (_package, spec, id, version) = tokio::task::spawn_blocking(move || compile(&root))
        .await
        .map_err(io)??;
    let guard = ValidatedHttpClient::new(NetGuardPolicy::strict().with_allow_loopback(true));
    let (client, origin) = guard.prepare_url(host.as_str()).await.map_err(io)?;
    // Bind the installation to the host's preview of both contents and trust.
    let inspect = origin.join("/api/v1/plugins/inspect").map_err(io)?;
    let report: PluginInspectDto = fetch(
        client
            .post(inspect)
            .json(&PluginInspectRequest { spec: spec.clone() }),
    )
    .await?;
    if !report.entries_valid || report.id != id || report.version != version {
        return Err("host preview did not match the local build".into());
    }
    let digest = report
        .package_sha256
        .ok_or("host preview lacks an install binding")?;
    let url = origin.join("/api/v1/plugins/install").map_err(io)?;
    let request = PluginInstallRequestDto {
        allow_notifications: None,
        session_document_migration: None,
        ui_module_migration: None,
        spec,
        expected_sha256: Some(digest),
        allow_incompatible: false,
        accept_risk,
        risk_reason: accept_risk.then(|| "Explicitly accepted local development build".to_owned()),
    };
    let mut current: PluginTaskDto = fetch(client.post(url).json(&request)).await?;
    // Before the manifest is loaded the host labels an archive with its file
    // stem. The inspected digest, exact task ID and these two labels are fixed.
    let archive_label = format!("{id}-{version}");
    let expected = |task: &PluginTaskDto| {
        task.kind == "install" && (task.plugin_id == id || task.plugin_id == archive_label)
    };
    if current.id.is_empty() || !expected(&current) {
        return Err("Unexpected install receipt. Check Plugin Center before retrying.".into());
    }
    let mut poll = origin.join("/api/v1/plugins/tasks/").map_err(io)?;
    poll.path_segments_mut()
        .map_err(|_| INVALID_HOST)?
        .pop_if_empty()
        .push(&current.id);
    let task_id = current.id.clone();
    let mut previous = None;
    loop {
        let line = describe(&current);
        match current.status.as_str() {
            "done" => {
                println!("{line}");
                return Ok(());
            }
            "pending" | "running" => {
                if previous.as_ref() != Some(&line) {
                    eprintln!("{line}");
                    previous = Some(line);
                }
                sleep(Duration::from_millis(200)).await;
                let next: PluginTaskDto = fetch(client.get(poll.clone())).await.map_err(|_| {
                    format!(
                        "{} · could not verify installation. Check this task before retrying.",
                        describe(&current)
                    )
                })?;
                if next.id != task_id || !expected(&next) {
                    return Err(format!(
                        "{} · unexpected receipt. Check this task before retrying.",
                        describe(&current)
                    ));
                }
                current = next;
            }
            _ => return Err(line),
        }
    }
}

fn changes(dir: &Path) -> Result<BTreeMap<String, (SystemTime, u64)>, String> {
    let mut files = BTreeMap::new();
    visit(dir, dir, &mut |path, key| {
        let meta = path.metadata().map_err(io)?;
        files.insert(key.to_owned(), (meta.modified().map_err(io)?, meta.len()));
        Ok(())
    })?;
    Ok(files)
}

pub(super) async fn watch(
    dir: &Path,
    host: &str,
    once: bool,
    accept_risk: bool,
) -> Result<(), String> {
    let origin = local_origin(host)?;
    let mut previous = None;
    loop {
        let files = changes(dir)?;
        if previous.as_ref() != Some(&files) {
            previous = Some(files);
            let result =
                tokio::time::timeout(Duration::from_secs(180), deploy(dir, &origin, accept_risk))
                    .await
                    .unwrap_or_else(|_| {
                        Err(
                            "Plugin dev timed out. Verify the last reported task before retrying."
                                .into(),
                        )
                    });
            if once {
                return result;
            }
            match result {
                Ok(()) => println!("Watching for changes."),
                Err(e) => eprintln!("{e}\nWatching for changes."),
            }
        }
        tokio::select! {
            _ = sleep(Duration::from_millis(450)) => {},
            _ = tokio::signal::ctrl_c() => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample(status: &str) -> PluginTaskDto {
        PluginTaskDto {
            id: "task-17".into(),
            kind: "install".into(),
            plugin_id: "acme.reports".into(),
            spec: String::new(),
            status: status.into(),
            progress: 42,
            stage: "verifying".into(),
            lines: vec![],
            error: Some("private payload".into()),
            needs_restart: false,
            needs_reload: false,
            created_at_ms: 0,
            started_at_ms: None,
            finished_at_ms: None,
            target_desired_revision: None,
            cluster_sync: None,
            group_id: None,
        }
    }
    #[test]
    fn reports_only_checked_progress_and_terminal_state() {
        let line = describe(&sample("running"));
        assert!(line.contains("42%") && line.contains("verifying"));
        let failure = describe(&sample("failed"));
        assert!(failure.contains("task-17") && !failure.contains("private payload"));
        assert!(describe(&sample("cancelled")).contains("cancelled"));
        let mut done = sample("done");
        assert!(!describe(&done).contains("restart"));
        done.needs_reload = true;
        assert!(describe(&done).contains("reload"));
        done.needs_restart = true;
        assert!(describe(&done).contains("restart"));
    }
}
