//! End-to-end `HostKernel` multi-tenant `TenantGraphResolver` isolation tests for
//! `agistack.memory-graph` tools (`graph_upsert`, `graph_query`) and `GET /graph`.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use agistack_core::ports::GraphStore;
use agistack_harness::event_contracts::tool_invoke_topic;
use agistack_memory_graph_contracts::storage::TenantGraphResolver;
use agistack_memory_graph_plugin::{MemoryGraphFactory, MEMORY_PLUGIN_ID};
use agistack_runtime::{
    EventEnvelope, HostKernel, PluginFactory, PluginHttpRequest, PrincipalContext,
};
use agistack_storage_sqlite::SqliteStore;
use serde_json::{json, Value};

struct PerTenantSqliteGraphResolver {
    stores: RwLock<BTreeMap<String, Arc<dyn GraphStore>>>,
    calls: RwLock<Vec<String>>,
}

impl PerTenantSqliteGraphResolver {
    fn new() -> Self {
        Self {
            stores: RwLock::new(BTreeMap::new()),
            calls: RwLock::new(Vec::new()),
        }
    }

    fn resolved_tenants(&self) -> Vec<String> {
        self.calls.read().unwrap().clone()
    }
}

impl TenantGraphResolver for PerTenantSqliteGraphResolver {
    fn graph_for_tenant(&self, tenant_id: &str) -> Arc<dyn GraphStore> {
        let key = tenant_id.trim().to_string();
        self.calls.write().unwrap().push(key.clone());
        let mut guard = self.stores.write().unwrap();
        Arc::clone(guard.entry(key).or_insert_with(|| {
            let sqlite = SqliteStore::open_in_memory().unwrap();
            Arc::new(sqlite.graph())
        }))
    }
}

#[tokio::test]
async fn memory_graph_plugin_routes_and_tools_use_per_tenant_graph_resolver() {
    let sqlite = SqliteStore::open_in_memory().unwrap();
    let resolver = Arc::new(PerTenantSqliteGraphResolver::new());
    let factory = MemoryGraphFactory::new(
        Arc::new(sqlite.memories()),
        Arc::new(sqlite.graph()),
        None,
        None,
    )
    .with_graph_resolver(Arc::clone(&resolver) as Arc<dyn TenantGraphResolver>);
    let manifest = factory.manifest();
    let plugin = factory.build();

    let kernel = HostKernel::new("cloud");
    let grants = manifest.permissions.required.clone();
    kernel
        .mount_plugin(plugin, None, Some(grants))
        .await
        .unwrap();

    let tenant_a = PrincipalContext {
        tenant_id: "tenant-a".into(),
        user_id: "usr-a".into(),
        email: "a@tenant-a.test".into(),
        role: "member".into(),
        permissions: ["agistack.memory-graph:read", "agistack.memory-graph:write"]
            .into_iter()
            .map(str::to_string)
            .collect(),
        auth_method: "jwt".into(),
    };
    let tenant_b = PrincipalContext {
        tenant_id: "tenant-b".into(),
        user_id: "usr-b".into(),
        email: "b@tenant-b.test".into(),
        role: "member".into(),
        permissions: ["agistack.memory-graph:read", "agistack.memory-graph:write"]
            .into_iter()
            .map(str::to_string)
            .collect(),
        auth_method: "jwt".into(),
    };

    // Tenant A upserts a private edge via EventBus tool invocation.
    kernel
        .events()
        .request(EventEnvelope::new(
            tool_invoke_topic("graph_upsert"),
            "test",
            &tenant_a,
            json!({
                "arguments": {
                    "source": "AlphaSecretService",
                    "relation": "DEPENDS_ON",
                    "target": "AlphaVaultDb",
                    "fact": "tenant-a confidential architecture"
                }
            }),
        ))
        .await
        .unwrap();

    // Tenant A queries and finds its entity.
    let qa = kernel
        .events()
        .request(EventEnvelope::new(
            tool_invoke_topic("graph_query"),
            "test",
            &tenant_a,
            json!({ "arguments": { "query": "AlphaSecretService" } }),
        ))
        .await
        .unwrap();
    let qa_out = qa["output"].as_str().unwrap_or("");
    assert!(qa_out.contains("AlphaVaultDb"));
    assert!(qa_out.contains("tenant-a confidential architecture"));

    // Tenant B queries via EventBus tool and MUST NOT see Tenant A's entity.
    let qb = kernel
        .events()
        .request(EventEnvelope::new(
            tool_invoke_topic("graph_query"),
            "test",
            &tenant_b,
            json!({ "arguments": { "query": "AlphaSecretService" } }),
        ))
        .await
        .unwrap();
    let qb_out = qb["output"].as_str().unwrap_or("");
    assert!(!qb_out.contains("AlphaVaultDb"));
    assert!(!qb_out.contains("tenant-a confidential architecture"));

    // HTTP `GET /graph` returns Tenant A's 2 nodes for Tenant A, empty for Tenant B,
    // and 403 when Tenant B asks for Tenant A's project_id.
    let route = kernel
        .routes()
        .match_route(MEMORY_PLUGIN_ID, "GET", "/graph")
        .unwrap();
    let call_graph = |principal: PrincipalContext, query: BTreeMap<String, String>| {
        let handler = Arc::clone(&route.handler);
        let full_path = route.info.full_path.clone();
        async move {
            (handler)(PluginHttpRequest {
                method: "GET".into(),
                plugin_id: MEMORY_PLUGIN_ID.into(),
                relative_path: "/graph".into(),
                full_path,
                path_params: BTreeMap::new(),
                query,
                headers: BTreeMap::new(),
                body: Vec::new(),
                principal,
                trace_id: "mem-graph-test".into(),
            })
            .await
        }
    };

    let resp_a = call_graph(tenant_a, BTreeMap::new()).await;
    assert_eq!(resp_a.status, 200);
    let body_a: Value = serde_json::from_slice(resp_a.body_bytes()).unwrap();
    assert_eq!(body_a["nodes"].as_array().unwrap().len(), 2);

    let resp_b = call_graph(tenant_b.clone(), BTreeMap::new()).await;
    assert_eq!(resp_b.status, 200);
    let body_b: Value = serde_json::from_slice(resp_b.body_bytes()).unwrap();
    assert!(body_b["nodes"].as_array().unwrap().is_empty());

    let resp_b_cross = call_graph(
        tenant_b,
        [("project_id".to_string(), "tenant-a".to_string())]
            .into_iter()
            .collect(),
    )
    .await;
    assert_eq!(resp_b_cross.status, 403);

    let resolved = resolver.resolved_tenants();
    assert!(resolved.iter().any(|t| t == "tenant-a"));
    assert!(resolved.iter().any(|t| t == "tenant-b"));

    kernel.dispose().await;
}

#[tokio::test]
async fn memory_graph_upgrade_preserves_records_and_only_then_enables_put() {
    use crate::plugins::agent_runtime_tests::call_route;
    use agistack_memory_graph_plugin::legacy_service_v04_manifest;
    use agistack_runtime::{
        scoped_api::service::GuestServiceGate, PluginManifestV2, RuntimeResult, ScopedHostApi,
        ServiceContractSpec, ZeroPrivilegePlugin,
    };

    // Exercise the legacy service adapter and route registry without a signed
    // package. The fixture guest supplies only the two portable policy replies.
    struct Legacy;
    #[async_trait::async_trait]
    impl GuestServiceGate for Legacy {
        async fn select(&self, _: PrincipalContext, op: &str) -> RuntimeResult<String> {
            assert!(self.manifest().permissions.required.iter().any(|c| c == op));
            Ok("memory-graph".into())
        }
        async fn policy(
            &self,
            _: PrincipalContext,
            op: &str,
            mut input: Value,
        ) -> RuntimeResult<Value> {
            match op {
                "memory.list" => Ok(json!({"limit": 10})),
                "memory.prepare" => {
                    input["index_fields"] = json!([]);
                    Ok(input)
                }
                _ => panic!("unexpected memory policy {op}"),
            }
        }
    }
    #[async_trait::async_trait]
    impl ZeroPrivilegePlugin for Legacy {
        fn manifest(&self) -> PluginManifestV2 {
            legacy_service_v04_manifest()
        }
        async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
            host.activate_guest_service(Arc::new(Legacy)).await
        }
    }

    let sqlite = SqliteStore::open_in_memory().unwrap();
    let factory = Arc::new(MemoryGraphFactory::new(
        Arc::new(sqlite.memories()),
        Arc::new(sqlite.graph()),
        None,
        None,
    ));
    let adapter = factory.clone();
    let kernel = HostKernel::new("desktop");
    let old = Legacy.manifest();
    kernel
        .register_guest_adapter_with_contracts(
            factory.guest_contract(),
            vec![ServiceContractSpec::from_manifest(
                "memory-graph",
                &old.version,
                old.clone(),
            )],
            move || adapter,
        )
        .unwrap();
    kernel.preflight_guest_service(&old).unwrap();
    kernel
        .mount_plugin(Arc::new(Legacy), None, None)
        .await
        .unwrap();
    let owner = PrincipalContext::local_desktop();
    let list = || {
        call_route(
            &kernel,
            MEMORY_PLUGIN_ID,
            "GET",
            "/memories",
            BTreeMap::new(),
            owner.clone(),
            None,
        )
    };
    let (status, created) = call_route(
        &kernel,
        MEMORY_PLUGIN_ID,
        "POST",
        "/memories",
        BTreeMap::new(),
        owner.clone(),
        Some(json!({"title":"First","content":"Original","tags":["one"]})),
    )
    .await;
    assert_eq!(status, 200, "{created}");
    let path = format!("/memories/{}", created["id"].as_str().unwrap());
    assert!(kernel
        .routes()
        .match_route(MEMORY_PLUGIN_ID, "PUT", &path)
        .is_none());
    let (status, before) = list().await;
    assert_eq!(status, 200);
    assert_eq!(before[0]["id"], created["id"]);
    assert_eq!(before[0]["content"], "Original");

    kernel.unload_plugin(MEMORY_PLUGIN_ID, false).await.unwrap();
    kernel
        .mount_plugin(factory.build(), None, None)
        .await
        .unwrap();
    assert_eq!(list().await, (200, before.clone()));
    let (status, updated) = call_route(
        &kernel,
        MEMORY_PLUGIN_ID,
        "PUT",
        &path,
        BTreeMap::new(),
        owner.clone(),
        Some(json!({"title":"Second","content":"Updated","tags":["two"]})),
    )
    .await;
    assert_eq!(status, 200, "{updated}");
    let (status, after) = list().await;
    assert_eq!(status, 200);
    assert_eq!(after.as_array().unwrap().len(), 1);
    assert_eq!(after[0]["id"], created["id"]);
    assert_eq!(after[0]["content"], "Updated");
    assert_eq!(after[0]["version"], 2);
    kernel.dispose().await;
}
