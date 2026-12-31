use super::*;
use agistack_runtime::{
    DeclaredPermission, PluginManifestV2, PluginRuntimeKind, ScopedHostApi, ZeroPrivilegePlugin,
};
use async_trait::async_trait;

struct TestFsPlugin {
    manifest: PluginManifestV2,
    api_slot: Arc<Mutex<Option<ScopedHostApi>>>,
}

#[async_trait]
impl ZeroPrivilegePlugin for TestFsPlugin {
    fn manifest(&self) -> PluginManifestV2 {
        self.manifest.clone()
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        *self.api_slot.lock().unwrap() = Some(host.clone());
        Ok(())
    }
}

fn fs_plugin_manifest() -> PluginManifestV2 {
    let mut m = PluginManifestV2::new("demo.fs", "Demo FS", "0.1.0", PluginRuntimeKind::WasmModule);
    m.schema_version = agistack_runtime::PLUGIN_SCHEMA_VERSION_V2_1.into();
    m.runtime.entry = Some("backend/plugin.wasm".into());
    m.permissions.required = vec![CAP_WORKSPACE_FS.to_owned()];
    m.permissions.declares.push(DeclaredPermission {
        id: "demo.fs:write".into(),
        description: "write workspace files".into(),
        default_roles: vec!["admin".into()],
    });
    m
}

async fn mount_fs_plugin(kernel: &HostKernel) -> ScopedHostApi {
    let api_slot = Arc::new(Mutex::new(None));
    let plugin = Arc::new(TestFsPlugin {
        manifest: fs_plugin_manifest(),
        api_slot: Arc::clone(&api_slot),
    });
    kernel.mount_plugin(plugin, None, None).await.unwrap();
    let api = api_slot.lock().unwrap().clone().unwrap();
    api
}

#[tokio::test]
async fn cloud_user_home_returns_empty_and_non_superadmin_writes_are_denied() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();

    let kernel = HostKernel::new("cloud");
    register(&kernel, ws.clone(), None).unwrap();
    let api = mount_fs_plugin(&kernel).await;

    let member = PrincipalContext {
        tenant_id: "tenant-a".into(),
        user_id: "user-1".into(),
        email: "u1@example.com".into(),
        role: "member".into(),
        permissions: BTreeSet::from(["demo.fs:write".to_owned()]),
        auth_method: "bearer".into(),
    };
    let superadmin = PrincipalContext {
        tenant_id: "tenant-a".into(),
        user_id: "root-1".into(),
        email: "root@example.com".into(),
        role: "superadmin".into(),
        permissions: BTreeSet::from(["*".to_owned()]),
        auth_method: "bearer".into(),
    };

    // user_home unconditionally returns [] on Cloud.
    let home_roots = api
        .events_request(
            &superadmin,
            HOST_WORKSPACE_FS,
            json!({ "op": "roots", "scope": "user_home" }),
        )
        .await
        .unwrap();
    assert_eq!(home_roots["roots"].as_array().unwrap().len(), 0);
    assert_eq!(home_roots["is_cloud"], true);

    let home_read = api
        .events_request(
            &superadmin,
            HOST_WORKSPACE_FS,
            json!({ "op": "read_text", "scope": "user_home", "rel_path": ".agents/skills/a/SKILL.md" }),
        )
        .await
        .unwrap();
    assert_eq!(home_read["exists"], false);

    // Non-superadmin write on Cloud is denied fail-closed.
    let write_denied = api
        .events_request(
            &member,
            HOST_WORKSPACE_FS,
            json!({
                "op": "write_atomic",
                "scope": "active_workspace",
                "rel_path": ".agents/skills/demo/SKILL.md",
                "content": "# hi",
                "create_dirs": true,
                "required_permission": "demo.fs:write"
            }),
        )
        .await;
    assert!(matches!(
        write_denied,
        Err(RuntimeError::PermissionDenied { .. })
    ));

    // Superadmin write on Cloud succeeds.
    let write_ok = api
        .events_request(
            &superadmin,
            HOST_WORKSPACE_FS,
            json!({
                "op": "write_atomic",
                "scope": "active_workspace",
                "rel_path": ".agents/skills/demo/SKILL.md",
                "content": "# hi",
                "create_dirs": true,
                "required_permission": "demo.fs:write"
            }),
        )
        .await
        .unwrap();
    assert_eq!(write_ok["status"], 200);
    assert!(ws.join(".agents/skills/demo/SKILL.md").is_file());
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_escape_rejected_and_canonical_dedup_within_root_supported() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("workspace");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(ws.join("AGENTS.md"), "# agents rule\n").unwrap();
    std::fs::write(outside.join("secret.txt"), "top-secret").unwrap();
    symlink(ws.join("AGENTS.md"), ws.join("CLAUDE.md")).unwrap();
    symlink(outside.join("secret.txt"), ws.join("escape.txt")).unwrap();

    let kernel = HostKernel::new("desktop");
    register(&kernel, ws.clone(), None).unwrap();
    let api = mount_fs_plugin(&kernel).await;
    let owner = PrincipalContext::local_desktop();

    // Symlink escaping root is rejected under both policies.
    for policy in ["reject", "canonical_dedup_within_root"] {
        let res = api
            .events_request(
                &owner,
                HOST_WORKSPACE_FS,
                json!({
                    "op": "read_text",
                    "scope": "active_workspace",
                    "rel_path": "escape.txt",
                    "symlink_policy": policy
                }),
            )
            .await;
        assert!(matches!(res, Err(RuntimeError::PermissionDenied { .. })));
    }

    // In-root symlink CLAUDE.md -> AGENTS.md is rejected under "reject"...
    let rej = api
        .events_request(
            &owner,
            HOST_WORKSPACE_FS,
            json!({
                "op": "read_text",
                "scope": "active_workspace",
                "rel_path": "CLAUDE.md",
                "symlink_policy": "reject"
            }),
        )
        .await;
    assert!(matches!(rej, Err(RuntimeError::PermissionDenied { .. })));

    // ...and deduplicated via identical canonical_key under "canonical_dedup_within_root".
    let agents = api
        .events_request(
            &owner,
            HOST_WORKSPACE_FS,
            json!({
                "op": "read_text",
                "scope": "active_workspace",
                "rel_path": "AGENTS.md",
                "symlink_policy": "canonical_dedup_within_root"
            }),
        )
        .await
        .unwrap();
    let claude = api
        .events_request(
            &owner,
            HOST_WORKSPACE_FS,
            json!({
                "op": "read_text",
                "scope": "active_workspace",
                "rel_path": "CLAUDE.md",
                "symlink_policy": "canonical_dedup_within_root"
            }),
        )
        .await
        .unwrap();
    assert_eq!(agents["exists"], true);
    assert_eq!(claude["exists"], true);
    assert_eq!(agents["canonical_key"], claude["canonical_key"]);
    assert_eq!(claude["content"], "# agents rule\n");
}

#[tokio::test]
async fn write_atomic_cas_and_fingerprint_diff_detect_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();

    let kernel = HostKernel::new("desktop");
    register(&kernel, ws.clone(), None).unwrap();
    let api = mount_fs_plugin(&kernel).await;
    let owner = PrincipalContext::local_desktop();

    let roots = api
        .events_request(
            &owner,
            HOST_WORKSPACE_FS,
            json!({ "op": "roots", "scope": "active_workspace" }),
        )
        .await
        .unwrap();
    let token = roots["roots"][0]["workspace_token"]
        .as_str()
        .unwrap()
        .to_owned();

    // Wrong workspace token returns 409 conflict.
    let bad_tok = api
        .events_request(
            &owner,
            HOST_WORKSPACE_FS,
            json!({
                "op": "write_atomic",
                "scope": "active_workspace",
                "rel_path": ".agents/skills/demo/SKILL.md",
                "content": "v1",
                "expected_workspace_token": "wrong-token",
                "create_dirs": true,
                "required_permission": "demo.fs:write"
            }),
        )
        .await
        .unwrap();
    assert_eq!(bad_tok["status"], 409);

    // First fingerprint pass initializes without claiming changed.
    let fp1 = api
        .events_request(
            &owner,
            HOST_WORKSPACE_FS,
            json!({
                "op": "fingerprint_diff",
                "watcher_id": "skills",
                "scopes": ["active_workspace"],
                "dirs": [".agents/skills"]
            }),
        )
        .await
        .unwrap();
    assert_eq!(fp1["initialized"], true);
    assert_eq!(fp1["changed"], false);

    // Create new file with valid token -> written + file_version.
    let created = api
        .events_request(
            &owner,
            HOST_WORKSPACE_FS,
            json!({
                "op": "write_atomic",
                "scope": "active_workspace",
                "rel_path": ".agents/skills/demo/SKILL.md",
                "content": "v1",
                "expected_workspace_token": token,
                "create_dirs": true,
                "required_permission": "demo.fs:write"
            }),
        )
        .await
        .unwrap();
    assert_eq!(created["status"], 200);
    let v1 = created["file_version"].as_str().unwrap().to_owned();

    // Creating again without expected_file_version conflicts (409).
    let dup = api
        .events_request(
            &owner,
            HOST_WORKSPACE_FS,
            json!({
                "op": "write_atomic",
                "scope": "active_workspace",
                "rel_path": ".agents/skills/demo/SKILL.md",
                "content": "v2",
                "create_dirs": true,
                "required_permission": "demo.fs:write"
            }),
        )
        .await
        .unwrap();
    assert_eq!(dup["status"], 409);

    // Wrong expected_file_version conflicts (409).
    let stale = api
        .events_request(
            &owner,
            HOST_WORKSPACE_FS,
            json!({
                "op": "write_atomic",
                "scope": "active_workspace",
                "rel_path": ".agents/skills/demo/SKILL.md",
                "content": "v2",
                "expected_file_version": "0000",
                "create_dirs": true,
                "required_permission": "demo.fs:write"
            }),
        )
        .await
        .unwrap();
    assert_eq!(stale["status"], 409);

    // Matching expected_file_version succeeds.
    let updated = api
        .events_request(
            &owner,
            HOST_WORKSPACE_FS,
            json!({
                "op": "write_atomic",
                "scope": "active_workspace",
                "rel_path": ".agents/skills/demo/SKILL.md",
                "content": "v2-updated",
                "expected_file_version": v1,
                "create_dirs": true,
                "required_permission": "demo.fs:write"
            }),
        )
        .await
        .unwrap();
    assert_eq!(updated["status"], 200);

    // Fingerprint diff now detects the newly created skill file, then stabilizes.
    let fp2 = api
        .events_request(
            &owner,
            HOST_WORKSPACE_FS,
            json!({
                "op": "fingerprint_diff",
                "watcher_id": "skills",
                "scopes": ["active_workspace"],
                "dirs": [".agents/skills"]
            }),
        )
        .await
        .unwrap();
    assert_eq!(fp2["changed"], true);
    assert_eq!(fp2["file_count"], 1);

    let fp3 = api
        .events_request(
            &owner,
            HOST_WORKSPACE_FS,
            json!({
                "op": "fingerprint_diff",
                "watcher_id": "skills",
                "scopes": ["active_workspace"],
                "dirs": [".agents/skills"]
            }),
        )
        .await
        .unwrap();
    assert_eq!(fp3["changed"], false);
}

#[tokio::test]
async fn write_atomic_requires_permission_and_managed_dir_and_caps_watchers() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();

    let kernel = HostKernel::new("desktop");
    register(&kernel, ws.clone(), None).unwrap();
    let api = mount_fs_plugin(&kernel).await;
    let owner = PrincipalContext::local_desktop();

    // Omitting required_permission is denied fail-closed.
    let no_perm = api
        .events_request(
            &owner,
            HOST_WORKSPACE_FS,
            json!({
                "op": "write_atomic",
                "scope": "active_workspace",
                "rel_path": ".agents/skills/demo/SKILL.md",
                "content": "v1",
                "create_dirs": true
            }),
        )
        .await;
    assert!(matches!(
        no_perm,
        Err(RuntimeError::PermissionDenied { .. })
    ));

    // Writing outside managed plugin subdirectories (e.g. .git/hooks) returns 403.
    let git_hook = api
        .events_request(
            &owner,
            HOST_WORKSPACE_FS,
            json!({
                "op": "write_atomic",
                "scope": "active_workspace",
                "rel_path": ".git/hooks/pre-commit",
                "content": "#!/bin/sh\necho pwn\n",
                "create_dirs": true,
                "required_permission": "demo.fs:write"
            }),
        )
        .await
        .unwrap();
    assert_eq!(git_hook["status"], 403);
    assert!(!ws.join(".git/hooks/pre-commit").exists());

    // Watcher table caps distinct watcher_ids at 16 per plugin activation.
    for i in 0..16 {
        api.events_request(
            &owner,
            HOST_WORKSPACE_FS,
            json!({
                "op": "fingerprint_diff",
                "watcher_id": format!("w-{i}"),
                "scopes": ["active_workspace"],
                "dirs": [".agents/skills"]
            }),
        )
        .await
        .unwrap();
    }
    let overflow = api
        .events_request(
            &owner,
            HOST_WORKSPACE_FS,
            json!({
                "op": "fingerprint_diff",
                "watcher_id": "w-overflow",
                "scopes": ["active_workspace"],
                "dirs": [".agents/skills"]
            }),
        )
        .await;
    assert!(overflow.is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn cloud_check_roots_rejects_non_superadmin_and_fingerprint_ignores_symlinks() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("workspace");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(ws.join(".agents/skills")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.md"), "do-not-fingerprint").unwrap();
    symlink(&outside, ws.join(".agents/skills/linked")).unwrap();

    let kernel = HostKernel::new("cloud");
    register(&kernel, ws.clone(), None).unwrap();
    let api = mount_fs_plugin(&kernel).await;

    let member = PrincipalContext {
        tenant_id: "tenant-a".into(),
        user_id: "user-1".into(),
        email: "u1@example.com".into(),
        role: "member".into(),
        permissions: BTreeSet::new(),
        auth_method: "bearer".into(),
    };
    let superadmin = PrincipalContext {
        tenant_id: "tenant-a".into(),
        user_id: "root-1".into(),
        email: "root@example.com".into(),
        role: "superadmin".into(),
        permissions: BTreeSet::from(["*".to_owned()]),
        auth_method: "bearer".into(),
    };

    // Non-superadmin check_roots is rejected on Cloud without touching the filesystem.
    let denied = api
        .events_request(
            &member,
            HOST_WORKSPACE_FS,
            json!({
                "op": "roots",
                "scope": "active_workspace",
                "check_roots": [outside.to_string_lossy()]
            }),
        )
        .await;
    assert!(matches!(denied, Err(RuntimeError::PermissionDenied { .. })));

    // Superadmin receives uniform false for non-matching or non-existent paths (no path oracle).
    let miss = api
        .events_request(
            &superadmin,
            HOST_WORKSPACE_FS,
            json!({
                "op": "roots",
                "scope": "active_workspace",
                "check_roots": [tmp.path().join("does-not-exist").to_string_lossy()]
            }),
        )
        .await
        .unwrap();
    assert_eq!(miss["check_roots_match_active"], false);

    // Fingerprint walk never traverses symlinked directories outside workspace root.
    let fp = api
        .events_request(
            &superadmin,
            HOST_WORKSPACE_FS,
            json!({
                "op": "fingerprint_diff",
                "watcher_id": "symlink-check",
                "scopes": ["active_workspace"],
                "dirs": [".agents/skills"]
            }),
        )
        .await
        .unwrap();
    assert_eq!(fp["file_count"], 0);
}

#[tokio::test]
async fn session_call_scope_requires_host_attested_turn_context() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let ws_canon = ws.canonicalize().unwrap();

    let kernel = HostKernel::new("desktop");
    register(&kernel, ws_canon.clone(), None).unwrap();
    let api = mount_fs_plugin(&kernel).await;
    let owner = PrincipalContext::local_desktop();

    // Without active Host-attested TurnWorkspaceContext, session_call fails closed.
    let denied = api
        .events_request(
            &owner,
            HOST_WORKSPACE_FS,
            json!({ "op": "roots", "scope": "session_call" }),
        )
        .await;
    assert!(matches!(denied, Err(RuntimeError::PermissionDenied { .. })));

    // With Host-attested TurnWorkspaceContext, session_call resolves the bound workspace.
    let ctx = agistack_harness::event_bridge::TurnWorkspaceContext {
        session_id: "sess-1".into(),
        workspace_root: Some(ws_canon.clone()),
        workspace_snapshot: None,
        binding: None,
        origin_topic: "prompt.assemble".into(),
    };
    let ok = agistack_harness::event_bridge::with_turn_context(
        ctx,
        api.events_request(
            &owner,
            HOST_WORKSPACE_FS,
            json!({ "op": "roots", "scope": "session_call" }),
        ),
    )
    .await
    .unwrap();
    let roots = ok["roots"].as_array().unwrap();
    assert_eq!(roots.len(), 1);
    assert_eq!(
        roots[0]["display_path"].as_str().unwrap(),
        ws_canon.to_string_lossy()
    );
}

#[tokio::test]
async fn read_text_batch_handles_utf8_errors_budget_pagination_and_rejects_traversal() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("workspace");
    let rules = ws.join(".agistack/rules");
    std::fs::create_dir_all(&rules).unwrap();
    std::fs::write(rules.join("ok.md"), "Rule OK").unwrap();
    std::fs::write(rules.join("broken.md"), [0xffu8, 0xfe]).unwrap();
    std::fs::write(rules.join("big1.md"), "a".repeat(220 * 1024)).unwrap();
    std::fs::write(rules.join("big2.md"), "b".repeat(220 * 1024)).unwrap();

    let kernel = HostKernel::new("desktop");
    register(&kernel, ws.canonicalize().unwrap(), None).unwrap();
    let api = mount_fs_plugin(&kernel).await;
    let owner = PrincipalContext::local_desktop();

    // Traversal in any entry fails closed.
    let err = api
        .events_request(
            &owner,
            HOST_WORKSPACE_FS,
            json!({
                "op": "read_text_batch",
                "scope": "active_workspace",
                "rel_paths": [".agistack/rules/ok.md", "../escape.md"],
            }),
        )
        .await;
    assert!(err.is_err());

    // Batch returns ok, missing, and read_error entries cleanly in one round-trip.
    let reply = api
        .events_request(
            &owner,
            HOST_WORKSPACE_FS,
            json!({
                "op": "read_text_batch",
                "scope": "active_workspace",
                "rel_paths": [
                    ".agistack/rules/ok.md",
                    ".agistack/rules/missing.md",
                    ".agistack/rules/broken.md"
                ],
                "max_bytes": 32768,
                "truncate": true,
            }),
        )
        .await
        .unwrap();
    assert_eq!(reply["next_index"], 3);
    let results = reply["results"].as_array().unwrap();
    assert_eq!(results.len(), 3);
    assert_eq!(results[0]["exists"], true);
    assert_eq!(results[0]["content"], "Rule OK");
    assert_eq!(results[1]["exists"], false);
    assert_eq!(results[2]["exists"], true);
    assert_eq!(results[2]["read_error"], true);

    // Cumulative response budget splits large batches via next_index without exceeding 1 MiB.
    let paged = api
        .events_request(
            &owner,
            HOST_WORKSPACE_FS,
            json!({
                "op": "read_text_batch",
                "scope": "active_workspace",
                "rel_paths": [".agistack/rules/big1.md", ".agistack/rules/big2.md"],
            }),
        )
        .await
        .unwrap();
    assert_eq!(paged["next_index"], 1);
    assert_eq!(paged["results"].as_array().unwrap().len(), 1);
    assert_eq!(
        paged["results"][0]["content"].as_str().unwrap().len(),
        220 * 1024
    );
}
