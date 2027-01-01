//! Signed, platform-bound desktop sidecars. Browser gets a loopback bridge.
//! LSP gets a leased root and the selected local language server. Neither
//! profile inherits the host environment or a package-specified command.
use super::{program_sha256, Command, McpError};
use agistack_net_guard::url::{Host, Url};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
pub(super) mod windows;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DesktopProfile {
    Browser,
    Lsp,
}

fn invalid() -> McpError {
    McpError::Disconnected("invalid desktop stdio invocation".into())
}

type Env = BTreeMap<String, String>;

fn bridge(args: &[String], env: &Env, cwd: Option<&str>) -> Option<u16> {
    let [flag, target] = args else {
        return None;
    };
    if flag != "--bridge-url"
        || cwd.is_some()
        || env.get("AGISTACK_BROWSER_BRIDGE_URL") != Some(target)
        || !env.keys().all(|key| {
            matches!(
                key.as_str(),
                "AGISTACK_MCP_INSTANCE_ID"
                    | "AGISTACK_BROWSER_BRIDGE_URL"
                    | "AGISTACK_BROWSER_BRIDGE_TOKEN"
            )
        })
    {
        return None;
    }
    let url = Url::parse(target).ok()?;
    let local = match url.host()? {
        Host::Ipv4(addr) => addr.is_loopback(),
        Host::Ipv6(addr) => addr.is_loopback(),
        Host::Domain(name) => name == "localhost",
    };
    if !local
        || !matches!(url.scheme(), "ws" | "wss")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    url.port_or_known_default().filter(|p| *p > 0)
}

fn lsp(args: &[String], env: &Env, cwd: Option<&str>) -> Option<Vec<PathBuf>> {
    let root = Path::new(cwd?);
    if !root.is_absolute()
        || env.get("AGISTACK_WORKSPACE_ROOT")? != cwd?
        || env
            .get("AGISTACK_WORKSPACE_REVISION")?
            .parse::<u64>()
            .ok()?
            == 0
        || !env.keys().all(|key| {
            matches!(
                key.as_str(),
                "AGISTACK_MCP_INSTANCE_ID"
                    | "AGISTACK_WORKSPACE_ROOT"
                    | "AGISTACK_WORKSPACE_REVISION"
                    | "AGISTACK_LSP_LANGUAGE"
                    | "AGISTACK_LSP_ARGS"
                    | "AGISTACK_LSP_COMMAND"
            )
        })
        || (!args.is_empty() && env.keys().any(|k| k.starts_with("AGISTACK_LSP_")))
    {
        return None;
    }
    let root = root.canonicalize().ok()?;
    root.parent()?;
    let mut paths = vec![root.clone()];
    let mut command = env.get("AGISTACK_LSP_COMMAND");
    let mut language = env.get("AGISTACK_LSP_LANGUAGE");
    let (pairs, extra) = args.as_chunks::<2>();
    if !extra.is_empty() {
        return None;
    }
    for [flag, value] in pairs {
        match flag.as_str() {
            "--command" if command.is_none() => command = Some(value),
            "--language" if language.is_none() => language = Some(value),
            _ => return None,
        }
    }
    if language.is_some_and(|s| {
        s.is_empty()
            || s.len() > 64
            || s.starts_with('-')
            || !s
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_+.-#".contains(&b))
    }) {
        return None;
    }
    if let Some(name) = command {
        let program = Path::new(name);
        if name.is_empty()
            || name.starts_with('-')
            || name.contains(char::is_control)
            || (!program.is_absolute()
                && (program.file_name()? != program.as_os_str()
                    || name.contains(char::is_whitespace)))
        {
            return None;
        }
        if program.is_absolute() && program.exists() {
            let real = program.canonicalize().ok()?;
            if !real.is_file() || real.starts_with(&root) {
                return None;
            }
            paths.push(real);
        }
    }
    Some(paths)
}

pub(super) fn command(
    profile: DesktopProfile,
    program: &str,
    digest: &str,
    args: &[String],
    env: &Env,
    cwd: Option<&str>,
) -> Result<(Command, Option<tempfile::TempDir>), McpError> {
    let path = Path::new(program);
    let expected = match profile {
        DesktopProfile::Browser => "agistack-browser-mcp",
        DesktopProfile::Lsp => "agistack-lsp-mcp",
    };
    if path.file_name().and_then(|s| s.to_str())
        != Some(&format!("{expected}{}", std::env::consts::EXE_SUFFIX))
        || env
            .get("AGISTACK_MCP_INSTANCE_ID")
            .is_none_or(String::is_empty)
        || program_sha256(path)? != digest
    {
        return Err(invalid());
    }
    // A signed script would choose an interpreter outside the desktop
    // image contract. The OS still checks architecture and image integrity.
    use std::io::Read;
    let mut magic = [0u8; 4];
    std::fs::File::open(path)?.read_exact(&mut magic)?;
    let native = match std::env::consts::OS {
        "linux" => magic == *b"\x7fELF",
        "macos" => matches!(
            u32::from_be_bytes(magic),
            0xcffaedfe | 0xfeedfacf | 0xcafebabe | 0xcafebabf
        ),
        "windows" => magic.starts_with(b"MZ"),
        _ => false,
    };
    if !native {
        return Err(invalid());
    }
    let (port, mut reads) = match profile {
        DesktopProfile::Browser => (Some(bridge(args, env, cwd).ok_or_else(invalid)?), vec![]),
        DesktopProfile::Lsp => (None, lsp(args, env, cwd).ok_or_else(invalid)?),
    };
    reads.push(path.to_owned());
    // Inherit only absolute language-tool directories outside the leased root.
    let search = if profile == DesktopProfile::Lsp {
        let mut dirs = Vec::new();
        for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
            let Ok(real) = dir.canonicalize() else {
                continue;
            };
            if dir.is_absolute()
                && real.is_dir()
                && real.parent().is_some()
                && !real.starts_with(&reads[0])
            {
                dirs.push(dir);
                reads.push(real);
            }
        }
        Some(std::env::join_paths(dirs).map_err(|_| invalid())?)
    } else {
        None
    };
    // Language servers can create worker files without sharing the user's
    // home, the system temp directory or a previous workspace's scratch.
    let scratch = if profile == DesktopProfile::Lsp {
        let mut builder = tempfile::Builder::new();
        builder.prefix("agistack-lsp-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        Some(builder.tempdir()?)
    } else {
        None
    };
    let private = scratch
        .as_ref()
        .map(|dir| dir.path().canonicalize())
        .transpose()?;
    #[cfg(target_os = "macos")]
    let mut cmd = macos::command(program, port, &reads, private.as_deref())?;
    #[cfg(not(target_os = "macos"))]
    let mut cmd = Command::new(program);
    cmd.env_clear().envs(env);
    for key in ["LANG", "LC_ALL", "SystemRoot", "PATHEXT"] {
        if let Some(v) = std::env::var_os(key) {
            cmd.env(key, v);
        }
    }
    if let Some(search) = search {
        cmd.env("PATH", search);
    }
    if let Some(dir) = &private {
        for key in ["HOME", "USERPROFILE", "TMPDIR", "TMP", "TEMP"] {
            cmd.env(key, dir);
        }
    }
    cmd.current_dir(
        cwd.map(Path::new)
            .or_else(|| path.parent())
            .ok_or_else(invalid)?,
    );
    #[cfg(target_os = "linux")]
    linux::restrict(&mut cmd, port, &reads, private.as_deref())?;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let _ = port;
    Ok((cmd, scratch))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    #[test]
    fn language_servers_have_disposable_private_homes_on_each_launch() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().canonicalize().unwrap();
        let program = workspace.join("agistack-lsp-mcp");
        std::fs::copy("/bin/sh", &program).unwrap();
        let digest = program_sha256(&program).unwrap();
        let env = Env::from([
            ("AGISTACK_MCP_INSTANCE_ID".into(), "test".into()),
            (
                "AGISTACK_WORKSPACE_ROOT".into(),
                workspace.to_str().unwrap().into(),
            ),
            ("AGISTACK_WORKSPACE_REVISION".into(), "1".into()),
        ]);
        let launch = || {
            command(
                DesktopProfile::Lsp,
                program.to_str().unwrap(),
                &digest,
                &[],
                &env,
                workspace.to_str(),
            )
            .unwrap()
        };
        let (cmd, first) = launch();
        let first = first.unwrap();
        let path = first.path().canonicalize().unwrap();
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        for key in ["HOME", "USERPROFILE", "TMPDIR", "TMP", "TEMP"] {
            assert!(cmd
                .as_std()
                .get_envs()
                .any(|(k, v)| k == key && v == Some(path.as_os_str())));
        }
        let (_, second) = launch();
        assert_ne!(first.path(), second.unwrap().path());
        std::fs::write(path.join("worker"), b"test").unwrap();
        drop(first);
        assert!(!path.exists());
    }

    #[test]
    fn browser_settings_cannot_redirect_the_bridge_to_a_remote_host() {
        let port = |target: &str| {
            let env = Env::from([("AGISTACK_BROWSER_BRIDGE_URL".into(), target.into())]);
            bridge(&["--bridge-url".into(), target.into()], &env, None)
        };
        assert_eq!(
            port("ws://127.0.0.1:9229/api/v1/browser-bridge/ws"),
            Some(9229)
        );
        assert_eq!(port("ws://[::1]:3000/ws"), Some(3000));
        for bad in [
            "ws://example.org/",
            "ws://127.0.0.1@other.invalid/",
            "ws://user@localhost:1234/",
            "file:///bridge",
            "http://localhost:9000/",
        ] {
            assert_eq!(port(bad), None);
        }
    }
    #[test]
    fn language_server_cannot_rewrite_the_lease_or_supply_flags() {
        let dir = std::env::current_dir().unwrap();
        let mut env = Env::from([
            (
                "AGISTACK_WORKSPACE_ROOT".into(),
                dir.to_string_lossy().into_owned(),
            ),
            ("AGISTACK_WORKSPACE_REVISION".into(), "3".into()),
        ]);
        assert!(lsp(
            &["--command".into(), "rust-analyzer".into()],
            &env,
            dir.to_str()
        )
        .is_some());
        for pair in [
            ["--workspace", "/"],
            ["--command", "./server"],
            ["--command", "server --args"],
            ["--language", "--command"],
        ] {
            assert!(lsp(&pair.map(str::to_owned), &env, dir.to_str()).is_none());
        }
        env.insert("HOME".into(), "/other".into());
        assert!(lsp(&[], &env, dir.to_str()).is_none());
    }
}
