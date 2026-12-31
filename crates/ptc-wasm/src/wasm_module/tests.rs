use super::*;
use agistack_runtime::{EventEnvelope, HostKernel, PluginRuntimeKind};

fn manifest() -> PluginManifestV2 {
    let mut expected = PluginManifestV2::new(
        "test.module",
        "Test",
        "1.0.0",
        PluginRuntimeKind::NativeModule,
    );
    expected = expected.into_wasm_module();
    expected.runtime.limits.max_memory_bytes = Some(MIB);
    expected.permissions.required = vec![
        "event:handle:test.run".into(),
        "projection:register:probe".into(),
        "event:request:service.read".into(),
    ];
    expected.projections =
        serde_json::from_value(json!([{"id":"probe","event_types":["add"]}])).unwrap();
    expected
        .events
        .handles
        .push(serde_json::from_value(json!({"topic":"test.run"})).unwrap());
    expected
}

fn packed(ptr: u64, len: usize) -> u64 {
    (ptr << 32) | len as u64
}

// Tiny wasm32 modules exercise the real engine without a Rust cross-compiler.
fn fixture(activation: &str, invocation: &str, request: Value) -> Vec<u8> {
    fixture_for(&manifest(), activation, invocation, request)
}

fn fixture_for(
    manifest: &PluginManifestV2,
    activation: &str,
    invocation: &str,
    request: Value,
) -> Vec<u8> {
    fixture_with_import(manifest, activation, invocation, "events_request", request)
}

pub(crate) fn fixture_with_import(
    manifest: &PluginManifestV2,
    activation: &str,
    invocation: &str,
    operation: &str,
    request: Value,
) -> Vec<u8> {
    let manifest = serde_json::to_string(manifest).unwrap();
    let request = request.to_string();
    let wat = format!(
        r#"
    (module
      (import "env" "__agistack_host_call" (func $host (param i32 i32 i32 i32) (result i64)))
      (memory (export "memory") 1)
      (global $count (mut i32) (i32.const 0))
      (global $ptr (mut i32) (i32.const 8192))
      (data (i32.const 32) "{{\"Ok\":null}}")
      (data (i32.const 64) "{{\"Ok\":1}}")
      (data (i32.const 96) "{{\"Ok\":2}}")
      (data (i32.const 128) {operation:?})
      (data (i32.const 160) {request:?})
      (data (i32.const 1024) {manifest:?})
      (func (export "__agistack_abi_version") (result i32) i32.const 1)
      (func (export "__agistack_alloc") (param $size i32) (result i32)
          global.get $ptr global.get $ptr local.get $size i32.add global.set $ptr)
      (func (export "__agistack_dealloc") (param i32 i32))
      (func (export "__agistack_manifest") (result i64) i64.const {manifest_ptr})
      (func $request (result i64)
          i32.const 128 i32.const {op_len} i32.const 160 i32.const {length} call $host)
      (func (export "__agistack_activate") (param i32 i32) (result i64)
          {activation} i64.const {ok})
      (func (export "__agistack_invoke") (param i32 i32 i32) (result i64)
          {invocation})
      (func (export "__agistack_dispose")))
    "#,
        manifest_ptr = packed(1024, manifest.len()),
        op_len = operation.len(),
        length = request.len(),
        ok = packed(32, 11)
    );
    wat::parse_str(wat).unwrap()
}

#[test]
fn module_rejects_ambient_imports_and_shared_memory() {
    for wat in [
        r#"(module (import "wasi_snapshot_preview1" "fd_read" (func)) (memory (export "memory") 1))"#,
        r#"(module (import "env" "other" (func)) (memory (export "memory") 1))"#,
        r#"(module (memory (export "memory") 1 1 shared))"#,
        r#"(module (memory (export "memory") i64 1))"#,
    ] {
        assert!(WasmModuleHost::compile(&wat::parse_str(wat).unwrap(), manifest()).is_err());
    }
}

#[tokio::test]
async fn activation_checks_manifest_and_does_not_expose_caller_or_unbounded_memory() {
    let mut wrong = manifest();
    wrong.id = "different.owner".into();
    let bytes = fixture("", "i64.const 0", Value::Null);
    let code = WasmModuleHost::compile(&bytes, wrong).unwrap();
    assert!(code
        .start(json!({}))
        .await
        .err()
        .unwrap()
        .to_string()
        .contains("manifest mismatch"));
    for activation in ["call $request drop", "i32.const 16 memory.grow drop"] {
        let bytes = fixture(
            activation,
            "i64.const 0",
            json!({"topic":"service.read","payload":{}}),
        );
        let code = WasmModuleHost::compile(&bytes, manifest()).unwrap();
        assert_eq!(code.limits.max_memory_bytes, MIB);
        assert!(code.start(json!({})).await.is_err(), "{activation}");
    }
}

#[test]
fn check_manifest_allows_packaged_native_companion_variants_and_rejects_forgery() {
    use agistack_runtime::{PluginNativeCompanionSpec, ProgramVariantSpec};
    use std::collections::BTreeMap;

    let mut guest_manifest = manifest();
    guest_manifest.schema_version = agistack_runtime::PLUGIN_SCHEMA_VERSION_V2_1.into();
    guest_manifest.compatibility.platforms = vec!["desktop".into()];
    guest_manifest.runtime.parallel = true;
    guest_manifest.permissions.required = vec!["desktop:surface".into()];
    guest_manifest.ui.native_companion = Some(PluginNativeCompanionSpec {
        program: "agistack-opensky-ui".into(),
        program_variants: BTreeMap::new(),
    });

    let mut packaged = guest_manifest.clone();
    packaged
        .ui
        .native_companion
        .as_mut()
        .unwrap()
        .program_variants
        .insert(
            "linux-x86_64".into(),
            ProgramVariantSpec {
                sha256: "a".repeat(64),
                size: 4096,
                chunks: 1,
            },
        );

    let guest_bytes = serde_json::to_vec(&guest_manifest).unwrap();
    super::instance::check_manifest(&guest_bytes, &packaged, None)
        .expect("packaged program_variants must match guest source manifest");

    // Guest forging program_variants must fail closed.
    let forged_bytes = serde_json::to_vec(&packaged).unwrap();
    let forged_err = super::instance::check_manifest(&forged_bytes, &packaged, None).unwrap_err();
    assert!(forged_err.to_string().contains("manifest mismatch"));

    // Guest declaring a different companion program name must fail closed.
    let mut wrong_program = guest_manifest.clone();
    wrong_program.ui.native_companion.as_mut().unwrap().program = "agistack-other-ui".into();
    let wrong_bytes = serde_json::to_vec(&wrong_program).unwrap();
    let wrong_err = super::instance::check_manifest(&wrong_bytes, &packaged, None).unwrap_err();
    assert!(wrong_err.to_string().contains("manifest mismatch"));

    // Guest omitting native_companion when packaged manifest declares it must fail closed.
    let mut omitted = guest_manifest;
    omitted.ui.native_companion = None;
    let omitted_bytes = serde_json::to_vec(&omitted).unwrap();
    let omitted_err = super::instance::check_manifest(&omitted_bytes, &packaged, None).unwrap_err();
    assert!(omitted_err.to_string().contains("manifest mismatch"));
}

#[tokio::test]
async fn engine_interrupts_runaway_wasm_by_fuel_and_wall_clock() {
    let bytes = fixture("(loop $forever br $forever)", "i64.const 0", Value::Null);
    for (fuel, wall, trap) in [
        (1_000, 5_000, wasmtime::Trap::OutOfFuel),
        (u64::MAX / 2, 100, wasmtime::Trap::Interrupt),
    ] {
        let limits = WasmModuleLimits {
            max_fuel: fuel,
            max_wall_ms: wall,
            ..Default::default()
        };
        let code = WasmModuleHost::compile_with_limits(&bytes, manifest(), limits).unwrap();
        let error = code.start(json!({})).await.err().unwrap();
        assert_eq!(error.downcast_ref::<wasmtime::Trap>(), Some(&trap));
    }
}

async fn mount(bytes: &[u8]) -> HostKernel {
    let code = WasmModuleHost::compile(bytes, manifest()).unwrap();
    let kernel = HostKernel::new("test");
    kernel
        .mount_plugin(Arc::new(code), None, None)
        .await
        .unwrap();
    kernel
}

async fn invoke(kernel: &HostKernel, tenant: &str) -> RuntimeResult<Value> {
    kernel
        .events()
        .request(EventEnvelope::new(
            "test.run",
            "test",
            &PrincipalContext::anonymous(tenant),
            json!({}),
        ))
        .await
}

#[tokio::test]
async fn on_tool_preflights_then_uses_static_discovery_and_the_event_abi() {
    let manifest: PluginManifestV2 = serde_json::from_value(json!({
        "schema_version":"2.2","id":"demo.tools","name":"Tools","version":"1.0.0",
        "runtime":{"kind":"wasm_module","entry":"backend/plugin.wasm","parallel":true,
            "activation":"on_tool","tools":[{"name":"count","description":"Count items","read_only":true}]},
        "permissions":{"required":["event:intercept:tools.catalog","event:handle:tools.invoke.count"]},
        "provides":["tool:count"],
        "events":{"handles":[{"topic":"tools.invoke.count"}],"intercepts":[{"topic":"tools.catalog","priority":40}]}
    })).unwrap();
    // The guest traps on the generic tool ABI and counts every event it receives.
    let invocation = format!(
        r#"
        local.get 0 i32.const 3 i32.ne if unreachable end
        global.get $count i32.const 1 i32.add global.set $count
        i64.const {} i64.const {} global.get $count i32.const 1 i32.eq select"#,
        packed(64, 8),
        packed(96, 8)
    );
    let module = |start| {
        let bytes = fixture_for(&manifest, start, &invocation, Value::Null);
        Arc::new(WasmModuleHost::compile(&bytes, manifest.clone()).unwrap())
    };
    let kernel = HostKernel::new("desktop");
    assert!(kernel
        .mount_plugin(module("unreachable"), None, None)
        .await
        .is_err());
    kernel.mount_plugin(module(""), None, None).await.unwrap();
    let principal = PrincipalContext::anonymous("a");
    for expected in [1, 2] {
        let catalog = EventEnvelope::new(
            "tools.catalog",
            "test",
            &principal,
            json!({"tools":[{"name":"other"}]}),
        );
        let listing = kernel
            .events()
            .run_intercept(
                catalog,
                Arc::new(|env| Box::pin(async move { Ok(env.payload) })),
            )
            .await
            .unwrap();
        assert_eq!(
            listing["tools"],
            json!([
                {"name":"other"},
                {"plugin_id":"demo.tools","name":"count","description":"Count items",
                    "input_schema":{"type":"object","properties":{}},
                    "read_only":true,"mutating":false,"elevated":false}
            ])
        );
        let request = EventEnvelope::new(
            "tools.invoke.count",
            "test",
            &principal,
            json!({"arguments":{}}),
        );
        assert_eq!(kernel.events().request(request).await.unwrap(), expected);
    }
    kernel.dispose().await;
}

#[tokio::test]
async fn reuses_only_the_same_principals_memory_and_discards_trapped_instances() {
    let invoke_body = format!(
        r#"
        global.get $count i32.const 1 i32.add global.set $count
        global.get $count i32.const 3 i32.eq if unreachable end
        i64.const {} i64.const {} global.get $count i32.const 1 i32.eq select"#,
        packed(64, 8),
        packed(96, 8)
    );
    let kernel = mount(&fixture("", &invoke_body, Value::Null)).await;
    assert_eq!(invoke(&kernel, "a").await.unwrap(), 1);
    assert_eq!(invoke(&kernel, "a").await.unwrap(), 2);
    assert_eq!(invoke(&kernel, "b").await.unwrap(), 1);
    assert_eq!(invoke(&kernel, "b").await.unwrap(), 2);
    assert!(invoke(&kernel, "b").await.is_err());
    assert_eq!(invoke(&kernel, "b").await.unwrap(), 1);
    kernel.dispose().await;
}

#[tokio::test]
async fn guest_cannot_supply_a_caller_or_return_out_of_bounds_buffers() {
    for body in [
        "call $request",
        "i64.const -1",
        "i64.const 0",
        "i32.const 128 i32.const 14 i32.const -1 i32.const 4 call $host",
    ] {
        let bytes = fixture(
            "",
            body,
            json!({"topic":"service.read","payload":{},"caller_superadmin":true,"tenant_id":"b"}),
        );
        let kernel = mount(&bytes).await;
        kernel
            .events()
            .handle(
                "service",
                "service.read",
                Arc::new(|_| panic!("forged guest request reached the provider")),
                kernel.context().effects(),
            )
            .unwrap();
        assert!(invoke(&kernel, "a").await.is_err());
        kernel.dispose().await;
    }
}

#[tokio::test]
async fn waiting_session_tool_allows_child_catalog_on_the_same_parallel_guest() {
    let mut expected = manifest();
    expected.runtime.parallel = true;
    expected.permissions.required.extend([
        "event:handle:tools.invoke.delegate".into(),
        "event:intercept:tools.catalog".into(),
    ]);
    expected
        .events
        .handles
        .push(serde_json::from_value(json!({"topic":"tools.invoke.delegate"})).unwrap());
    expected
        .events
        .intercepts
        .push(serde_json::from_value(json!({"topic":"tools.catalog","priority":30})).unwrap());
    let bytes = fixture_for(
        &expected,
        "",
        "call $request",
        json!({"topic":"service.read","payload":{}}),
    );
    let code = WasmModuleHost::compile(&bytes, expected).unwrap();
    let kernel = HostKernel::new("test");
    kernel
        .mount_plugin(Arc::new(code), None, None)
        .await
        .unwrap();
    let session = |id: &str| PrincipalContext {
        user_id: format!("session:{id}"),
        auth_method: "session_tool".into(),
        ..PrincipalContext::anonymous("a")
    };
    let bus = kernel.events().clone();
    kernel
        .events()
        .handle(
            "service",
            "service.read",
            Arc::new(move |env| {
                let bus = bus.clone();
                Box::pin(async move {
                    if env.user_id == "session:child" {
                        return Ok(json!({"caller":env.user_id}));
                    }
                    assert_eq!(env.user_id, "session:parent");
                    bus.run_intercept(
                        EventEnvelope::new(
                            "tools.catalog",
                            "agent",
                            &session("child"),
                            json!({"session_id":"child"}),
                        ),
                        Arc::new(|env| Box::pin(async move { Ok(env.payload) })),
                    )
                    .await
                })
            }),
            kernel.context().effects(),
        )
        .unwrap();
    let result = kernel
        .events()
        .request(EventEnvelope::new(
            "tools.invoke.delegate",
            "agent",
            &session("parent"),
            json!({"session_id":"parent"}),
        ))
        .await
        .unwrap();
    assert_eq!(result, json!({"caller":"session:child"}));
    kernel.dispose().await;
}

#[tokio::test]
async fn async_host_request_cannot_outlive_wall_budget() {
    let bytes = fixture(
        "",
        "call $request",
        json!({"topic":"service.read","payload":{}}),
    );
    let limits = WasmModuleLimits {
        max_wall_ms: 100,
        ..Default::default()
    };
    let code = WasmModuleHost::compile_with_limits(&bytes, manifest(), limits).unwrap();
    let kernel = HostKernel::new("test");
    kernel
        .mount_plugin(Arc::new(code), None, None)
        .await
        .unwrap();
    let (entered, mut received) = tokio::sync::oneshot::channel();
    let entered = std::sync::Mutex::new(Some(entered));
    kernel
        .events()
        .handle(
            "service",
            "service.read",
            Arc::new(move |_| {
                entered.lock().unwrap().take().unwrap().send(()).unwrap();
                Box::pin(std::future::pending())
            }),
            kernel.context().effects(),
        )
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), invoke(&kernel, "a"))
            .await
            .unwrap()
            .is_err()
    );
    received.try_recv().unwrap();
    kernel.dispose().await;
}

#[tokio::test]
async fn projection_folds_use_abi_four_without_host_authority() {
    for (invocation, expected) in [
        (
            format!(
                "local.get 0 i32.const 4 i32.ne if unreachable end i64.const {}",
                packed(64, 8)
            ),
            json!(1),
        ),
        ("call $request".into(), json!({})),
    ] {
        let kernel = HostKernel::new("projection");
        let bytes = fixture(
            "",
            &invocation,
            json!({"topic":"service.read","payload":{}}),
        );
        let code = WasmModuleHost::compile(&bytes, manifest()).unwrap();
        kernel
            .mount_plugin(Arc::new(code), None, None)
            .await
            .unwrap();
        let units = kernel.events().session_projections();
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].fold(json!({}), &json!({"type":"add"})), expected);
    }
}

#[tokio::test]
async fn wasm_guest_sandbox_fs_read_file_enforces_scope_and_reads_remote_workspace() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct StubSandbox {
        stat_size: u64,
        stat_calls: Arc<AtomicUsize>,
        read_calls: Arc<AtomicUsize>,
    }
    #[async_trait::async_trait]
    impl agistack_runtime::ScopedSandboxPort for StubSandbox {
        async fn exec(
            &self,
            _: &agistack_runtime::PrincipalContext,
            _: &str,
            _: agistack_runtime::SandboxExecRequest,
        ) -> agistack_runtime::RuntimeResult<agistack_runtime::SandboxExecResult> {
            Err(agistack_runtime::RuntimeError::Other("unused".into()))
        }
        async fn fs_op(
            &self,
            _: &agistack_runtime::PrincipalContext,
            _: &str,
            req: agistack_runtime::SandboxFsRequest,
        ) -> agistack_runtime::RuntimeResult<agistack_runtime::SandboxFsResult> {
            assert!(
                req.no_auto_provision,
                "sandbox_fs_read_file MUST set no_auto_provision=true"
            );
            assert_eq!(req.path, "reports/cloud.md");
            match req.op {
                agistack_runtime::SandboxFsOp::Stat => {
                    self.stat_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(agistack_runtime::SandboxFsResult {
                        ok: true,
                        exists: true,
                        is_dir: false,
                        size_bytes: self.stat_size,
                        ..Default::default()
                    })
                }
                agistack_runtime::SandboxFsOp::ReadFile => {
                    self.read_calls.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(req.max_bytes, Some(768 * 1024));
                    Ok(agistack_runtime::SandboxFsResult {
                        ok: true,
                        exists: true,
                        size_bytes: 10,
                        content_base64: Some("aGVsbG8td2FzbQ==".into()),
                        ..Default::default()
                    })
                }
                other => panic!("unexpected op {other:?}"),
            }
        }
        fn uses_remote_fs(&self, _session_id: Option<&str>) -> bool {
            true
        }
    }

    fn session_principal(tenant: &str, sid: &str) -> PrincipalContext {
        PrincipalContext {
            tenant_id: tenant.into(),
            user_id: format!("session:{sid}"),
            email: String::new(),
            role: "member".into(),
            permissions: std::collections::BTreeSet::new(),
            auth_method: "session_tool".into(),
        }
    }

    async fn invoke_as(kernel: &HostKernel, principal: &PrincipalContext) -> RuntimeResult<Value> {
        kernel
            .events()
            .request(EventEnvelope::new("test.run", "test", principal, json!({})))
            .await
    }

    // 1. Authorized Wasm guest invoked by matching session:s1 reads `/workspace/reports/cloud.md`.
    let mut allowed = manifest();
    allowed
        .permissions
        .required
        .push("event:request:workspace.snapshot".into());
    let stat_calls = Arc::new(AtomicUsize::new(0));
    let read_calls = Arc::new(AtomicUsize::new(0));
    let read_bytes = fixture_with_import(
        &allowed,
        "",
        "call $request",
        "sandbox_fs_read_file",
        json!({"session_id":"s1","path":"/workspace/reports/cloud.md"}),
    );
    let kernel = HostKernel::new("cloud");
    kernel.attach_sandbox_port(Arc::new(StubSandbox {
        stat_size: 10,
        stat_calls: Arc::clone(&stat_calls),
        read_calls: Arc::clone(&read_calls),
    }));
    kernel
        .mount_plugin(
            Arc::new(WasmModuleHost::compile(&read_bytes, allowed.clone()).unwrap()),
            None,
            None,
        )
        .await
        .unwrap();
    let out = invoke_as(&kernel, &session_principal("t1", "s1"))
        .await
        .unwrap();
    assert_eq!(out["ok"], true);
    assert_eq!(out["exists"], true);
    assert_eq!(out["content_base64"], "aGVsbG8td2FzbQ==");
    assert_eq!(stat_calls.load(Ordering::SeqCst), 1);
    assert_eq!(read_calls.load(Ordering::SeqCst), 1);

    // 2. Cross-session caller (`session:s2` requesting `s1`) and unbound anonymous caller
    //    MUST fail closed at Host boundary with ZERO sandbox fs calls (NEW-C1).
    assert!(invoke_as(&kernel, &session_principal("t1", "s2"))
        .await
        .is_err());
    assert!(invoke_as(&kernel, &PrincipalContext::anonymous("t1"))
        .await
        .is_err());
    assert_eq!(stat_calls.load(Ordering::SeqCst), 1);
    assert_eq!(read_calls.load(Ordering::SeqCst), 1);
    kernel.dispose().await;

    // 3. Adversarial raw-WAT escape paths & empty session_id MUST fail closed BEFORE fs_op!
    for bad_req in [
        json!({"session_id":"s1","path":"/etc/passwd"}),
        json!({"session_id":"s1","path":"../../etc/passwd"}),
        json!({"session_id":"s1","path":"/workspace/../etc/passwd"}),
        json!({"session_id":"s1","path":"/workspace"}),
        json!({"session_id":"","path":"reports/cloud.md"}),
        json!({"path":"reports/cloud.md"}),
    ] {
        let sc = Arc::new(AtomicUsize::new(0));
        let rc = Arc::new(AtomicUsize::new(0));
        let bytes = fixture_with_import(
            &allowed,
            "",
            "call $request",
            "sandbox_fs_read_file",
            bad_req.clone(),
        );
        let k = HostKernel::new("cloud");
        k.attach_sandbox_port(Arc::new(StubSandbox {
            stat_size: 10,
            stat_calls: Arc::clone(&sc),
            read_calls: Arc::clone(&rc),
        }));
        k.mount_plugin(
            Arc::new(WasmModuleHost::compile(&bytes, allowed.clone()).unwrap()),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(
            invoke_as(&k, &session_principal("t1", "s1")).await.is_err(),
            "expected Fail-Closed denial for req={bad_req}"
        );
        assert_eq!(sc.load(Ordering::SeqCst), 0);
        assert_eq!(rc.load(Ordering::SeqCst), 0);
        k.dispose().await;
    }

    // 4. Oversized file (>768 KiB) is rejected at Stat pre-check BEFORE ReadFile (NEW-I3).
    let sc_big = Arc::new(AtomicUsize::new(0));
    let rc_big = Arc::new(AtomicUsize::new(0));
    let k_big = HostKernel::new("cloud");
    k_big.attach_sandbox_port(Arc::new(StubSandbox {
        stat_size: 768 * 1024 + 1,
        stat_calls: Arc::clone(&sc_big),
        read_calls: Arc::clone(&rc_big),
    }));
    k_big
        .mount_plugin(
            Arc::new(WasmModuleHost::compile(&read_bytes, allowed).unwrap()),
            None,
            None,
        )
        .await
        .unwrap();
    assert!(invoke_as(&k_big, &session_principal("t1", "s1"))
        .await
        .is_err());
    assert_eq!(sc_big.load(Ordering::SeqCst), 1);
    assert_eq!(
        rc_big.load(Ordering::SeqCst),
        0,
        "ReadFile must NEVER be called when Stat exceeds 768 KiB"
    );
    k_big.dispose().await;

    // 5. Unauthorized Wasm guest (lacking sandbox:exec and workspace.snapshot) fails closed.
    let denied = manifest();
    let denied_bytes = fixture_with_import(
        &denied,
        "",
        "call $request",
        "sandbox_fs_read_file",
        json!({"session_id":"s1","path":"reports/cloud.md"}),
    );
    let kernel_denied = HostKernel::new("cloud");
    kernel_denied.attach_sandbox_port(Arc::new(StubSandbox {
        stat_size: 10,
        stat_calls: Arc::new(AtomicUsize::new(0)),
        read_calls: Arc::new(AtomicUsize::new(0)),
    }));
    kernel_denied
        .mount_plugin(
            Arc::new(WasmModuleHost::compile(&denied_bytes, denied).unwrap()),
            None,
            None,
        )
        .await
        .unwrap();
    assert!(invoke_as(&kernel_denied, &session_principal("t1", "s1"))
        .await
        .is_err());
    kernel_denied.dispose().await;
}

#[test]
fn shared_module_lru_caches_on_shared_engine_and_evicts_oldest() {
    let bytes = fixture(
        "",
        "i64.const 0",
        json!({"topic":"service.read","payload":{"tag":"lru-hit"}}),
    );
    let expected = manifest();
    let limits = WasmModuleLimits {
        max_wall_ms: 4_321,
        ..Default::default()
    };
    let checked = WasmModuleHost::checked_limits(&bytes, &expected, limits).unwrap();
    let raw_hash: [u8; 32] = Sha256::digest(&bytes).into();
    let key = (raw_hash, checked);

    let _first = WasmModuleHost::compile_with_limits(&bytes, expected.clone(), limits).unwrap();
    assert!(
        shared_module_cache().lock().unwrap().get(&key).is_some(),
        "shared_engine compile must populate shared_module_cache"
    );
    let _second = WasmModuleHost::compile_with_limits(&bytes, expected.clone(), limits).unwrap();

    // A dedicated engine must respect the process-wide trap handler on macOS
    // while remaining independent of the shared module cache.
    let other_bytes = fixture(
        "",
        "i64.const 0",
        json!({"topic":"service.read","payload":{"tag":"non-shared-engine"}}),
    );
    let other_hash: [u8; 32] = Sha256::digest(&other_bytes).into();
    let other_key = (other_hash, checked);
    let dedicated = wasmtime::Engine::new(&crate::ptc::base_config()).unwrap();
    let _ = WasmModuleHost::compile_on(&other_bytes, expected, limits, &dedicated).unwrap();
    assert!(
        shared_module_cache()
            .lock()
            .unwrap()
            .get(&other_key)
            .is_none(),
        "non-shared engines must never touch shared_module_cache"
    );

    // Bounded LRU eviction test (cap = 64).
    let module = shared_module_cache().lock().unwrap().get(&key).unwrap();
    let mut lru = super::instance::SharedModuleLru::new();
    for i in 0..(SHARED_MODULE_LRU_CAP + 4) {
        let mut hash = [0u8; 32];
        hash[..8].copy_from_slice(&(i as u64).to_le_bytes());
        lru.insert((hash, checked), module.clone());
    }
    assert_eq!(lru.entries.len(), SHARED_MODULE_LRU_CAP);
    let oldest = ([0u8; 32], checked);
    assert!(lru.get(&oldest).is_none());
    let mut newest = [0u8; 32];
    newest[..8].copy_from_slice(&((SHARED_MODULE_LRU_CAP + 3) as u64).to_le_bytes());
    assert!(lru.get(&(newest, checked)).is_some());
}
