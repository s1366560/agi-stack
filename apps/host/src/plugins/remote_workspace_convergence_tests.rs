//! End-to-end Zero-Privilege `HostKernel` verification for RFC 0002 Stage 4 tool convergence:
//! - `agistack.tools-workspace`: `patch` and `worktree` route strictly through `sandbox_fs` /
//!   `sandbox_exec` when `remote_fs_enabled == true` (zero reads/writes on Host Pod `--workspace`).
//! - `agistack.deliverables`: `present_deliverable` reads workspace files via `sandbox_fs` when
//!   `remote_fs_enabled == true` without touching Host Pod local files.
//! - `agistack.skills-rules`: discovers `AGENTS.md`, `.agistack/rules/*.md`, and
//!   `.agistack/skills/*/SKILL.md` via read-only `sandbox_fs` when `remote_fs_enabled == true`
//!   without leaking Host Pod local `--workspace` rules or skills.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agistack_agent_runtime_contracts::{tool_invoke_topic, TOPIC_PROMPT_ASSEMBLE};
use agistack_core::SandboxMode;
use agistack_deliverables::{DeliverablesFactory, FixedWorkspaceReview, PRESENT_DELIVERABLE_TOOL};
use agistack_dev_workspace_contracts::{RevertFileRequest, ReviewResponse};
use agistack_harness::event_contracts::TOPIC_AGENT_PRE_STEP;
use agistack_runtime::{
    EventEnvelope, HostKernel, PluginFactory, PluginManifestV2, PluginRuntimeKind,
    PrincipalContext, RuntimeError, RuntimeResult, SandboxExecRequest, SandboxExecResult,
    SandboxFsEntry, SandboxFsOp, SandboxFsRequest, SandboxFsResult, ScopePath, ScopedHostApi,
    ScopedSandboxPort, ZeroPrivilegePlugin,
};
use agistack_skills_rules_plugin::SkillsRulesFactory;
use agistack_tools_workspace::WorkspaceToolsFactory;
use async_trait::async_trait;
use base64::Engine;
use serde_json::{json, Value};

use super::workspace_sync::WorkspaceAdapter;

struct RecordingRemoteSandbox {
    remote_fs: bool,
    files: Mutex<HashMap<String, Vec<u8>>>,
    dirs: Mutex<HashMap<String, Vec<SandboxFsEntry>>>,
    execs: Mutex<Vec<SandboxExecRequest>>,
}

impl RecordingRemoteSandbox {
    fn new(remote_fs: bool) -> Self {
        Self {
            remote_fs,
            files: Mutex::new(HashMap::new()),
            dirs: Mutex::new(HashMap::new()),
            execs: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl ScopedSandboxPort for RecordingRemoteSandbox {
    async fn exec(
        &self,
        _principal: &PrincipalContext,
        _plugin_id: &str,
        request: SandboxExecRequest,
    ) -> RuntimeResult<SandboxExecResult> {
        self.execs.lock().unwrap().push(request);
        Ok(SandboxExecResult {
            exit_code: 0,
            stdout: "worktree /workspace\nHEAD 1234567\nbranch refs/heads/main\n".into(),
            backend: Some("cubesandbox".into()),
            ..Default::default()
        })
    }

    async fn fs_op(
        &self,
        _principal: &PrincipalContext,
        _plugin_id: &str,
        request: SandboxFsRequest,
    ) -> RuntimeResult<SandboxFsResult> {
        match request.op {
            SandboxFsOp::ReadFile => match self.files.lock().unwrap().get(&request.path) {
                Some(bytes) => Ok(SandboxFsResult {
                    ok: true,
                    exists: true,
                    size_bytes: bytes.len() as u64,
                    content_base64: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
                    ..Default::default()
                }),
                None => Ok(SandboxFsResult {
                    ok: false,
                    exists: false,
                    error: Some(format!("missing: {}", request.path)),
                    ..Default::default()
                }),
            },
            SandboxFsOp::WriteFile => {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(request.content_base64.as_deref().unwrap_or(""))
                    .map_err(|e| RuntimeError::Other(e.to_string()))?;
                let len = bytes.len() as u64;
                self.files.lock().unwrap().insert(request.path, bytes);
                Ok(SandboxFsResult {
                    ok: true,
                    exists: true,
                    size_bytes: len,
                    ..Default::default()
                })
            }
            SandboxFsOp::ListDir => match self.dirs.lock().unwrap().get(&request.path) {
                Some(entries) => Ok(SandboxFsResult {
                    ok: true,
                    exists: true,
                    is_dir: true,
                    entries: entries.clone(),
                    ..Default::default()
                }),
                None => Ok(SandboxFsResult {
                    ok: false,
                    exists: false,
                    error: Some("missing dir".into()),
                    ..Default::default()
                }),
            },
            _ => Ok(SandboxFsResult::default()),
        }
    }

    fn uses_remote_fs(&self, _session_id: Option<&str>) -> bool {
        self.remote_fs
    }
}

struct DummyReview;

#[async_trait]
impl FixedWorkspaceReview for DummyReview {
    async fn review(
        &self,
        _host: &ScopedHostApi,
        _principal: &PrincipalContext,
        _file: Option<RevertFileRequest>,
    ) -> ReviewResponse {
        ReviewResponse::Unavailable
    }
}

struct AgentRuntimeCapabilityStub;

#[async_trait]
impl ZeroPrivilegePlugin for AgentRuntimeCapabilityStub {
    fn manifest(&self) -> PluginManifestV2 {
        let mut m = PluginManifestV2::new(
            "test.agent-runtime-stub",
            "Agent Runtime Stub",
            "1.0.0",
            PluginRuntimeKind::NativeModule,
        );
        m.provides = vec!["capability:agent-runtime".into()];
        m.permissions
            .required
            .push("event:handle:agent.command.authorize".into());
        m
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        host.events_handle(
            "agent.command.authorize",
            Arc::new(|env| Box::pin(async move { Ok(env.payload) })),
        )
    }
}

#[tokio::test]
async fn tools_workspace_patch_and_worktree_converge_on_remote_sandbox_without_touching_host_fs() {
    let host_ws = tempfile::tempdir().unwrap();
    let host_file = host_ws.path().join("src/app.rs");
    std::fs::create_dir_all(host_file.parent().unwrap()).unwrap();
    std::fs::write(&host_file, "HOST_POD_SENTINEL\n").unwrap();

    let sandbox = Arc::new(RecordingRemoteSandbox::new(true));
    sandbox.files.lock().unwrap().insert(
        "src/app.rs".into(),
        b"fn main() {\n    println!(\"old\");\n}\n".to_vec(),
    );

    let kernel = HostKernel::new("cloud");
    kernel.attach_sandbox_port(Arc::clone(&sandbox) as Arc<dyn ScopedSandboxPort>);
    let factory = WorkspaceToolsFactory::new(
        Arc::new(WorkspaceAdapter),
        host_ws.path().to_path_buf(),
        "cubesandbox".to_string(),
        SandboxMode::WorkspaceWrite,
        false,
        30_000,
        "agistack/execd:latest".to_string(),
    )
    .with_enforce_docker(true);
    kernel
        .mount_plugin(factory.build(), None, None)
        .await
        .unwrap();
    let principal = PrincipalContext::system();

    // 1. `patch` runs through remote sandbox_fs and NEVER modifies Host Pod `--workspace`.
    let patch_resp = kernel
        .events()
        .request(EventEnvelope::new(
            tool_invoke_topic("patch"),
            "host",
            &principal,
            json!({
                "session_id": "sess-remote-1",
                "arguments": {
                    "path": "src/app.rs",
                    "unified_diff": "@@ -1,3 +1,3 @@\n fn main() {\n-    println!(\"old\");\n+    println!(\"new\");\n }\n"
                }
            }),
        ))
        .await
        .unwrap();
    let out: Value = serde_json::from_str(patch_resp["output"].as_str().unwrap()).unwrap();
    assert_eq!(out["added_lines"], 1);
    assert_eq!(out["removed_lines"], 1);
    assert_eq!(out["sandbox"], true);
    assert_eq!(
        String::from_utf8(sandbox.files.lock().unwrap()["src/app.rs"].clone()).unwrap(),
        "fn main() {\n    println!(\"new\");\n}\n"
    );
    assert_eq!(
        std::fs::read_to_string(&host_file).unwrap(),
        "HOST_POD_SENTINEL\n"
    );

    // Path traversal is rejected fail-closed.
    assert!(kernel
        .events()
        .request(EventEnvelope::new(
            tool_invoke_topic("patch"),
            "host",
            &principal,
            json!({
                "session_id": "sess-remote-1",
                "arguments": {
                    "path": "../escape.rs",
                    "unified_diff": "@@ -1,1 +1,1 @@\n-a\n+b\n"
                }
            }),
        ))
        .await
        .is_err());

    // 2. `worktree` executes hardened git strictly inside remote `/workspace` via sandbox_exec.
    let wt_resp = kernel
        .events()
        .request(EventEnvelope::new(
            tool_invoke_topic("worktree"),
            "host",
            &principal,
            json!({
                "session_id": "sess-remote-1",
                "arguments": { "action": "add", "path": ".worktrees/feat-1", "branch": "feat-1" }
            }),
        ))
        .await
        .unwrap();
    let wt_out: Value = serde_json::from_str(wt_resp["output"].as_str().unwrap()).unwrap();
    assert_eq!(wt_out["action"], "add");
    assert_eq!(wt_out["sandbox"], true);

    let execs = sandbox.execs.lock().unwrap();
    assert_eq!(execs.len(), 1);
    assert_eq!(execs[0].command, "git");
    assert_eq!(execs[0].cwd.as_deref(), Some("/workspace"));
    assert_eq!(execs[0].session_id.as_deref(), Some("sess-remote-1"));
    let sep_pos = execs[0]
        .args
        .iter()
        .position(|a| a == "--")
        .expect("git worktree add must include '--' option terminator before target path");
    assert_eq!(
        execs[0].args.get(sep_pos + 1).map(String::as_str),
        Some("/workspace/.worktrees/feat-1")
    );
}

#[tokio::test]
async fn deliverables_present_deliverable_reads_remote_workspace_via_sandbox_fs() {
    let sandbox = Arc::new(RecordingRemoteSandbox::new(true));
    sandbox.files.lock().unwrap().insert(
        "reports/summary.md".into(),
        b"# Remote Summary\nAll remote checks passed.\n".to_vec(),
    );

    let kernel = HostKernel::new("cloud");
    kernel.attach_sandbox_port(sandbox);
    kernel
        .mount_plugin(Arc::new(AgentRuntimeCapabilityStub), None, None)
        .await
        .unwrap();
    let factory = DeliverablesFactory::new(None, Arc::new(DummyReview));
    kernel
        .mount_plugin(factory.build(), None, None)
        .await
        .unwrap();
    let principal = PrincipalContext::system();

    let resp = kernel
        .events()
        .request(EventEnvelope::new(
            tool_invoke_topic(PRESENT_DELIVERABLE_TOOL),
            "host",
            &principal,
            json!({
                "session_id": "sess-deliv-1",
                "arguments": {
                    "title": "Cloud Report",
                    "kind": "file_ref",
                    "content": "",
                    "path": "reports/summary.md"
                }
            }),
        ))
        .await
        .unwrap();
    let item: Value = serde_json::from_str(resp["output"].as_str().unwrap()).unwrap();
    assert_eq!(item["title"], "Cloud Report");
    assert_eq!(item["path"], "reports/summary.md");
    assert_eq!(
        item["content"],
        "# Remote Summary\nAll remote checks passed.\n"
    );

    // Path traversal fails closed.
    assert!(kernel
        .events()
        .request(EventEnvelope::new(
            tool_invoke_topic(PRESENT_DELIVERABLE_TOOL),
            "host",
            &principal,
            json!({
                "session_id": "sess-deliv-1",
                "arguments": {
                    "title": "Escape",
                    "kind": "file_ref",
                    "content": "",
                    "path": "../../etc/passwd"
                }
            }),
        ))
        .await
        .is_err());
}

#[tokio::test]
async fn deliverables_production_wasm_guest_reads_remote_workspace_and_exposes_optional_schema() {
    let sandbox = Arc::new(RecordingRemoteSandbox::new(true));
    sandbox.files.lock().unwrap().insert(
        "reports/prod-wasm.md".into(),
        b"# Production Wasm Guest Report\nLoaded strictly from remote /workspace.\n".to_vec(),
    );

    let kernel = HostKernel::new("cloud");
    kernel.attach_storage_port(Arc::new(agistack_runtime::InMemoryScopedStorage::new()));
    kernel.attach_sandbox_port(sandbox);
    kernel
        .mount_plugin(Arc::new(AgentRuntimeCapabilityStub), None, None)
        .await
        .unwrap();
    // Mount the production DeliverablesGuest factory (`DeliverablesWasmFactory`), NOT the native test stub!
    let wasm_factory = agistack_deliverables::DeliverablesWasmFactory;
    kernel
        .mount_plugin(wasm_factory.build(), None, None)
        .await
        .unwrap();
    let principal = PrincipalContext::system();

    // 1. Verify production tool_schema advertises optional path-backed reads cleanly.
    let catalog = kernel
        .events()
        .run_intercept_resilient_in(
            &ScopePath::Global,
            EventEnvelope::new(
                agistack_agent_runtime_contracts::TOPIC_TOOLS_CATALOG,
                "host",
                &principal,
                json!({ "tools": [] }),
            ),
            Arc::new(|env: EventEnvelope| Box::pin(async move { Ok(env.payload) })),
        )
        .await
        .unwrap();
    let tool = catalog["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == PRESENT_DELIVERABLE_TOOL)
        .expect("present_deliverable must be advertised in tools.catalog");
    let required: Vec<&str> = tool["input_schema"]["required"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(required, vec!["title", "kind"]);
    assert!(tool["input_schema"]["properties"]["read_from_workspace"].is_object());

    // 2. Invoke present_deliverable with omitted `content` and remote `path` -> reads remote /workspace!
    let resp = kernel
        .events()
        .request(EventEnvelope::new(
            tool_invoke_topic(PRESENT_DELIVERABLE_TOOL),
            "host",
            &principal,
            json!({
                "session_id": "sess-prod-wasm-1",
                "call_id": "call-remote-1",
                "arguments": {
                    "title": "Prod Cloud Report",
                    "kind": "file_ref",
                    "path": "/workspace/reports/prod-wasm.md"
                }
            }),
        ))
        .await
        .unwrap();
    let item: Value = serde_json::from_str(resp["output"].as_str().unwrap()).unwrap();
    assert_eq!(item["title"], "Prod Cloud Report");
    assert_eq!(
        item["content"],
        "# Production Wasm Guest Report\nLoaded strictly from remote /workspace.\n"
    );

    // 3. Traversal fails closed in production DeliverablesGuest.
    assert!(kernel
        .events()
        .request(EventEnvelope::new(
            tool_invoke_topic(PRESENT_DELIVERABLE_TOOL),
            "host",
            &principal,
            json!({
                "session_id": "sess-prod-wasm-1",
                "call_id": "call-remote-escape",
                "arguments": {
                    "title": "Escape",
                    "kind": "file_ref",
                    "path": "../../etc/passwd"
                }
            }),
        ))
        .await
        .is_err());
}

#[tokio::test]
async fn skills_rules_discovers_remote_rules_and_skills_without_leaking_host_pod_workspace() {
    let host_ws = tempfile::tempdir().unwrap();
    std::fs::write(
        host_ws.path().join("AGENTS.md"),
        "HOST_POD_LOCAL_RULE_DO_NOT_LEAK\n",
    )
    .unwrap();
    std::fs::create_dir_all(host_ws.path().join(".agistack/skills/local-only")).unwrap();
    std::fs::write(
        host_ws.path().join(".agistack/skills/local-only/SKILL.md"),
        "---\nname: local-only\ndescription: Host pod local skill\n---\nNever leak.\n",
    )
    .unwrap();

    let sandbox = Arc::new(RecordingRemoteSandbox::new(true));
    {
        let mut files = sandbox.files.lock().unwrap();
        files.insert(
            "AGENTS.md".into(),
            b"# Remote Agents Guide\nRemote rule body.\n".to_vec(),
        );
        files.insert(
            "CLAUDE.md".into(),
            b"# Remote Agents Guide\nRemote rule body.\n".to_vec(),
        );
        files.insert(
            ".agistack/rules/01-security.md".into(),
            b"# Security Rule\nNever store tokens in PG.\n".to_vec(),
        );
        files.insert(
            ".agistack/skills/deploy-check/SKILL.md".into(),
            b"---\nname: deploy-check\ndescription: Verify release readiness\n---\nRun remote deploy gate.\n"
                .to_vec(),
        );
    }
    {
        let mut dirs = sandbox.dirs.lock().unwrap();
        dirs.insert(
            ".agistack/rules".into(),
            vec![SandboxFsEntry {
                name: "01-security.md".into(),
                path: ".agistack/rules/01-security.md".into(),
                is_dir: false,
                size_bytes: 42,
                ..Default::default()
            }],
        );
        dirs.insert(
            ".agistack/skills".into(),
            vec![SandboxFsEntry {
                name: "deploy-check".into(),
                path: ".agistack/skills/deploy-check".into(),
                is_dir: true,
                size_bytes: 0,
                ..Default::default()
            }],
        );
    }

    let kernel = HostKernel::new("cloud");
    kernel.attach_sandbox_port(sandbox);

    let factory = SkillsRulesFactory::new(host_ws.path().to_path_buf(), Arc::new(WorkspaceAdapter));
    kernel
        .mount_plugin(factory.build(), None, None)
        .await
        .unwrap();
    let principal = PrincipalContext::system();
    let scope = ScopePath::for_session(&principal.tenant_id, "sess-skills-1");

    // 1. `prompt.assemble` (phase == "workspace") injects remote AGENTS.md + .agistack/rules/*.md
    //    and NEVER leaks Host Pod local AGENTS.md.
    let prompt_resp = kernel
        .events()
        .run_intercept_resilient_in(
            &scope,
            EventEnvelope::new(
                TOPIC_PROMPT_ASSEMBLE,
                "host",
                &principal,
                json!({
                    "phase": "workspace",
                    "session_id": "sess-skills-1",
                    "sections": []
                }),
            ),
            Arc::new(|env| Box::pin(async move { Ok(env.payload) })),
        )
        .await
        .unwrap();
    let sections_str = serde_json::to_string(&prompt_resp["sections"]).unwrap();
    assert!(sections_str.contains("Remote rule body."));
    assert!(sections_str.contains("Never store tokens in PG."));
    assert!(!sections_str.contains("HOST_POD_LOCAL_RULE_DO_NOT_LEAK"));

    // 2. `agent.pre_step` publishes remote `.agistack/skills/deploy-check` and NEVER leaks `local-only`.
    let pre_step_resp = kernel
        .events()
        .run_intercept_resilient_in(
            &scope,
            EventEnvelope::new(
                TOPIC_AGENT_PRE_STEP,
                "host",
                &principal,
                json!({
                    "session_id": "sess-skills-1",
                    "tool_names": ["skill"],
                    "allowed_skills": ["*"],
                    "excluded_skills": [],
                    "messages": []
                }),
            ),
            Arc::new(|env| Box::pin(async move { Ok(env.payload) })),
        )
        .await
        .unwrap();
    let pre_step_str = serde_json::to_string(&pre_step_resp["messages"]).unwrap();
    assert!(pre_step_str.contains("deploy-check"));
    assert!(!pre_step_str.contains("local-only"));

    // 3. `tools.invoke.skill` loads `deploy-check` directly from remote discovery and rejects `local-only`.
    let skill_resp = kernel
        .events()
        .request(EventEnvelope::new(
            tool_invoke_topic("skill"),
            "host",
            &principal,
            json!({
                "session_id": "sess-skills-1",
                "arguments": { "name": "deploy-check" }
            }),
        ))
        .await
        .unwrap();
    assert!(skill_resp["output"]
        .as_str()
        .unwrap()
        .contains("Run remote deploy gate."));
    assert!(kernel
        .events()
        .request(EventEnvelope::new(
            tool_invoke_topic("skill"),
            "host",
            &principal,
            json!({
                "session_id": "sess-skills-1",
                "arguments": { "name": "local-only" }
            }),
        ))
        .await
        .is_err());
}
