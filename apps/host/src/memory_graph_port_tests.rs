use super::*;
use agistack_core::ports::CoreResult;
use agistack_memory_graph_contracts::storage::StaticTenantMemoryResolver;
use agistack_runtime::{DeclaredPermission, ScopePath};
use agistack_storage_sqlite::SqliteStore;
use async_trait::async_trait;
use std::collections::BTreeSet;
use tokio::sync::Notify;

struct BlockingEmbedder {
    started: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl EmbeddingPort for BlockingEmbedder {
    async fn embed(&self, _text: &str) -> CoreResult<Vec<f32>> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(vec![1.0, 0.0])
    }
}

fn tenant_user(tenant: &str, user: &str, role: &str) -> PrincipalContext {
    PrincipalContext {
        tenant_id: tenant.into(),
        user_id: user.into(),
        email: format!("{user}@test.local"),
        role: role.into(),
        permissions: BTreeSet::new(),
        auth_method: "jwt".into(),
    }
}

fn setup_permissions(kernel: &HostKernel) {
    kernel.permissions().register_declared_permissions(
        "agistack.memory-graph",
        &[
            DeclaredPermission {
                id: "agistack.memory-graph:read".into(),
                description: String::new(),
                default_roles: vec![
                    "owner".into(),
                    "admin".into(),
                    "member".into(),
                    "viewer".into(),
                ],
            },
            DeclaredPermission {
                id: "agistack.memory-graph:write".into(),
                description: String::new(),
                default_roles: vec!["owner".into(), "admin".into(), "member".into()],
            },
        ],
        kernel.context().effects(),
    );
    kernel.permissions().set_plugin_grants(
        "agistack.memory-graph",
        [CAP_MEMORY.into(), CAP_GRAPH.into()],
    );
}

#[tokio::test]
async fn memory_graph_port_enforces_tenant_isolation_rbac_and_mid_embed_revocation() {
    let store = SqliteStore::open_in_memory().unwrap();
    let memories: Arc<dyn agistack_core::ports::MemoryRepository> = Arc::new(store.memories());
    let vectors: Arc<dyn agistack_core::ports::VectorIndexPort> = Arc::new(store.vectors());
    let graph: Arc<dyn GraphStore> = Arc::new(store.graph());
    let resolver = Arc::new(StaticTenantMemoryResolver::new(memories, Some(vectors)));

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let embedder: Arc<dyn EmbeddingPort> = Arc::new(BlockingEmbedder {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
    });

    let kernel = HostKernel::new("cloud");
    setup_permissions(&kernel);
    register(&kernel, resolver, graph, Some(embedder), None).unwrap();
    assert!(kernel
        .host_capabilities()
        .contains(&CAP_HOST_PORT_MEMORY_GRAPH.to_owned()));

    let alice = tenant_user("tenant_a", "alice", "member");
    let viewer = tenant_user("tenant_a", "bob", "viewer");
    let mut session_tool = tenant_user("tenant_a", "session:s1", "member");
    session_tool.auth_method = "session_tool".into();

    // 1. Cross-tenant forged project_id fails with 403.
    let cross = kernel
        .events()
        .request_to_in(
            &ScopePath::Global,
            "host",
            EventEnvelope::new(
                HOST_MEMORY,
                "agistack.memory-graph",
                &alice,
                json!({ "op": "list", "project_id": "tenant_b" }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(cross["status"], json!(403));

    // 2. Viewer cannot call write ops (save/delete/upsert).
    let viewer_save = kernel
        .events()
        .request_to_in(
            &ScopePath::Global,
            "host",
            EventEnvelope::new(
                HOST_MEMORY,
                "agistack.memory-graph",
                &viewer,
                json!({ "op": "save", "title": "t", "content": "c" }),
            ),
        )
        .await
        .unwrap_err();
    assert!(matches!(viewer_save, RuntimeError::PermissionDenied { .. }));

    // 3. session_tool can invoke graph upsert/query and tool_search, but NOT HTTP list/delete.
    let tool_list_err = kernel
        .events()
        .request_to_in(
            &ScopePath::Global,
            "host",
            EventEnvelope::new(
                HOST_MEMORY,
                "agistack.memory-graph",
                &session_tool,
                json!({ "op": "list" }),
            ),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        tool_list_err,
        RuntimeError::PermissionDenied { .. }
    ));

    let upsert = kernel
        .events()
        .request_to_in(
            &ScopePath::Global,
            "host",
            EventEnvelope::new(
                HOST_GRAPH,
                "agistack.memory-graph",
                &session_tool,
                json!({ "op": "upsert", "source": "Rust", "relation": "powers", "target": "Wasm" }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(upsert["status"], json!(200));

    // 4. Mid-embedding capability revocation blocks vector upsert cleanly (`index_failed`).
    let k_bg = kernel.clone();
    let alice_bg = alice.clone();
    let save_task = tokio::spawn(async move {
        k_bg.events()
            .request_to_in(
                &ScopePath::Global,
                "host",
                EventEnvelope::new(
                    HOST_MEMORY,
                    "agistack.memory-graph",
                    &alice_bg,
                    json!({
                        "op": "save",
                        "title": "revoked-mid-flight",
                        "content": "body",
                        "index_fields": ["title", "content"],
                        "tool": false
                    }),
                ),
            )
            .await
    });
    started.notified().await;
    kernel
        .permissions()
        .set_plugin_grants("agistack.memory-graph", []);
    release.notify_one();
    let outcome = save_task.await.unwrap().unwrap();
    assert_eq!(outcome["status"], json!(200));
    assert_eq!(outcome["data"]["index_status"], json!("index_failed"));
    assert_eq!(outcome["data"]["indexed_vector"], json!(false));
}

#[tokio::test]
async fn memory_graph_port_update_increments_version_and_enforces_tenant_and_rbac() {
    let store = SqliteStore::open_in_memory().unwrap();
    let memories: Arc<dyn agistack_core::ports::MemoryRepository> = Arc::new(store.memories());
    let vectors: Arc<dyn agistack_core::ports::VectorIndexPort> = Arc::new(store.vectors());
    let graph: Arc<dyn GraphStore> = Arc::new(store.graph());
    let resolver = Arc::new(StaticTenantMemoryResolver::new(memories, Some(vectors)));

    let kernel = HostKernel::new("cloud");
    setup_permissions(&kernel);
    register(&kernel, resolver, graph, None, None).unwrap();

    let alice = tenant_user("tenant_a", "alice", "member");
    let mallory = tenant_user("tenant_b", "mallory", "member");
    let viewer = tenant_user("tenant_a", "bob", "viewer");
    let mut session_tool = tenant_user("tenant_a", "session:s1", "member");
    session_tool.auth_method = "session_tool".into();

    let created = kernel
        .events()
        .request_to_in(
            &ScopePath::Global,
            "host",
            EventEnvelope::new(
                HOST_MEMORY,
                "agistack.memory-graph",
                &alice,
                json!({
                    "op": "save",
                    "title": "v1 title",
                    "content": "v1 body",
                    "tags": ["alpha"],
                    "index_fields": ["title", "content"],
                    "tool": false
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(created["status"], json!(200));
    let id = created["data"]["id"].as_str().unwrap().to_owned();
    let created_at = created["data"]["created_at_ms"].as_i64().unwrap();
    assert_eq!(created["data"]["version"], json!(1));

    // Update succeeds, preserves id/author/created_at_ms, increments version.
    let updated = kernel
        .events()
        .request_to_in(
            &ScopePath::Global,
            "host",
            EventEnvelope::new(
                HOST_MEMORY,
                "agistack.memory-graph",
                &alice,
                json!({
                    "op": "update",
                    "id": id,
                    "title": "v2 title",
                    "content": "v2 body",
                    "tags": ["beta"],
                    "index_fields": ["title", "content"]
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(updated["status"], json!(200));
    assert_eq!(updated["data"]["id"], json!(id));
    assert_eq!(updated["data"]["title"], json!("v2 title"));
    assert_eq!(updated["data"]["content"], json!("v2 body"));
    assert_eq!(updated["data"]["tags"], json!(["beta"]));
    assert_eq!(updated["data"]["version"], json!(2));
    assert_eq!(updated["data"]["author_id"], json!("alice"));
    assert_eq!(updated["data"]["created_at_ms"], json!(created_at));

    // Cross-tenant update returns 403.
    let cross = kernel
        .events()
        .request_to_in(
            &ScopePath::Global,
            "host",
            EventEnvelope::new(
                HOST_MEMORY,
                "agistack.memory-graph",
                &mallory,
                json!({
                    "op": "update",
                    "id": id,
                    "title": "hacked",
                    "content": "hacked"
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(cross["status"], json!(403));

    // Missing id returns 404.
    let missing = kernel
        .events()
        .request_to_in(
            &ScopePath::Global,
            "host",
            EventEnvelope::new(
                HOST_MEMORY,
                "agistack.memory-graph",
                &alice,
                json!({
                    "op": "update",
                    "id": "mem-does-not-exist",
                    "title": "x",
                    "content": "y"
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(missing["status"], json!(404));

    // Viewer and session_tool cannot call update.
    let viewer_err = kernel
        .events()
        .request_to_in(
            &ScopePath::Global,
            "host",
            EventEnvelope::new(
                HOST_MEMORY,
                "agistack.memory-graph",
                &viewer,
                json!({ "op": "update", "id": id, "title": "x", "content": "y" }),
            ),
        )
        .await
        .unwrap_err();
    assert!(matches!(viewer_err, RuntimeError::PermissionDenied { .. }));

    let tool_err = kernel
        .events()
        .request_to_in(
            &ScopePath::Global,
            "host",
            EventEnvelope::new(
                HOST_MEMORY,
                "agistack.memory-graph",
                &session_tool,
                json!({ "op": "update", "id": id, "title": "x", "content": "y" }),
            ),
        )
        .await
        .unwrap_err();
    assert!(matches!(tool_err, RuntimeError::PermissionDenied { .. }));
}
