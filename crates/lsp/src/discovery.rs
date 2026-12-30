//! Resolve the exact executable used by both the MCP sidecar and native LSP adapter.
use std::path::{Path, PathBuf};

use crate::LspServerConfig;

struct Server {
    id: &'static str,
    program: &'static str,
    markers: &'static [&'static str],
    args: &'static [&'static str],
}

const KNOWN: &[Server] = &[
    Server {
        id: "rust",
        program: "rust-analyzer",
        markers: &["Cargo.toml"],
        args: &[],
    },
    Server {
        id: "typescript",
        program: "typescript-language-server",
        markers: &["tsconfig.json", "package.json"],
        args: &["--stdio"],
    },
    Server {
        id: "go",
        program: "gopls",
        markers: &["go.mod"],
        args: &[],
    },
    Server {
        id: "python",
        program: "pyright-langserver",
        markers: &["pyproject.toml", "pyrightconfig.json", "requirements.txt"],
        args: &["--stdio"],
    },
];

pub struct Selection {
    pub language: String,
    pub executable: String,
    pub state: &'static str,
    pub config: Option<LspServerConfig>,
}

fn executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

fn locate(program: &str, paths: &[PathBuf]) -> Option<PathBuf> {
    let path = Path::new(program);
    if path.is_absolute() {
        return executable(path).then(|| path.to_path_buf());
    }
    // Never resolve a relative directory or an empty PATH entry against the open repository.
    if path.file_name()? != path.as_os_str() {
        return None;
    }
    for dir in paths.iter().filter(|dir| dir.is_absolute()) {
        let candidate = dir.join(program);
        if executable(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        for suffix in ["exe", "cmd"] {
            let file = dir.join(format!("{program}.{suffix}"));
            if executable(&file) {
                return Some(file);
            }
        }
    }
    None
}

/// Infers the canonical LSP language ID for a source file extension so
/// polyglot repositories can route LSP calls automatically without manual switching.
pub fn language_for_file(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "rs" => Some("rust"),
        "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" => Some("typescript"),
        "go" => Some("go"),
        "py" | "pyi" => Some("python"),
        _ => None,
    }
}

pub fn select(workspace: &Path, command: Option<&str>, language: Option<&str>) -> Selection {
    let paths = std::env::var_os("PATH")
        .map(|v| std::env::split_paths(&v).collect::<Vec<_>>())
        .unwrap_or_default();
    resolve(
        workspace,
        command,
        language,
        &paths,
        std::env::var("AGISTACK_LSP_ARGS").ok().as_deref(),
    )
}

/// Resolves an LSP server config tailored to a specific file path in `workspace`.
pub fn select_for_file(workspace: &Path, file_path: &Path) -> Option<LspServerConfig> {
    let lang = language_for_file(file_path)?;
    select(workspace, None, Some(lang)).config
}

fn resolve(
    workspace: &Path,
    command: Option<&str>,
    language: Option<&str>,
    paths: &[PathBuf],
    args: Option<&str>,
) -> Selection {
    let command = command.map(str::trim).filter(|s| !s.is_empty());
    let preferred = language.map(str::trim).filter(|s| !s.is_empty());
    let marked = |server: &Server| server.markers.iter().any(|m| workspace.join(m).is_file());
    let mut selection = Selection {
        language: preferred.unwrap_or_default().to_owned(),
        executable: String::new(),
        state: "no_project",
        config: None,
    };
    let (program, default_args) = if let Some(command) = command {
        let file = Path::new(command)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        let known = KNOWN.iter().find(|server| {
            server.program == file.trim_end_matches(".exe").trim_end_matches(".cmd")
        });
        if preferred.is_none() {
            let mut candidates = KNOWN.iter().filter(|server| marked(server));
            let (first, second) = (candidates.next(), candidates.next());
            let Some(server) = known.or(first.filter(|_| second.is_none())) else {
                selection.executable = file.to_owned();
                selection.state = "language_required";
                return selection;
            };
            selection.language = server.id.to_owned();
        }
        (command, known.map_or(&[][..], |s| s.args))
    } else {
        let server = if let Some(id) = preferred {
            let Some(server) = KNOWN.iter().find(|s| s.id.eq_ignore_ascii_case(id)) else {
                selection.state = "command_required";
                return selection;
            };
            server
        } else {
            let mut matching = KNOWN.iter().filter(|s| marked(s));
            let Some(server) = matching
                .clone()
                .find(|s| locate(s.program, paths).is_some())
                .or_else(|| matching.next())
            else {
                return selection;
            };
            server
        };
        selection.language = server.id.to_owned();
        (server.program, server.args)
    };
    selection.executable = Path::new(program)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .into();
    let Some(path) = locate(program, paths).and_then(|p| p.into_os_string().into_string().ok())
    else {
        selection.state = "missing_program";
        return selection;
    };
    let args = match (command, args) {
        (Some(_), Some(value)) => value.split_whitespace().map(str::to_owned).collect(),
        _ => default_args.iter().map(|s| (*s).to_owned()).collect(),
    };
    selection.config = Some(LspServerConfig {
        language_id: selection.language.clone(),
        command: path,
        args,
        workspace_root: workspace.to_path_buf(),
        request_timeout_ms: 15_000,
    });
    selection.state = "selected";
    selection
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executable_rejects_directories_and_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!executable(dir.path()));
        assert!(!executable(&dir.path().join("missing")));
    }

    #[cfg(unix)]
    #[test]
    fn mixed_workspace_honors_language_checks_permissions_and_never_guesses_on_failure() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for marker in [
            "Cargo.toml",
            "package.json",
            "typescript-language-server",
            "rust-analyzer",
        ] {
            fs::write(root.join(marker), "").unwrap();
        }
        let choose = |command, language| resolve(root, command, language, &[root.to_owned()], None);
        fs::set_permissions(
            root.join("rust-analyzer"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        assert_eq!(choose(None, None).language, "rust");
        let missing = choose(None, Some("typescript"));
        assert_eq!(missing.state, "missing_program");
        assert!(missing.config.is_none());
        fs::set_permissions(
            root.join("typescript-language-server"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let selected = choose(None, Some("typescript")).config.unwrap();
        assert_eq!(
            Path::new(&selected.command),
            root.join("typescript-language-server")
        );
        assert_eq!(selected.language_id, "typescript");
        assert_eq!(selected.args, ["--stdio"]);
        assert_eq!(choose(None, Some("other")).state, "command_required");
        assert_eq!(
            choose(Some("typescript-language-server"), None).language,
            "typescript"
        );
        assert_eq!(
            choose(Some("missing"), Some("rust")).state,
            "missing_program"
        );
        assert_eq!(
            choose(Some("./rust-analyzer"), Some("rust")).state,
            "missing_program"
        );
        assert_eq!(choose(Some("test-server"), None).state, "language_required");
        assert_eq!(
            choose(Some("rust-analyzer"), Some("custom"))
                .config
                .unwrap()
                .language_id,
            "custom"
        );
    }

    #[test]
    fn infers_language_from_file_extensions() {
        assert_eq!(language_for_file(Path::new("src/main.rs")), Some("rust"));
        assert_eq!(
            language_for_file(Path::new("app/Page.tsx")),
            Some("typescript")
        );
        assert_eq!(language_for_file(Path::new("cmd/server.go")), Some("go"));
        assert_eq!(
            language_for_file(Path::new("worker/eval.py")),
            Some("python")
        );
        assert_eq!(language_for_file(Path::new("README.md")), None);
    }
}
