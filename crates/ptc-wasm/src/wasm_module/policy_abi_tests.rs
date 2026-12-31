//! Task 3.3 verification tests:
//! - `storage:shared_catalog:self`: superadmin write, duplicate conflict, non-superadmin 403, cross-tenant read
//! - `journal_compare_and_append` policy admission & forged `checkpoint.artifact` fail-closed rejection
//! - `eval_pinned_policy` enforces zero Host imports (`pure_no_imports = true`) on standalone guests
//! - Non-`session_module` dual-slot `[runtime.policy_retention]` route dispatch without `session_id`
use super::*;
use agistack_runtime::journal::{
    DueKey, JournalBatch, JournalEntry, JournalQuery, JournalScope, ScopedIdentityPort,
    ScopedJournalPort,
};
use agistack_runtime::{
    EventEnvelope, HostKernel, PluginManifestV2, PluginRouteSpec, PluginRuntimeKind,
    PolicyRetentionSpec, PrincipalContext, RouteAuthMode, SessionModule, SHARED_CATALOG_CAPABILITY,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex as StdMutex;

type JournalKey = (String, String, String);
type JournalRow = (i64, String, Vec<JournalEntry>);

#[derive(Default)]
struct PolicyMemJournal {
    rows: StdMutex<BTreeMap<JournalKey, JournalRow>>,
    admitted: StdMutex<Vec<(Option<String>, String)>>,
}

#[async_trait]
impl ScopedJournalPort for PolicyMemJournal {
    fn supports_policy_retention(&self) -> bool {
        true
    }

    async fn load(&self, scope: JournalScope) -> RuntimeResult<Option<(i64, String)>> {
        if !(scope.check)() {
            return Err(RuntimeError::Other("denied".into()));
        }
        let guard = self.rows.lock().unwrap();
        Ok(guard
            .get(&(scope.plugin, scope.tenant, scope.user))
            .map(|(rev, body, _)| (*rev, body.clone())))
    }

    async fn page(
        &self,
        scope: JournalScope,
        query: JournalQuery,
    ) -> RuntimeResult<Vec<JournalEntry>> {
        if !(scope.check)() {
            return Err(RuntimeError::Other("denied".into()));
        }
        let guard = self.rows.lock().unwrap();
        let Some((_, _, entries)) = guard.get(&(scope.plugin, scope.tenant, scope.user)) else {
            return Ok(Vec::new());
        };
        Ok(entries
            .iter()
            .filter(|e| query.category.is_empty() || e.category == query.category)
            .filter(|e| query.channel.is_empty() || e.channel == query.channel)
            .take(query.limit.max(0) as usize)
            .cloned()
            .collect())
    }

    async fn compare_and_append(
        &self,
        scope: JournalScope,
        batch: JournalBatch,
    ) -> RuntimeResult<bool> {
        if !(scope.check)() {
            return Err(RuntimeError::Other("denied".into()));
        }
        if let Some(admission) = batch.policy_admission {
            self.admitted.lock().unwrap().push(admission);
        }
        let mut guard = self.rows.lock().unwrap();
        let entry = guard
            .entry((scope.plugin, scope.tenant, scope.user))
            .or_insert_with(|| (0, String::new(), Vec::new()));
        if entry.0 != batch.expected_revision {
            return Ok(false);
        }
        entry.0 += 1;
        entry.1 = batch.body;
        entry.2.extend(batch.append);
        Ok(true)
    }

    async fn due(
        &self,
        _plugin: &str,
        _now: i64,
        _after: Option<DueKey>,
    ) -> RuntimeResult<Vec<DueKey>> {
        Ok(Vec::new())
    }
}

struct MultiIdentity(Vec<PrincipalContext>);
impl ScopedIdentityPort for MultiIdentity {
    fn principal_for(&self, tenant: &str, user: &str) -> Option<PrincipalContext> {
        self.0
            .iter()
            .find(|p| p.tenant_id == tenant && p.user_id == user)
            .cloned()
    }
}

fn wat_calling_host(manifest: &PluginManifestV2, op: &str, req: Value) -> Vec<u8> {
    let manifest_json = serde_json::to_string(manifest).unwrap();
    let req_json = req.to_string();
    let wat = format!(
        r#"
    (module
      (import "env" "__agistack_host_call" (func $host (param i32 i32 i32 i32) (result i64)))
      (memory (export "memory") 1)
      (global $ptr (mut i32) (i32.const 16384))
      (data (i32.const 32) "{{\"Ok\":null}}")
      (data (i32.const 128) {op:?})
      (data (i32.const 256) {req_json:?})
      (data (i32.const 4096) {manifest_json:?})
      (func (export "__agistack_abi_version") (result i32) i32.const 1)
      (func (export "__agistack_alloc") (param $n i32) (result i32)
        (local $p i32)
        (local.set $p (global.get $ptr))
        (global.set $ptr (i32.add (local.get $p) (local.get $n)))
        (local.get $p))
      (func (export "__agistack_dealloc") (param i32 i32))
      (func (export "__agistack_dispose"))
      (func (export "__agistack_manifest") (result i64)
        (i64.or (i64.shl (i64.const 4096) (i64.const 32)) (i64.const {mlen})))
      (func (export "__agistack_activate") (param i32 i32) (result i64)
        (i64.or (i64.shl (i64.const 32) (i64.const 32)) (i64.const 11)))
      (func (export "__agistack_invoke") (param $kind i32) (param i32) (param i32) (result i64)
        (call $host (i32.const 128) (i32.const {olen}) (i32.const 256) (i32.const {rlen})))
    )"#,
        mlen = manifest_json.len(),
        olen = op.len(),
        rlen = req_json.len(),
    );
    wat::parse_str(&wat).unwrap()
}

fn wat_dual_slot_policy(
    manifest: &PluginManifestV2,
    tag: &str,
    try_import_in_event: bool,
    eval_target: Option<&str>,
) -> Vec<u8> {
    let manifest_json = serde_json::to_string(manifest).unwrap();
    let route_ok = serde_json::to_string(&json!({
        "Ok": { "status": 200, "headers": {}, "body": tag.as_bytes() }
    }))
    .unwrap();
    let event_ok = serde_json::to_string(&json!({
        "Ok": { "slot": tag }
    }))
    .unwrap();
    let eval_req = eval_target
        .map(|art| {
            json!({
                "artifact": art,
                "op": "policy.step",
                "input": { "x": 1 }
            })
            .to_string()
        })
        .unwrap_or_else(|| "{}".into());
    let op_name = if eval_target.is_some() {
        "eval_pinned_policy"
    } else {
        "runtime_profile"
    };
    let event_branch = if try_import_in_event || eval_target.is_some() {
        format!(
            "(return (call $host (i32.const 128) (i32.const {}) (i32.const 256) (i32.const {})))",
            op_name.len(),
            eval_req.len()
        )
    } else {
        format!(
            "(return (i64.or (i64.shl (i64.const 1536) (i64.const 32)) (i64.const {})))",
            event_ok.len()
        )
    };
    let wat = format!(
        r#"
    (module
      (import "env" "__agistack_host_call" (func $host (param i32 i32 i32 i32) (result i64)))
      (memory (export "memory") 1)
      (global $ptr (mut i32) (i32.const 16384))
      (data (i32.const 32) "{{\"Ok\":null}}")
      (data (i32.const 128) {op_name:?})
      (data (i32.const 256) {eval_req:?})
      (data (i32.const 1024) {route_ok:?})
      (data (i32.const 1536) {event_ok:?})
      (data (i32.const 4096) {manifest_json:?})
      (func (export "__agistack_abi_version") (result i32) i32.const 1)
      (func (export "__agistack_alloc") (param $n i32) (result i32)
        (local $p i32)
        (local.set $p (global.get $ptr))
        (global.set $ptr (i32.add (local.get $p) (local.get $n)))
        (local.get $p))
      (func (export "__agistack_dealloc") (param i32 i32))
      (func (export "__agistack_dispose"))
      (func (export "__agistack_manifest") (result i64)
        (i64.or (i64.shl (i64.const 4096) (i64.const 32)) (i64.const {mlen})))
      (func (export "__agistack_activate") (param i32 i32) (result i64)
        (i64.or (i64.shl (i64.const 32) (i64.const 32)) (i64.const 11)))
      (func (export "__agistack_invoke") (param $kind i32) (param i32) (param i32) (result i64)
        (if (i32.eq (local.get $kind) (i32.const 2))
          (then (return (i64.or (i64.shl (i64.const 1024) (i64.const 32)) (i64.const {rlen})))))
        {event_branch})
    )"#,
        mlen = manifest_json.len(),
        rlen = route_ok.len(),
    );
    wat::parse_str(&wat).unwrap()
}

fn catalog_manifest(id: &str) -> PluginManifestV2 {
    let mut m = PluginManifestV2::new(id, "Catalog", "0.1.0", PluginRuntimeKind::WasmModule);
    m.schema_version = agistack_runtime::PLUGIN_SCHEMA_VERSION_V2_1.into();
    m.runtime.entry = Some("backend/plugin.wasm".into());
    m.permissions.required = vec![
        SHARED_CATALOG_CAPABILITY.into(),
        "event:handle:demo.catalog".into(),
    ];
    m.events.handles.push(agistack_runtime::EventHandleSpec {
        topic: "demo.catalog".into(),
        description: "catalog test".into(),
        input_schema: None,
        output_schema: None,
    });
    m
}

fn policy_manifest(id: &str) -> PluginManifestV2 {
    let mut m = PluginManifestV2::new(id, "Policy", "0.1.0", PluginRuntimeKind::WasmModule);
    m.schema_version = agistack_runtime::PLUGIN_SCHEMA_VERSION_V2_1.into();
    m.runtime.entry = Some("backend/plugin.wasm".into());
    m.runtime.parallel = true;
    m.runtime.policy_retention = Some(PolicyRetentionSpec {
        journal_category: "workflow.run.v1".into(),
        active_states: vec!["running".into(), "awaiting_approval".into()],
        terminal_states: vec!["completed".into(), "cancelled".into()],
    });
    m.permissions.required = vec![
        "storage:journal:self".into(),
        "route:register:/workflows".into(),
        "event:handle:demo.policy".into(),
    ];
    m.permissions
        .declares
        .push(agistack_runtime::DeclaredPermission {
            id: "demo.policy:write".into(),
            description: "write".into(),
            default_roles: vec!["owner".into(), "member".into()],
        });
    m.routes.push(PluginRouteSpec {
        method: "GET".into(),
        path: "/workflows".into(),
        auth: RouteAuthMode::Required,
        permission: None,
        description: "list workflows".into(),
        response_mode: Default::default(),
        request_schema: None,
        response_schema: None,
    });
    m.events.handles.push(agistack_runtime::EventHandleSpec {
        topic: "demo.policy".into(),
        description: "policy test".into(),
        input_schema: None,
        output_schema: None,
    });
    m
}

#[tokio::test]
async fn shared_catalog_enforces_superadmin_write_conflict_and_cross_tenant_read() {
    let kernel = HostKernel::new("cloud");
    let superadmin = PrincipalContext {
        tenant_id: "tenant-a".into(),
        user_id: "root".into(),
        email: "root@example.com".into(),
        role: "superadmin".into(),
        permissions: BTreeSet::from(["*".to_owned()]),
        auth_method: "jwt".into(),
    };
    let tenant_b_member = PrincipalContext {
        tenant_id: "tenant-b".into(),
        user_id: "bob".into(),
        email: "bob@example.com".into(),
        role: "member".into(),
        permissions: BTreeSet::new(),
        auth_method: "jwt".into(),
    };

    // 1. Create via superadmin succeeds, duplicate create returns conflict.
    let m = catalog_manifest("demo.cat");
    let create_wasm = wat_calling_host(
        &m,
        "shared_catalog_create_if_absent",
        json!({ "key": "wf:global-1", "value": { "name": "Global Flow" } }),
    );
    let plugin = Arc::new(WasmModuleHost::compile(&create_wasm, m.clone()).unwrap());
    let f1 = kernel.mount_plugin(plugin, None, None).await.unwrap();

    let env_super = EventEnvelope::new("demo.catalog", "host", &superadmin, json!({}));
    assert_eq!(
        kernel.events().request(env_super.clone()).await.unwrap(),
        Value::Null
    );

    // Duplicate create_if_absent fails with conflict.
    let dup = kernel.events().request(env_super).await;
    assert!(dup.is_err());

    // Non-superadmin write fails with PermissionDenied.
    let env_member_write = EventEnvelope::new("demo.catalog", "host", &tenant_b_member, json!({}));
    let denied = kernel.events().request(env_member_write).await;
    assert!(matches!(denied, Err(RuntimeError::PermissionDenied { .. })));
    f1.dispose().await;

    // 2. Cross-tenant authenticated member can read the global entry written by superadmin.
    let get_wasm = wat_calling_host(&m, "shared_catalog_get", json!({ "key": "wf:global-1" }));
    let reader = Arc::new(WasmModuleHost::compile(&get_wasm, m).unwrap());
    let f2 = kernel.mount_plugin(reader, None, None).await.unwrap();
    let env_member_read = EventEnvelope::new("demo.catalog", "host", &tenant_b_member, json!({}));
    let reply = kernel.events().request(env_member_read).await.unwrap();
    assert_eq!(reply["found"], true);
    assert_eq!(reply["value"]["name"], "Global Flow");
    f2.dispose().await;
}

#[tokio::test]
async fn forged_checkpoint_artifact_is_rejected_and_valid_admit_policy_succeeds() {
    let kernel = HostKernel::new("desktop");
    let journal = Arc::new(PolicyMemJournal::default());
    kernel.attach_journal_port(journal.clone());
    let owner = PrincipalContext::local_desktop();
    kernel.attach_identity_port(Arc::new(MultiIdentity(vec![owner.clone()])));

    let current_art = "a".repeat(64);
    let forged_art = "f".repeat(64);
    let m = policy_manifest("demo.pol");

    // 1. Forged checkpoint artifact is rejected fail-closed.
    let forged_batch = json!({
        "permission": "demo.policy:write",
        "batch": {
            "expected_revision": 0,
            "body": "{}",
            "admit_policy": true,
            "append": [{
                "category": "workflow.run.v1",
                "seq": 1,
                "channel": "run-1",
                "item": "session-1",
                "body": json!({
                    "run_id": "run-1",
                    "status": "running",
                    "checkpoint": { "artifact": forged_art }
                }).to_string()
            }]
        }
    });
    let forged_bytes = wat_calling_host(&m, "journal_compare_and_append", forged_batch);
    let forged_mod = WasmModuleHost::session_pair(
        SessionModule {
            artifact: current_art.clone(),
            manifest: m.clone(),
            bytes: forged_bytes,
        },
        None,
    )
    .unwrap();
    let f1 = kernel
        .mount_plugin(Arc::new(forged_mod), None, None)
        .await
        .unwrap();
    let env = EventEnvelope::new("demo.policy", "host", &owner, json!({}));
    let err = kernel.events().request(env).await;
    assert!(matches!(err, Err(RuntimeError::PermissionDenied { .. })));
    assert!(journal.admitted.lock().unwrap().is_empty());
    f1.dispose().await;

    // 2. Matching current_artifact with admit_policy=true succeeds and records Host-attested admission.
    let valid_batch = json!({
        "permission": "demo.policy:write",
        "batch": {
            "expected_revision": 0,
            "body": "{}",
            "admit_policy": true,
            "append": [{
                "category": "workflow.run.v1",
                "seq": 1,
                "channel": "run-1",
                "item": "session-1",
                "body": json!({
                    "run_id": "run-1",
                    "status": "running",
                    "checkpoint": { "artifact": current_art }
                }).to_string()
            }]
        }
    });
    let valid_bytes = wat_calling_host(&m, "journal_compare_and_append", valid_batch);
    let valid_mod = WasmModuleHost::session_pair(
        SessionModule {
            artifact: current_art.clone(),
            manifest: m,
            bytes: valid_bytes,
        },
        None,
    )
    .unwrap();
    let f2 = kernel
        .mount_plugin(Arc::new(valid_mod), None, None)
        .await
        .unwrap();
    let env = EventEnvelope::new("demo.policy", "host", &owner, json!({}));
    let res = kernel.events().request(env).await.unwrap();
    assert_eq!(res["committed"], true);
    {
        let admitted = journal.admitted.lock().unwrap();
        assert_eq!(admitted.as_slice(), &[(None, current_art)]);
    }
    f2.dispose().await;
}

#[tokio::test]
async fn dual_slot_policy_route_dispatches_without_session_id_and_eval_pinned_policy_forbids_imports(
) {
    let kernel = HostKernel::new("desktop");
    let owner = PrincipalContext::local_desktop();
    let m = policy_manifest("demo.dual");
    let cur_art = "1".repeat(64);
    let prev_art = "2".repeat(64);

    // Current slot calls eval_pinned_policy targeting prev_art (which returns {"slot":"v1-pure"}).
    let cur_bytes = wat_dual_slot_policy(&m, "v2", false, Some(&prev_art));
    let prev_pure_bytes = wat_dual_slot_policy(&m, "v1-pure", false, None);
    let pair = WasmModuleHost::session_pair(
        SessionModule {
            artifact: cur_art.clone(),
            manifest: m.clone(),
            bytes: cur_bytes,
        },
        Some(SessionModule {
            artifact: prev_art.clone(),
            manifest: m.clone(),
            bytes: prev_pure_bytes,
        }),
    )
    .unwrap();
    let f1 = kernel
        .mount_plugin(Arc::new(pair), None, None)
        .await
        .unwrap();

    // Non-session_module HTTP route works without any session_id query/path param!
    let route_match = kernel
        .routes()
        .match_route("demo.dual", "GET", "/workflows")
        .expect("route registered");
    let req = agistack_runtime::PluginHttpRequest {
        method: "GET".into(),
        plugin_id: "demo.dual".into(),
        relative_path: "/workflows".into(),
        full_path: "/api/v1/p/demo.dual/workflows".into(),
        path_params: BTreeMap::new(),
        query: BTreeMap::new(),
        headers: BTreeMap::new(),
        body: Vec::new(),
        principal: owner.clone(),
        trace_id: "t1".into(),
    };
    let resp = (route_match.handler)(req).await;
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body.as_bytes(), Some(b"v2".as_slice()));

    // eval_pinned_policy targeting pure previous slot succeeds.
    let ev = EventEnvelope::new("demo.policy", "host", &owner, json!({}));
    let eval_ok = kernel.events().request(ev).await.unwrap();
    assert_eq!(eval_ok["slot"], "v1-pure");
    f1.dispose().await;

    // Now make previous slot attempt a Host import inside eval_pinned_policy -> MUST fail!
    let cur_bytes2 = wat_dual_slot_policy(&m, "v2", false, Some(&prev_art));
    let prev_impure_bytes = wat_dual_slot_policy(&m, "v1-impure", true, None);
    let pair2 = WasmModuleHost::session_pair(
        SessionModule {
            artifact: cur_art,
            manifest: m.clone(),
            bytes: cur_bytes2,
        },
        Some(SessionModule {
            artifact: prev_art,
            manifest: m,
            bytes: prev_impure_bytes,
        }),
    )
    .unwrap();
    let f2 = kernel
        .mount_plugin(Arc::new(pair2), None, None)
        .await
        .unwrap();
    let ev2 = EventEnvelope::new("demo.policy", "host", &owner, json!({}));
    assert!(kernel.events().request(ev2).await.is_err());
    f2.dispose().await;
}

#[tokio::test]
async fn policy_retention_requires_project_match_and_admit_policy_for_new_channels() {
    let journal = Arc::new(PolicyMemJournal::default());
    let kernel = HostKernel::new("desktop");
    kernel.attach_journal_port(journal.clone());
    kernel.set_journal_project_id("proj-alpha");
    let owner = PrincipalContext::local_desktop();
    kernel.attach_identity_port(Arc::new(MultiIdentity(vec![owner.clone()])));
    let m = policy_manifest("demo.policy.strict");
    let current_art = "c".repeat(64);

    // 1. Omitting "project" when project_id is configured fails closed.
    let missing_project = json!({
        "permission": "demo.policy:write",
        "batch": {
            "expected_revision": 0,
            "body": "{}",
            "admit_policy": true,
            "append": [{
                "category": "workflow.run.v1",
                "seq": 1,
                "channel": "run-no-proj",
                "item": "session-1",
                "body": json!({
                    "run_id": "run-no-proj",
                    "status": "running",
                    "checkpoint": { "artifact": current_art }
                }).to_string()
            }]
        }
    });
    let f1 = kernel
        .mount_plugin(
            Arc::new(
                WasmModuleHost::session_pair(
                    SessionModule {
                        artifact: current_art.clone(),
                        manifest: m.clone(),
                        bytes: wat_calling_host(&m, "journal_compare_and_append", missing_project),
                    },
                    None,
                )
                .unwrap(),
            ),
            None,
            None,
        )
        .await
        .unwrap();
    let err = kernel
        .events()
        .request(EventEnvelope::new("demo.policy", "host", &owner, json!({})))
        .await;
    assert!(matches!(err, Err(RuntimeError::PermissionDenied { .. })));
    f1.dispose().await;

    // 2. Brand-new active channel with admit_policy=false fails closed.
    let missing_admit = json!({
        "permission": "demo.policy:write",
        "batch": {
            "expected_revision": 0,
            "body": "{}",
            "admit_policy": false,
            "append": [{
                "category": "workflow.run.v1",
                "seq": 1,
                "channel": "run-unadmitted",
                "item": "session-1",
                "body": json!({
                    "run_id": "run-unadmitted",
                    "project": "proj-alpha",
                    "status": "running",
                    "checkpoint": { "artifact": current_art }
                }).to_string()
            }]
        }
    });
    let f2 = kernel
        .mount_plugin(
            Arc::new(
                WasmModuleHost::session_pair(
                    SessionModule {
                        artifact: current_art,
                        manifest: m.clone(),
                        bytes: wat_calling_host(&m, "journal_compare_and_append", missing_admit),
                    },
                    None,
                )
                .unwrap(),
            ),
            None,
            None,
        )
        .await
        .unwrap();
    let err2 = kernel
        .events()
        .request(EventEnvelope::new("demo.policy", "host", &owner, json!({})))
        .await;
    assert!(matches!(err2, Err(RuntimeError::PermissionDenied { .. })));
    assert!(journal.admitted.lock().unwrap().is_empty());
    f2.dispose().await;
}
