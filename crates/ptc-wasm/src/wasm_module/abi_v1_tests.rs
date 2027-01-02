//! Task 1.3 tests: check_principal_permission, session_tool preservation,
//! unprivileged host.journal ops, zero-side-effect ToolRejected guard, and
//! decoupled Wasm execution wall budget vs async Host RPC wait time.
use super::*;
use agistack_runtime::journal::{
    DueKey, JournalBatch, JournalEntry, JournalQuery, JournalScope, ScopedIdentityPort,
    ScopedJournalPort,
};
use agistack_runtime::{EventEnvelope, HostKernel, PluginRuntimeKind, PrincipalContext};
use std::collections::BTreeMap;
use std::sync::Mutex as StdMutex;

type JournalKey = (String, String, String);
type JournalRow = (i64, String, Vec<JournalEntry>);

#[derive(Default)]
struct MemJournalPort {
    rows: StdMutex<BTreeMap<JournalKey, JournalRow>>,
}

#[async_trait]
impl ScopedJournalPort for MemJournalPort {
    fn shared_scheduling(&self) -> bool {
        false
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

struct TestIdentity(PrincipalContext);
impl ScopedIdentityPort for TestIdentity {
    fn principal_for(&self, tenant: &str, user: &str) -> Option<PrincipalContext> {
        (self.0.tenant_id == tenant && self.0.user_id == user).then(|| self.0.clone())
    }
}

fn packed(ptr: u64, len: usize) -> u64 {
    (ptr << 32) | len as u64
}

fn custom_wat(
    manifest: &PluginManifestV2,
    op: &str,
    request: Value,
    err_json: Option<&str>,
    invoke_body: &str,
) -> Vec<u8> {
    let manifest_json = serde_json::to_string(manifest).unwrap();
    let req_json = request.to_string();
    let err_payload = err_json.unwrap_or(r#"{"Ok":null}"#);
    let wat = format!(
        r#"
    (module
      (import "env" "__agistack_host_call" (func $host (param i32 i32 i32 i32) (result i64)))
      (memory (export "memory") 1)
      (global $ptr (mut i32) (i32.const 16384))
      (data (i32.const 32) "{{\"Ok\":null}}")
      (data (i32.const 128) {op:?})
      (data (i32.const 256) {req_json:?})
      (data (i32.const 2048) {err_payload:?})
      (data (i32.const 4096) {manifest_json:?})
      (func (export "__agistack_abi_version") (result i32) i32.const 1)
      (func (export "__agistack_alloc") (param $size i32) (result i32)
          global.get $ptr global.get $ptr local.get $size i32.add global.set $ptr)
      (func (export "__agistack_dealloc") (param i32 i32))
      (func (export "__agistack_manifest") (result i64) i64.const {manifest_ptr})
      (func $call_host (result i64)
          i32.const 128 i32.const {op_len} i32.const 256 i32.const {req_len} call $host)
      (func (export "__agistack_activate") (param i32 i32) (result i64)
          i64.const {ok_ptr})
      (func (export "__agistack_invoke") (param i32 i32 i32) (result i64)
          {invoke_body})
      (func (export "__agistack_dispose")))
    "#,
        manifest_ptr = packed(4096, manifest_json.len()),
        op_len = op.len(),
        req_len = req_json.len(),
        ok_ptr = packed(32, 11),
    );
    wat::parse_str(wat).unwrap()
}

fn base_manifest() -> PluginManifestV2 {
    let mut m = PluginManifestV2::new(
        "test.abi_v1",
        "ABI v1 Test",
        "1.0.0",
        PluginRuntimeKind::NativeModule,
    )
    .into_wasm_module();
    m.runtime.limits.max_memory_bytes = Some(MIB);
    m.permissions.required = vec![
        "event:handle:test.run".into(),
        "event:handle:tools.invoke.demo".into(),
        "event:request:service.read".into(),
        "storage:journal:self".into(),
    ];
    m.permissions.declares = serde_json::from_value(json!([
        {"id": "test.abi_v1:write", "description": "Write", "default_roles": ["owner", "admin"]}
    ]))
    .unwrap();
    m.events.handles = serde_json::from_value(json!([
        {"topic": "test.run"},
        {"topic": "tools.invoke.demo"}
    ]))
    .unwrap();
    m
}

fn test_user(tenant: &str, user: &str, role: &str) -> PrincipalContext {
    PrincipalContext {
        tenant_id: tenant.to_owned(),
        user_id: user.to_owned(),
        email: format!("{user}@test.local"),
        role: role.to_owned(),
        permissions: std::collections::BTreeSet::new(),
        auth_method: "jwt".to_owned(),
    }
}

#[tokio::test]
async fn check_principal_permission_reflects_live_rbac() {
    let m = base_manifest();
    let bytes = custom_wat(
        &m,
        "check_principal_permission",
        json!({"permission": "test.abi_v1:write"}),
        None,
        "call $call_host",
    );
    let code = WasmModuleHost::compile(&bytes, m).unwrap();
    let kernel = HostKernel::new("cloud");
    kernel
        .mount_plugin(Arc::new(code), None, None)
        .await
        .unwrap();

    let admin = test_user("t1", "u-admin", "admin");
    let viewer = test_user("t1", "u-viewer", "viewer");
    let admin_res = kernel
        .events()
        .request(EventEnvelope::new("test.run", "host", &admin, json!({})))
        .await
        .unwrap();
    let viewer_res = kernel
        .events()
        .request(EventEnvelope::new("test.run", "host", &viewer, json!({})))
        .await
        .unwrap();
    assert_eq!(admin_res, json!(true));
    assert_eq!(viewer_res, json!(false));
    kernel.dispose().await;
}

#[tokio::test]
async fn standalone_wasm_preserves_session_tool_and_denies_session_tool_journal() {
    let m = base_manifest();
    // 1. Verify session_tool auth_method is preserved across events_request on non-session_module guests.
    let forward_bytes = custom_wat(
        &m,
        "events_request",
        json!({"topic": "service.read", "payload": {}}),
        None,
        "call $call_host",
    );
    let kernel = HostKernel::new("cloud");
    let code = WasmModuleHost::compile(&forward_bytes, m.clone()).unwrap();
    kernel
        .mount_plugin(Arc::new(code), None, None)
        .await
        .unwrap();
    kernel
        .events()
        .handle(
            "host",
            "service.read",
            Arc::new(|env| Box::pin(async move { Ok(json!({"auth": env.caller_auth_method})) })),
            kernel.context().effects(),
        )
        .unwrap();
    let mut session_tool = test_user("t1", "session:s1", "member");
    session_tool.auth_method = "session_tool".into();
    let res = kernel
        .events()
        .request(EventEnvelope::new(
            "tools.invoke.demo",
            "agistack.agent-runtime",
            &session_tool,
            json!({"session_id": "s1"}),
        ))
        .await
        .unwrap();
    assert_eq!(res, json!({"auth": "session_tool"}));
    kernel.dispose().await;

    // 2. Verify session_tool caller is strictly denied from journal_load while live human admin succeeds.
    let admin = test_user("t1", "u-admin", "admin");
    let kernel2 = HostKernel::new("cloud");
    kernel2.attach_journal_port(Arc::new(MemJournalPort::default()));
    kernel2.attach_identity_port(Arc::new(TestIdentity(admin.clone())));
    let append_bytes = custom_wat(
        &m,
        "journal_compare_and_append",
        json!({
            "permission": "test.abi_v1:write",
            "batch": {
                "expected_revision": 0,
                "body": "state-v1",
                "append": [{"category": "note", "seq": 1, "channel": "main", "item": "k1", "body": "hello"}]
            }
        }),
        None,
        "call $call_host",
    );
    let code2 = WasmModuleHost::compile(&append_bytes, m.clone()).unwrap();
    kernel2
        .mount_plugin(Arc::new(code2), None, None)
        .await
        .unwrap();

    let human_ok = kernel2
        .events()
        .request(EventEnvelope::new("test.run", "host", &admin, json!({})))
        .await
        .unwrap();
    assert_eq!(human_ok, json!({"committed": true}));

    let tool_err = kernel2
        .events()
        .request(EventEnvelope::new(
            "tools.invoke.demo",
            "agistack.agent-runtime",
            &session_tool,
            json!({"session_id": "s1"}),
        ))
        .await
        .unwrap_err();
    assert!(matches!(tool_err, RuntimeError::PermissionDenied { .. }));
    kernel2.dispose().await;

    // 3. Forged privileged field (`due`) fails closed via deny_unknown_fields.
    let kernel3 = HostKernel::new("cloud");
    kernel3.attach_journal_port(Arc::new(MemJournalPort::default()));
    kernel3.attach_identity_port(Arc::new(TestIdentity(admin.clone())));
    let forged_bytes = custom_wat(
        &m,
        "journal_compare_and_append",
        json!({
            "permission": "test.abi_v1:write",
            "batch": {"expected_revision": 0, "body": "x", "due": 12345}
        }),
        None,
        "call $call_host",
    );
    let code3 = WasmModuleHost::compile(&forged_bytes, m).unwrap();
    kernel3
        .mount_plugin(Arc::new(code3), None, None)
        .await
        .unwrap();
    assert!(kernel3
        .events()
        .request(EventEnvelope::new("test.run", "host", &admin, json!({})))
        .await
        .is_err());
    kernel3.dispose().await;
}

#[tokio::test]
async fn unavailable_resource_exposes_no_guest_detail_or_zero_effect_proof() {
    let reply = r#"{"Err":{"code":"resource_unavailable","message":"private provider path"}}"#;
    let bytes = custom_wat(
        &base_manifest(),
        "clock_now_ms",
        json!({}),
        Some(reply),
        &format!(
            "call $call_host drop i64.const {}",
            packed(2048, reply.len())
        ),
    );
    let kernel = HostKernel::new("cloud");
    let code = WasmModuleHost::compile(&bytes, base_manifest()).unwrap();
    kernel
        .mount_plugin(Arc::new(code), None, None)
        .await
        .unwrap();
    let caller = test_user("t1", "u1", "member");
    let err = kernel
        .events()
        .request_snapshot(&caller)
        .request_to(
            "test.abi_v1",
            EventEnvelope::new("tools.invoke.demo", "host", &caller, json!({})),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, RuntimeError::Other(msg) if msg == "plugin resource unavailable"));
    kernel.dispose().await;
}

#[tokio::test]
async fn tool_rejected_only_allowed_when_zero_host_calls_made() {
    let m = base_manifest();
    let reject_json = r#"{"Err":{"code":"tool_rejected","message":"missing query"}}"#;
    let reject_ptr = packed(2048, reject_json.len());

    // Case A: zero host calls -> RuntimeError::ToolRejected preserved on request_to_with_journal.
    let zero_call_bytes = custom_wat(
        &m,
        "clock_now_ms",
        json!({}),
        Some(reject_json),
        &format!("i64.const {reject_ptr}"),
    );
    let kernel = HostKernel::new("cloud");
    let code = WasmModuleHost::compile(&zero_call_bytes, m.clone()).unwrap();
    kernel
        .mount_plugin(Arc::new(code), None, None)
        .await
        .unwrap();

    let caller = test_user("t1", "u1", "member");
    let disc = kernel.events().request_snapshot(&caller);
    let err = disc
        .request_to(
            "test.abi_v1",
            EventEnvelope::new("tools.invoke.demo", "host", &caller, json!({})),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, RuntimeError::ToolRejected(_)),
        "expected ToolRejected for zero-call guest, got: {err:?}"
    );
    kernel.dispose().await;

    // Case B: guest makes 1 host call BEFORE returning tool_rejected -> MUST fail closed to Other.
    let one_call_bytes = custom_wat(
        &m,
        "clock_now_ms",
        json!({}),
        Some(reject_json),
        &format!("call $call_host drop i64.const {reject_ptr}"),
    );
    let kernel2 = HostKernel::new("cloud");
    let code2 = WasmModuleHost::compile(&one_call_bytes, m).unwrap();
    kernel2
        .mount_plugin(Arc::new(code2), None, None)
        .await
        .unwrap();
    let disc2 = kernel2.events().request_snapshot(&caller);
    let err2 = disc2
        .request_to(
            "test.abi_v1",
            EventEnvelope::new("tools.invoke.demo", "host", &caller, json!({})),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err2, RuntimeError::Other(_)),
        "forged ToolRejected after host call must fail closed to Other, got: {err2:?}"
    );
    kernel2.dispose().await;
}

#[tokio::test]
async fn wall_budget_pauses_during_async_host_rpc_but_still_traps_cpu_loops() {
    let m = base_manifest();
    let limits = WasmModuleLimits {
        max_wall_ms: 60,
        max_rpc_wait_ms: Some(1_000),
        ..Default::default()
    };

    // 1. Slow async Host RPC (200ms > 60ms Wasm wall cap) succeeds cleanly!
    let rpc_bytes = custom_wat(
        &m,
        "events_request",
        json!({"topic": "service.read", "payload": {}}),
        None,
        "call $call_host",
    );
    let kernel = HostKernel::new("cloud");
    let code = WasmModuleHost::compile_with_limits(&rpc_bytes, m.clone(), limits).unwrap();
    kernel
        .mount_plugin(Arc::new(code), None, None)
        .await
        .unwrap();
    kernel
        .events()
        .handle(
            "host",
            "service.read",
            Arc::new(|_| {
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    Ok(json!({"slow_rpc": "ok"}))
                })
            }),
            kernel.context().effects(),
        )
        .unwrap();
    let caller = test_user("t1", "u1", "member");
    let res = kernel
        .events()
        .request(EventEnvelope::new("test.run", "host", &caller, json!({})))
        .await
        .unwrap();
    assert_eq!(res, json!({"slow_rpc": "ok"}));
    kernel.dispose().await;

    // 2. Infinite Wasm loop still traps within the 60ms Wasm wall budget (not 1_000ms).
    let loop_bytes = custom_wat(
        &m,
        "clock_now_ms",
        json!({}),
        None,
        "(loop $l (br $l)) i64.const 0",
    );
    let kernel2 = HostKernel::new("cloud");
    let code2 = WasmModuleHost::compile_with_limits(&loop_bytes, m, limits).unwrap();
    kernel2
        .mount_plugin(Arc::new(code2), None, None)
        .await
        .unwrap();
    let start = std::time::Instant::now();
    let err = kernel2
        .events()
        .request(EventEnvelope::new("test.run", "host", &caller, json!({})))
        .await;
    assert!(err.is_err());
    assert!(
        start.elapsed() < Duration::from_millis(500),
        "infinite loop should trap at ~60ms wall budget, elapsed {:?}",
        start.elapsed()
    );
    kernel2.dispose().await;
}

#[tokio::test]
async fn ptc_limits_require_the_native_eval_port_and_agent_run_code() {
    const PTC: &str = "agistack.ptc-wasm";
    const AGENT: &str = "agistack.agent-runtime";
    const RUN: &str = "tools.invoke.run_code";
    const EVAL: &str = agistack_runtime::HOST_PTC_EVAL;
    const FUEL: &str = "PTC_FUEL_EXHAUSTED: wasm trap: out of fuel";
    const EPOCH: &str = "PTC_TIMEOUT: wasm trap: epoch interrupt";
    const WALL: &str = "PTC_TIMEOUT: wall-clock limit exceeded";
    const FAKE: &str = "PTC_TIMEOUT: wall-clock limit exceeded secret";
    const HIDDEN: &str = "wasm guest event failed";
    for (plugin, caller, topic, port, reason, expected) in [
        (PTC, AGENT, RUN, EVAL, FUEL, "PTC_FUEL_EXHAUSTED"),
        (PTC, AGENT, RUN, EVAL, EPOCH, "PTC_TIMEOUT"),
        (PTC, AGENT, RUN, EVAL, WALL, "PTC_TIMEOUT"),
        (PTC, AGENT, RUN, EVAL, FAKE, HIDDEN),
        (
            PTC,
            AGENT,
            RUN,
            EVAL,
            "PTC_TOOL_NOT_ALLOWED",
            "PTC_TOOL_NOT_ALLOWED",
        ),
        (
            PTC,
            AGENT,
            RUN,
            EVAL,
            "PTC_TOOL_NOT_ALLOWED: secret",
            HIDDEN,
        ),
        ("test.other", AGENT, RUN, EVAL, FUEL, HIDDEN),
        (PTC, "test.other", RUN, EVAL, FUEL, HIDDEN),
        (PTC, AGENT, "test.run", EVAL, FUEL, HIDDEN),
        (PTC, AGENT, RUN, "service.read", FUEL, HIDDEN),
    ] {
        let mut m = base_manifest();
        m.id = plugin.into();
        m.permissions.declares.clear();
        m.permissions.required = vec![
            format!("event:handle:{topic}"),
            format!("event:request:{port}"),
        ];
        m.events.handles = serde_json::from_value(json!([{"topic": topic}])).unwrap();
        let bytes = custom_wat(
            &m,
            "events_request_to",
            json!({"target_plugin_id":"host", "topic":port, "payload":{}}),
            None,
            "call $call_host",
        );
        let kernel = HostKernel::new("cloud");
        let code = WasmModuleHost::compile(&bytes, m).unwrap();
        kernel
            .mount_plugin(Arc::new(code), None, None)
            .await
            .unwrap();
        kernel
            .events()
            .handle(
                "host",
                port,
                Arc::new(move |_| {
                    Box::pin(async move {
                        let error = agistack_core::ports::CoreError::Tool(reason.into());
                        Err(RuntimeError::Other(error.to_string()))
                    })
                }),
                kernel.context().effects(),
            )
            .unwrap();
        let user = test_user("t1", "u1", "member");
        let err = kernel
            .events()
            .request(EventEnvelope::new(topic, caller, &user, json!({})))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, RuntimeError::Other(message) if message == expected),
            "{err:?}"
        );
        kernel.dispose().await;
    }
}

#[tokio::test]
async fn map_host_err_preserves_permission_denied_and_unwraps_other_message() {
    let denied = super::instance::map_host_err(
        "event_request_to",
        RuntimeError::PermissionDenied {
            plugin: "agistack.memory-graph".into(),
            capability: "agistack.memory-graph:write".into(),
            reason: "role lacks write permission".into(),
        },
    );
    assert_eq!(denied.code, "permission_denied");
    assert!(denied.message.contains("role lacks write permission"));

    let missing = super::instance::map_host_err(
        "event_request_to",
        RuntimeError::Other("no active plugin handles event topic 'agent.session.distill'".into()),
    );
    assert_eq!(missing.code, "event_request_to");
    assert_eq!(
        missing.message,
        "no active plugin handles event topic 'agent.session.distill'"
    );

    // End-to-end: Wasm guest propagating a PermissionDenied host RPC retains RuntimeError::PermissionDenied.
    let m = base_manifest();
    let bytes = custom_wat(
        &m,
        "events_request",
        json!({"topic": "service.read", "payload": {}}),
        None,
        "call $call_host",
    );
    let kernel = HostKernel::new("cloud");
    let code = WasmModuleHost::compile(&bytes, m).unwrap();
    kernel
        .mount_plugin(Arc::new(code), None, None)
        .await
        .unwrap();
    kernel
        .events()
        .handle(
            "host",
            "service.read",
            Arc::new(|_| {
                Box::pin(async move {
                    Err(RuntimeError::PermissionDenied {
                        plugin: "host".into(),
                        capability: "service.read".into(),
                        reason: "denied by policy".into(),
                    })
                })
            }),
            kernel.context().effects(),
        )
        .unwrap();
    let caller = test_user("t1", "u1", "member");
    let err = kernel
        .events()
        .request(EventEnvelope::new("test.run", "host", &caller, json!({})))
        .await
        .unwrap_err();
    assert!(
        matches!(err, RuntimeError::PermissionDenied { .. }),
        "expected RuntimeError::PermissionDenied from guest propagation, got: {err:?}"
    );
    kernel.dispose().await;
}
