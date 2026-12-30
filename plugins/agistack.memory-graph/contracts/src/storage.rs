use agistack_core::ports::{GraphStore, MemoryRepository, VectorIndexPort};
use std::sync::Arc;

/// Per-request dynamic resolver for [`MemoryRepository`] and [`VectorIndexPort`].
///
/// In Cloud PostgreSQL mode, each request resolves a tenant-scoped `PgMemoryStore`
/// (eliminating hardcoded `"default"` tenant bindings and hardcoded SQLite vectors).
pub trait TenantMemoryResolver: Send + Sync {
    fn memories_for_tenant(&self, tenant_id: &str) -> Arc<dyn MemoryRepository>;
    fn vectors_for_tenant(&self, tenant_id: &str) -> Option<Arc<dyn VectorIndexPort>>;
    fn superadmin_memories(&self) -> Arc<dyn MemoryRepository>;
}

/// Static single-backend resolver for SQLite / Desktop / Headless / test deployments.
pub struct StaticTenantMemoryResolver {
    memories: Arc<dyn MemoryRepository>,
    vectors: Option<Arc<dyn VectorIndexPort>>,
}

impl StaticTenantMemoryResolver {
    pub fn new(
        memories: Arc<dyn MemoryRepository>,
        vectors: Option<Arc<dyn VectorIndexPort>>,
    ) -> Self {
        Self { memories, vectors }
    }
}

impl TenantMemoryResolver for StaticTenantMemoryResolver {
    fn memories_for_tenant(&self, _tenant_id: &str) -> Arc<dyn MemoryRepository> {
        Arc::clone(&self.memories)
    }

    fn vectors_for_tenant(&self, _tenant_id: &str) -> Option<Arc<dyn VectorIndexPort>> {
        self.vectors.clone()
    }

    fn superadmin_memories(&self) -> Arc<dyn MemoryRepository> {
        Arc::clone(&self.memories)
    }
}

/// Per-request dynamic resolver for [`GraphStore`].
///
/// In Cloud PostgreSQL mode, each request resolves a tenant-scoped `PgGraphStore`
/// so tenants never share a single hardcoded `"default"` graph namespace.
pub trait TenantGraphResolver: Send + Sync {
    fn graph_for_tenant(&self, tenant_id: &str) -> Arc<dyn GraphStore>;
}

/// Static single-backend graph resolver for SQLite / Neo4j / Desktop / Headless / test deployments.
pub struct StaticTenantGraphResolver {
    graph: Arc<dyn GraphStore>,
}

impl StaticTenantGraphResolver {
    pub fn new(graph: Arc<dyn GraphStore>) -> Self {
        Self { graph }
    }
}

impl TenantGraphResolver for StaticTenantGraphResolver {
    fn graph_for_tenant(&self, _tenant_id: &str) -> Arc<dyn GraphStore> {
        Arc::clone(&self.graph)
    }
}
