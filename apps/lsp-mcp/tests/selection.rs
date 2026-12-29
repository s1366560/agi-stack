//! Exercise the actual MCP binary with a private, protocol-checking stdio server.
#![cfg(unix)]
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Stdio},
};

fn query(root: &Path, args: &[&str]) -> Vec<Value> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_agistack-lsp-mcp"))
        .args(args)
        .current_dir(root)
        .env_clear()
        .env("PATH", root)
        .env("HOME", root)
        .env("AGISTACK_MCP_INSTANCE_ID", "sidecar")
        .env("AGISTACK_WORKSPACE_ROOT", root)
        .env("AGISTACK_WORKSPACE_REVISION", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let params = json!({"name":"lsp","arguments":{"operation":"goToDefinition","file_path":"demo.ts","line":2,"character":17},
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

#[test]
fn mixed_project_starts_only_the_selected_server_and_reports_missing_executable() {
    let root = std::env::temp_dir().join(format!(
        "agistack-lsp-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&root).unwrap();
    let root = root.canonicalize().unwrap();
    fs::write(root.join("Cargo.toml"), "[package]").unwrap();
    fs::write(root.join("package.json"), "{}").unwrap();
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
    std::os::unix::fs::symlink(python, root.join("python3")).unwrap();
    let ts = root.join("typescript-language-server");
    let rust = root.join("rust-analyzer");
    fs::write(&ts, include_str!("definition.py")).unwrap();
    fs::write(&rust, "#!/bin/sh\n: > rust-started\nexit 1\n").unwrap();
    for exe in [&ts, &rust] {
        fs::set_permissions(exe, fs::Permissions::from_mode(0o700)).unwrap();
    }
    for args in [
        ["--language", "typescript"],
        ["--command", ts.to_str().unwrap()],
    ] {
        let result = query(&root, &args);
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
    fs::set_permissions(&ts, fs::Permissions::from_mode(0o600)).unwrap();
    let unavailable = query(&root, &["--language", "typescript"]);
    assert_eq!(
        unavailable[0]["_meta"]["agistack/program"]["state"],
        "missing_program"
    );
    assert_eq!(unavailable[1]["tools"], json!([]));
    assert!(!root.join("rust-started").exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn auto_routes_polyglot_workspace_by_file_extension() {
    let root = std::env::temp_dir().join(format!(
        "agistack-lsp-polyglot-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&root).unwrap();
    let root = root.canonicalize().unwrap();
    fs::write(root.join("Cargo.toml"), "[package]").unwrap();
    fs::write(root.join("package.json"), "{}").unwrap();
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
    std::os::unix::fs::symlink(python, root.join("python3")).unwrap();
    let ts = root.join("typescript-language-server");
    let rust = root.join("rust-analyzer");
    fs::write(&ts, include_str!("definition.py")).unwrap();
    fs::write(&rust, "#!/bin/sh\n: > rust-started\nexit 1\n").unwrap();
    for exe in [&ts, &rust] {
        fs::set_permissions(exe, fs::Permissions::from_mode(0o700)).unwrap();
    }
    // No --language or --command: workspace discovery defaults to rust-analyzer,
    // but calling goToDefinition on demo.ts must auto-route to typescript-language-server.
    let result = query(&root, &[]);
    assert_eq!(result[2]["isError"], false, "{:?}", result[2]);
    let positions: Value =
        serde_json::from_str(result[2]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        positions[0]["range"]["start"],
        json!({"line":0,"character":9})
    );
    assert!(!root.join("rust-started").exists());
    fs::remove_dir_all(root).unwrap();
}
