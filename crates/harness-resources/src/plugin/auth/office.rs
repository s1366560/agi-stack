//! Render a bounded, disposable derivative. Originals always use the normal
//! authenticated attachment path and are never handed to an online viewer.
use agistack_plugin_sdk::native::{PluginHttpBody, PluginHttpResponse};

fn office_type(filename: &str, bytes: &[u8]) -> Option<&'static str> {
    let (_, ext) = filename.rsplit_once('.')?;
    if !bytes.starts_with(b"PK\x03\x04") {
        return None;
    }
    match ext.to_ascii_lowercase().as_str() {
        "docx" => Some("docx"),
        "pptx" => Some("pptx"),
        // Workbooks use the bounded, interactive sheet viewer. A PDF of a
        // workbook can expand a tiny input into an unbounded print area.
        _ => None,
    }
}

pub(super) async fn preview(filename: &str, bytes: &[u8]) -> PluginHttpResponse {
    let Some(ext) = office_type(filename, bytes) else {
        return PluginHttpResponse::error(415, "unsupported document");
    };
    let Ok(pdf) = convert(ext, bytes).await else {
        return PluginHttpResponse::error(503, "document preview unavailable");
    };
    PluginHttpResponse {
        status: 200,
        headers: [
            ("content-type".into(), "application/pdf".into()),
            ("cache-control".into(), "private, no-store".into()),
            ("x-content-type-options".into(), "nosniff".into()),
            (
                "content-disposition".into(),
                "attachment; filename=\"preview.pdf\"".into(),
            ),
            (
                "content-security-policy".into(),
                "sandbox; default-src 'none'".into(),
            ),
        ]
        .into(),
        body: PluginHttpBody::Bytes(pdf),
    }
}

#[cfg(not(target_os = "linux"))]
async fn convert(_ext: &str, _bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(target_os = "linux")]
async fn convert(ext: &str, bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    use std::io::{Error, ErrorKind};
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::{fs, process::Command, sync::Semaphore, time::timeout};

    static SLOTS: Semaphore = Semaphore::const_new(2);
    const MACRO_POLICY: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<oor:items xmlns:oor="http://openoffice.org/2001/registry">
<item oor:path="/org.openoffice.Office.Common/Security/Scripting">
<prop oor:name="DisableMacrosExecution" oor:op="fuse"><value>true</value></prop>
<prop oor:name="MacroSecurityLevel" oor:op="fuse"><value>3</value></prop>
</item>
</oor:items>"#;

    let _slot = SLOTS.try_acquire().map_err(|_| ErrorKind::WouldBlock)?;
    let temporary = tempfile::Builder::new()
        .prefix("agistack-preview-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let workspace = temporary.path();
    let input = format!("source.{ext}");
    fs::write(workspace.join(&input), bytes).await?;
    fs::create_dir(workspace.join("out")).await?;
    fs::create_dir_all(workspace.join("profile/user")).await?;
    fs::write(
        workspace.join("profile/user/registrymodifications.xcu"),
        MACRO_POLICY,
    )
    .await?;

    // Only the installation, fonts and a fresh per-request profile are mounted.
    // A missing binary, user namespace restriction or timeout never falls back
    // to running on the host. No client-supplied path enters the argument list.
    let mut cmd = Command::new("/usr/bin/bwrap");
    cmd.kill_on_drop(true)
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .args([
            "--unshare-all",
            "--die-with-parent",
            "--new-session",
            "--cap-drop",
            "ALL",
            "--setenv",
            "PATH",
            "/usr/bin",
            "--setenv",
            "HOME",
            "/tmp",
            "--setenv",
            "LANG",
            "C.UTF-8",
            "--setenv",
            "SAL_USE_VCLPLUGIN",
            "svp",
            "--setenv",
            "MAX_CONCURRENCY",
            "2",
            "--setenv",
            "MALLOC_ARENA_MAX",
            "2",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--size",
            "134217728",
            "--tmpfs",
            "/tmp",
        ]);
    for dir in [
        "/bin",
        "/usr/bin",
        "/usr/lib",
        "/usr/lib64",
        "/usr/share",
        "/lib",
        "/lib64",
        "/etc/fonts",
        "/etc/libreoffice",
        "/etc/ld.so.cache",
        "/var/cache/fontconfig",
    ] {
        cmd.args(["--ro-bind-try", dir, dir]);
    }
    let program = match std::env::var_os("AGISTACK_LIBREOFFICE_DIR").map(PathBuf::from) {
        Some(root) if root.is_absolute() && root.join("program/soffice.bin").is_file() => {
            cmd.arg("--ro-bind").arg(root).arg("/opt/office");
            "/opt/office/program/soffice"
        }
        Some(_) => return Err(ErrorKind::NotFound.into()),
        None => "/usr/bin/soffice",
    };
    let source = format!("/{input}");
    cmd.arg("--ro-bind")
        .arg(workspace.join(&input))
        .arg(&source)
        .arg("--bind")
        .arg(workspace.join("out"))
        .arg("/out")
        .arg("--bind")
        .arg(workspace.join("profile"))
        .arg("/profile")
        .args([
            "--chdir",
            "/tmp",
            "--",
            "/usr/bin/prlimit",
            "--cpu=20",
            "--as=1610612736",
            "--fsize=33554432",
            "--nofile=256",
            "--",
            program,
            "-env:UserInstallation=file:///profile",
            "--headless",
            "--norestore",
            "--nofirststartwizard",
            "--nodefault",
            "--convert-to",
            "pdf",
            "--outdir",
            "/out",
            &source,
        ]);
    let status = timeout(Duration::from_secs(60), cmd.status())
        .await
        .map_err(|_| ErrorKind::TimedOut)??;
    if !status.success() {
        return Err(Error::other("conversion failed"));
    }
    let output = workspace.join("out/source.pdf");
    let meta = fs::symlink_metadata(&output).await?;
    if !meta.is_file() || meta.len() > 32 * 1024 * 1024 {
        return Err(ErrorKind::InvalidData.into());
    }
    let bytes = fs::read(output).await?;
    if !bytes.starts_with(b"%PDF-") {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejects_unrelated_files_and_macro_formats_before_launch() {
        for name in [
            "no-suffix",
            "a.docm",
            "a.pptm",
            "a.xlsm",
            "a.xlsx",
            "a.exe",
            "a.html",
        ] {
            assert_eq!(preview(name, b"PK\x03\x04").await.status, 415);
        }
        assert_eq!(preview("file.docx", b"<html>").await.status, 415);
        assert_eq!(office_type("Report.DOCX", b"PK\x03\x04"), Some("docx"));
        assert_eq!(office_type("Slides.pptx", b"PK\x03\x04"), Some("pptx"));
    }
}
