//! Pass paths as Seatbelt parameters, never as interpolated policy text.
use super::{Command, McpError};
use std::path::{Path, PathBuf};

pub(super) fn command(
    program: &str,
    port: Option<u16>,
    reads: &[PathBuf],
    scratch: Option<&Path>,
) -> Result<Command, McpError> {
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    let mut profile=String::from("(version 1)(deny default)(allow sysctl-read)(allow mach-lookup)(allow file-read-metadata)(allow file-read* (subpath \"/usr\")(subpath \"/System\")(subpath \"/Library\")(subpath \"/private/etc\")(subpath \"/dev\"))(allow file-write* (literal \"/dev/null\"))");
    for (i, path) in reads.iter().enumerate() {
        cmd.arg("-D").arg(format!(
            "READ{i}={}",
            path.to_str().ok_or_else(super::invalid)?
        ));
        profile.push_str(&format!("(allow file-read* (subpath (param \"READ{i}\")))"));
    }
    if let Some(port) = port {
        profile.push_str(&format!("(allow process-exec (literal (param \"READ0\")))(allow network-outbound (remote tcp \"localhost:{port}\"))"));
    } else {
        profile.push_str("(allow process-fork)(allow process-exec)(deny network*)");
    }
    if let Some(dir) = scratch {
        cmd.arg("-D").arg(format!(
            "SCRATCH={}",
            dir.to_str().ok_or_else(super::invalid)?
        ));
        profile.push_str(r#"(allow file-read* file-write* (subpath (param "SCRATCH")))(deny process-exec (subpath (param "SCRATCH")))"#);
    }
    cmd.args(["-p", &profile, program]);
    Ok(cmd)
}
