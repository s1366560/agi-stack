//! Exercise the actual MCP binary with a private, protocol-checking stdio server.
#![cfg(unix)]
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

fn query(root: &Path, args: &[&str]) -> Vec<Value> {
    query_file(root, args, "demo.ts")
}

fn query_file(root: &Path, args: &[&str], file: &str) -> Vec<Value> {
    let bin = root.parent().unwrap().join("bin");
    let mut child = Command::new(env!("CARGO_BIN_EXE_agistack-lsp-mcp"))
        .args(args)
        .current_dir(root)
        .env_clear()
        .env("PATH", std::env::join_paths([root, &bin]).unwrap())
        .env("HOME", root)
        .env("AGISTACK_MCP_INSTANCE_ID", "sidecar")
        .env("AGISTACK_WORKSPACE_ROOT", root)
        .env("AGISTACK_WORKSPACE_REVISION", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let params = json!({"name":"lsp","arguments":{"operation":"goToDefinition","file_path":file,"line":2,"character":17},
        "_meta":{"agistack":{"instance_id":"sidecar","user_id":"member","tenant_id":"tenant","workspace_revision":1}}});
    let mut input = child.stdin.take().unwrap();
    for (id, method) in ["initialize", "tools/list", "tools/call"]
        .iter()
        .enumerate()
    {
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        )
        .unwrap();
    }
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["result"].clone())
        .collect()
}

struct Fixture {
    base: PathBuf,
    root: PathBuf,
    ts: PathBuf,
    rust: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn fixture(markers: bool) -> Fixture {
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let base = std::env::temp_dir().join(format!(
        "agistack-lsp-{}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&base).unwrap();
    let base = base.canonicalize().unwrap();
    let root = base.join("workspace");
    fs::create_dir(&root).unwrap();
    let bin = base.join("bin");
    fs::create_dir(&bin).unwrap();
    if markers {
        fs::write(root.join("Cargo.toml"), "[package]").unwrap();
        fs::write(root.join("package.json"), "{}").unwrap();
    }
    fs::write(
        root.join("demo.ts"),
        "function answer() { return 42 }\nconst value = answer();\n",
    )
    .unwrap();
    let python = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("python3"))
        .find(|file| file.is_file())
        .unwrap();
    std::os::unix::fs::symlink(python, bin.join("python3")).unwrap();
    let ts = bin.join("typescript-language-server");
    let rust = bin.join("rust-analyzer");
    fs::write(&ts, include_str!("definition.py")).unwrap();
    fs::write(&rust, "#!/bin/sh\n: > rust-started\nexit 1\n").unwrap();
    for exe in [&ts, &rust] {
        fs::set_permissions(exe, fs::Permissions::from_mode(0o700)).unwrap();
    }
    Fixture {
        base,
        root,
        ts,
        rust,
    }
}

#[test]
fn mixed_project_starts_only_the_selected_server_and_reports_missing_executable() {
    let f = fixture(true);
    let (root, ts) = (&f.root, &f.ts);
    for args in [
        ["--language", "typescript"],
        ["--command", ts.to_str().unwrap()],
    ] {
        let result = query(root, &args);
        assert_eq!(
            result[0]["_meta"]["agistack/program"],
            json!({
                "language":"typescript","executable":"typescript-language-server","state":"selected"
            })
        );
        assert_eq!(result[2]["isError"], false, "{:?}", result[2]);
        let positions: Value =
            serde_json::from_str(result[2]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(
            positions[0]["range"]["start"],
            json!({"line":0,"character":9})
        );
    }
    fs::set_permissions(ts, fs::Permissions::from_mode(0o600)).unwrap();
    let unavailable = query(root, &["--language", "typescript"]);
    assert_eq!(
        unavailable[0]["_meta"]["agistack/program"]["state"],
        "missing_program"
    );
    assert_eq!(unavailable[1]["tools"], json!([]));
    assert!(!root.join("rust-started").exists());
}

#[test]
fn auto_routes_polyglot_workspace_by_file_extension() {
    let f = fixture(true);
    let root = &f.root;
    // No --language or --command: workspace discovery defaults to rust-analyzer,
    // but calling goToDefinition on demo.ts must auto-route to typescript-language-server.
    let result = query(root, &[]);
    assert_eq!(result[2]["isError"], false, "{:?}", result[2]);
    let positions: Value =
        serde_json::from_str(result[2]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        positions[0]["range"]["start"],
        json!({"line":0,"character":9})
    );
    assert!(!root.join("rust-started").exists());
}

#[test]
fn no_marker_lists_tools_and_routes_by_extension_without_writing_project_files() {
    let f = fixture(false);
    let root = &f.root;
    let result = query(root, &[]);
    assert_eq!(result[0]["_meta"]["agistack/program"]["state"], "selected");
    assert_eq!(result[1]["tools"][0]["name"], "lsp");
    assert_eq!(result[2]["isError"], false, "{:?}", result[2]);
    assert_eq!(fs::read_dir(root).unwrap().count(), 1);
}

#[test]
fn missing_or_unrecognized_file_server_never_starts_another_language() {
    let f = fixture(true);
    let (root, ts) = (&f.root, &f.ts);
    fs::remove_file(ts).unwrap();
    let result = query(root, &[]);
    assert_eq!(result[2]["isError"], true);
    assert!(result[2]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("typescript-language-server"));
    fs::write(root.join("notes.txt"), "hello").unwrap();
    let unknown = query_file(root, &[], "notes.txt");
    assert_eq!(unknown[2]["isError"], true);
    assert!(unknown[2]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("file type"));
    assert!(!root.join("rust-started").exists());
}

#[test]
fn workspace_programs_cannot_be_selected_from_path_or_via_symlinks() {
    let f = fixture(false);
    let (root, ts, rust) = (&f.root, &f.ts, &f.rust);
    fs::remove_file(rust).unwrap();
    let local = root.join("typescript-language-server");
    fs::rename(ts, &local).unwrap();
    std::os::unix::fs::symlink(&local, ts).unwrap();
    let result = query(root, &[]);
    assert_eq!(
        result[0]["_meta"]["agistack/program"]["state"],
        "no_project"
    );
    assert_eq!(result[1]["tools"], json!([]));
    assert_eq!(result[2]["isError"], true);
}

#[test]
fn discovery_in_empty_workspace_does_not_launch_or_write_any_files() {
    let f = fixture(false);
    fs::remove_file(&f.rust).unwrap();
    fs::remove_file(f.root.join("demo.ts")).unwrap();
    let result = query(&f.root, &[]);
    assert_eq!(
        result[0]["_meta"]["agistack/program"],
        json!({
            "state":"selected", "language":"typescript", "executable":"typescript-language-server"
        })
    );
    assert_eq!(result[1]["tools"][0]["name"], "lsp");
    assert_eq!(fs::read_dir(&f.root).unwrap().count(), 0);

    fs::write(f.root.join("go.mod"), "module example").unwrap();
    let marked = query_file(&f.root, &[], "demo.go");
    assert_eq!(
        marked[0]["_meta"]["agistack/program"],
        json!({
            "state":"missing_program", "language":"go", "executable":"gopls"
        })
    );
    assert_eq!(marked[1]["tools"], json!([]));
}

#[test]
fn workspace_cannot_supply_a_server_script_interpreter() {
    let f = fixture(false);
    let local = f.root.join("python3");
    fs::write(&local, "#!/bin/sh\n: > interpreter-started\nexit 1\n").unwrap();
    fs::set_permissions(local, fs::Permissions::from_mode(0o700)).unwrap();
    let result = query(&f.root, &[]);
    assert_eq!(result[2]["isError"], false, "{:?}", result[2]);
    assert!(!f.root.join("interpreter-started").exists());
}
