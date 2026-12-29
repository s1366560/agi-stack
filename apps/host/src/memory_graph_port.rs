//! Fail-closed Host EventBus ports (`host.memory` and `host.graph`) exposing
//! tenant-isolated memory, hybrid vector indexing, and knowledge graph storage
//! to zero-privilege standalone plugins without coupling plugin logic into `agistack-host`.
use std::sync::Arc;

use agistack_agent_runtime_contracts::normalize_tenant_id;
use agistack_core::model::Memory;
use agistack_core::ports::{CoreError, EmbeddingPort, GraphStore};
use agistack_memory_graph_contracts::storage::TenantMemoryResolver;
use agistack_runtime::{
    EventEnvelope, HostKernel, PermissionGrantTable, PrincipalContext, RuntimeError, RuntimeResult,
    ScopedIdentityPort, CAP_HOST_PORT_MEMORY_GRAPH, HOST_GRAPH, HOST_MEMORY,
};
use agistack_tools_builtin::memory_tools;
use serde::Deserialize;
use serde_json::{json, Value};

const CAP_MEMORY: &str = "event:request:host.memory";
const CAP_GRAPH: &str = "event:request:host.graph";

fn default_list_limit() -> usize {
    50
}
fn default_search_limit() -> usize {
    10
}
fn default_depth() -> usize {
    1
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum MemoryRequest {
    List {
        #[serde(default)]
        project_id: Option<String>,
        #[serde(default)]
        q: Option<String>,
        #[serde(default = "default_list_limit")]
        limit: usize,
        #[serde(default)]
        offset: usize,
    },
    ToolSearch {
        #[serde(default)]
        project_id: Option<String>,
        query: String,
        #[serde(default = "default_search_limit")]
        limit: usize,
    },
    Save {
        #[serde(default)]
        project_id: Option<String>,
        title: String,
        content: String,
        #[serde(default)]
        tags: Vec<String>,
        #[serde(default)]
        index_fields: Vec<String>,
        #[serde(default)]
        tool: bool,
    },
    Delete {
        id: String,
    },
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum GraphRequest {
    Slice {
        #[serde(default)]
        project_id: Option<String>,
    },
    Query {
        #[serde(default)]
        project_id: Option<String>,
        query: String,
        #[serde(default = "default_depth")]
        depth: usize,
        #[serde(default = "default_search_limit")]
        limit: usize,
    },
    Upsert {
        #[serde(default)]
        project_id: Option<String>,
        source: String,
        relation: String,
        target: String,
        #[serde(default)]
        source_type: Option<String>,
        #[serde(default)]
        target_type: Option<String>,
        #[serde(default)]
        fact: Option<String>,
    },
}

struct MemoryGraphAuthority {
    kernel: HostKernel,
    memory_resolver: Arc<dyn TenantMemoryResolver>,
    graph: Arc<dyn GraphStore>,
    embedder: Option<Arc<dyn EmbeddingPort>>,
    permissions: PermissionGrantTable,
    identity: Option<Arc<dyn ScopedIdentityPort>>,
}

pub(crate) fn register(
    kernel: &HostKernel,
    memory_resolver: Arc<dyn TenantMemoryResolver>,
    graph: Arc<dyn GraphStore>,
    embedder: Option<Arc<dyn EmbeddingPort>>,
    identity: Option<Arc<dyn ScopedIdentityPort>>,
) -> RuntimeResult<()> {
    let authority = Arc::new(MemoryGraphAuthority {
        kernel: kernel.clone(),
        memory_resolver,
        graph,
        embedder,
        permissions: kernel.permissions().clone(),
        identity,
    });
    let bus = kernel.events();
    let effects = kernel.context().effects();
    bus.register_metadata_only(
        "host",
        &[HOST_MEMORY.to_owned(), HOST_GRAPH.to_owned()],
        effects,
    );
    let mem_auth = Arc::clone(&authority);
    bus.handle(
        "host",
        HOST_MEMORY,
        Arc::new(move |env| {
            let auth = Arc::clone(&mem_auth);
            Box::pin(async move { auth.handle_memory(env).await })
        }),
        effects,
    )?;
    bus.handle(
        "host",
        HOST_GRAPH,
        Arc::new(move |env| {
            let auth = Arc::clone(&authority);
            Box::pin(async move { auth.handle_graph(env).await })
        }),
        effects,
    )?;
    kernel.register_host_capability(CAP_HOST_PORT_MEMORY_GRAPH);
    Ok(())
}

fn event_principal(env: &EventEnvelope) -> PrincipalContext {
    let mut principal = env.to_principal();
    if !env.caller_superadmin && env.caller_auth_method == "session_tool" {
        principal.auth_method = "session_tool".into();
    }
    principal
}

fn is_project_authorized(principal: &PrincipalContext, project_id: &str) -> bool {
    if principal.is_platform_superadmin() {
        return true;
    }
    let caller_tenant = normalize_tenant_id(&principal.tenant_id);
    let target = project_id.trim();
    target == caller_tenant || target.starts_with(&format!("{caller_tenant}:"))
}

fn resolve_authorized_project_id(
    principal: &PrincipalContext,
    requested: Option<&str>,
) -> Result<String, (u16, String)> {
    let caller_tenant = normalize_tenant_id(&principal.tenant_id);
    let requested_clean = requested.map(str::trim).filter(|s| !s.is_empty());
    if principal.is_platform_superadmin() {
        return Ok(requested_clean.unwrap_or("default").to_string());
    }
    let Some(target) = requested_clean else {
        return Ok(caller_tenant);
    };
    if is_project_authorized(principal, target) {
        Ok(target.to_string())
    } else {
        Err((
            403,
            format!("cross-tenant access denied for project_id '{target}'"),
        ))
    }
}

fn resolve_memory_tenant_id(principal: &PrincipalContext, project_id: &str) -> String {
    if !principal.is_platform_superadmin() {
        return normalize_tenant_id(&principal.tenant_id);
    }
    let trimmed = project_id.trim();
    let prefix = trimmed.split(':').next().unwrap_or(trimmed);
    normalize_tenant_id(prefix)
}

fn ok_response(data: Value) -> Value {
    json!({ "status": 200, "data": data })
}

fn err_response(status: u16, error: impl Into<String>) -> Value {
    json!({ "status": status, "error": error.into() })
}

impl MemoryGraphAuthority {
    fn verify_live_identity(&self, p: &PrincipalContext) -> Result<(), String> {
        if p.auth_method == "session_tool" {
            let valid = p
                .user_id
                .strip_prefix("session:")
                .is_some_and(|sid| !sid.is_empty())
                && p.role == "member"
                && !p.is_platform_superadmin();
            return if valid {
                Ok(())
            } else {
                Err("invalid session tool principal".into())
            };
        }
        if matches!(p.auth_method.as_str(), "system" | "local_ipc" | "local_dev") {
            return Ok(());
        }
        if let Some(authority) = &self.identity {
            let current = authority
                .principal_for(&p.tenant_id, &p.user_id)
                .ok_or_else(|| "caller identity no longer active".to_owned())?;
            if current.tenant_id != p.tenant_id
                || current.user_id != p.user_id
                || current.role != p.role
            {
                return Err("caller role changed".into());
            }
        }
        Ok(())
    }

    fn authorize(
        &self,
        plugin: &str,
        p: &PrincipalContext,
        capability: &str,
        rbac_suffix: &str,
        allow_session_tool: bool,
    ) -> RuntimeResult<()> {
        let plugin = plugin.trim();
        if plugin.is_empty()
            || p.tenant_id.trim().is_empty()
            || p.tenant_id == "*"
            || p.user_id.is_empty()
            || matches!(p.auth_method.as_str(), "none" | "anonymous")
        {
            return Err(RuntimeError::PermissionDenied {
                plugin: plugin.to_owned(),
                capability: capability.to_owned(),
                reason: "invalid caller identity".into(),
            });
        }
        if p.auth_method == "session_tool" && !allow_session_tool {
            return Err(RuntimeError::PermissionDenied {
                plugin: plugin.to_owned(),
                capability: capability.to_owned(),
                reason: "session_tool caller not allowed for this operation".into(),
            });
        }
        self.permissions
            .check_plugin_capability(plugin, &p.tenant_id, capability)
            .map_err(|reason| RuntimeError::PermissionDenied {
                plugin: plugin.to_owned(),
                capability: capability.to_owned(),
                reason,
            })?;
        self.verify_live_identity(p)
            .map_err(|reason| RuntimeError::PermissionDenied {
                plugin: plugin.to_owned(),
                capability: capability.to_owned(),
                reason,
            })?;
        if p.auth_method != "session_tool" {
            let perm = format!("{plugin}:{rbac_suffix}");
            self.permissions
                .check_principal_permission(p, &perm)
                .map_err(|reason| RuntimeError::PermissionDenied {
                    plugin: plugin.to_owned(),
                    capability: perm,
                    reason,
                })?;
        }
        Ok(())
    }

    async fn handle_memory(&self, env: EventEnvelope) -> RuntimeResult<Value> {
        let principal = event_principal(&env);
        let plugin = env.source_plugin.clone();
        let req: MemoryRequest = serde_json::from_value(env.payload)
            .map_err(|e| RuntimeError::Other(format!("invalid host.memory payload: {e}")))?;

        match req {
            MemoryRequest::List {
                project_id,
                q,
                limit,
                offset,
            } => {
                self.authorize(&plugin, &principal, CAP_MEMORY, "read", false)?;
                let project = match resolve_authorized_project_id(&principal, project_id.as_deref())
                {
                    Ok(p) => p,
                    Err((status, msg)) => return Ok(err_response(status, msg)),
                };
                let tenant = resolve_memory_tenant_id(&principal, &project);
                let repo = self.memory_resolver.memories_for_tenant(&tenant);
                let clamped = limit.clamp(1, 500);
                let res = if let Some(query) = q.as_deref().filter(|s| !s.trim().is_empty()) {
                    repo.search_by_project(&project, query, clamped).await
                } else {
                    repo.list_by_project(&project, clamped, offset).await
                };
                Ok(match res {
                    Ok(items) => ok_response(json!(items)),
                    Err(e) => err_response(500, e.to_string()),
                })
            }
            MemoryRequest::ToolSearch {
                project_id,
                query,
                limit,
            } => {
                self.authorize(&plugin, &principal, CAP_MEMORY, "read", true)?;
                let project = match resolve_authorized_project_id(&principal, project_id.as_deref())
                {
                    Ok(p) => p,
                    Err((status, msg)) => return Ok(err_response(status, msg)),
                };
                let tenant = resolve_memory_tenant_id(&principal, &project);
                let repo = self.memory_resolver.memories_for_tenant(&tenant);
                let vectors = self.memory_resolver.vectors_for_tenant(&tenant);
                let raw = serde_json::to_string(&json!({ "query": query, "limit": limit }))
                    .map_err(|e| RuntimeError::Other(e.to_string()))?;
                match memory_tools::tool_memory_search(
                    &project,
                    &repo,
                    vectors.as_ref(),
                    self.embedder.as_ref(),
                    &raw,
                )
                .await
                {
                    Ok(output) => Ok(ok_response(json!({ "output": output }))),
                    Err(CoreError::ToolRejected(msg)) => Ok(err_response(400, msg)),
                    Err(e) => Ok(err_response(500, e.to_string())),
                }
            }
            MemoryRequest::Save {
                project_id,
                title,
                content,
                tags,
                index_fields,
                tool,
            } => {
                self.authorize(&plugin, &principal, CAP_MEMORY, "write", tool)?;
                let title_trim = title.trim();
                let content_trim = content.trim();
                if title_trim.is_empty() || content_trim.is_empty() {
                    return Ok(err_response(400, "title and content are required"));
                }
                let project = match resolve_authorized_project_id(&principal, project_id.as_deref())
                {
                    Ok(p) => p,
                    Err((status, msg)) => return Ok(err_response(status, msg)),
                };
                if index_fields.len() > 2 {
                    return Ok(err_response(400, "invalid index_fields"));
                }
                let mut pieces = Vec::new();
                for field in &index_fields {
                    match field.as_str() {
                        "title" => pieces.push(title_trim),
                        "content" => pieces.push(content_trim),
                        _ => return Ok(err_response(400, "invalid index_fields")),
                    }
                }
                let text = (!pieces.is_empty()).then(|| pieces.join("\n"));
                let tenant = resolve_memory_tenant_id(&principal, &project);
                let repo = self.memory_resolver.memories_for_tenant(&tenant);
                let vectors = self.memory_resolver.vectors_for_tenant(&tenant);
                let memory = Memory {
                    id: format!("mem-{}", uuid::Uuid::new_v4()),
                    project_id: project,
                    title: title_trim.to_owned(),
                    content: content_trim.to_owned(),
                    author_id: if tool && principal.auth_method == "session_tool" {
                        "agent".into()
                    } else {
                        principal.user_id.clone()
                    },
                    content_type: "text".into(),
                    tags,
                    entities: Vec::new(),
                    version: 1,
                    status: "active".into(),
                    created_at_ms: chrono::Utc::now().timestamp_millis(),
                    embedding: None,
                };
                let mounted_on_start = self.kernel.active_manifest(&plugin).is_some();
                let perm_recheck = self.permissions.clone();
                let kernel_recheck = self.kernel.clone();
                let identity_recheck = self.identity.clone();
                let plugin_recheck = plugin.clone();
                let principal_recheck = principal.clone();
                let write_perm = format!("{plugin}:write");
                let authorized = move || {
                    if mounted_on_start && kernel_recheck.active_manifest(&plugin_recheck).is_none()
                    {
                        return false;
                    }
                    if perm_recheck
                        .check_plugin_capability(
                            &plugin_recheck,
                            &principal_recheck.tenant_id,
                            CAP_MEMORY,
                        )
                        .is_err()
                    {
                        return false;
                    }
                    if principal_recheck.auth_method != "session_tool"
                        && perm_recheck
                            .check_principal_permission(&principal_recheck, &write_perm)
                            .is_err()
                    {
                        return false;
                    }
                    if !matches!(
                        principal_recheck.auth_method.as_str(),
                        "session_tool" | "system" | "local_ipc" | "local_dev"
                    ) {
                        if let Some(id_port) = &identity_recheck {
                            let Some(cur) = id_port.principal_for(
                                &principal_recheck.tenant_id,
                                &principal_recheck.user_id,
                            ) else {
                                return false;
                            };
                            if cur.role != principal_recheck.role {
                                return false;
                            }
                        }
                    }
                    true
                };
                match memory_tools::save_prepared(
                    memory,
                    &repo,
                    vectors.as_ref(),
                    self.embedder.as_ref(),
                    text.as_deref(),
                    authorized,
                )
                .await
                {
                    Ok((saved, status)) => {
                        let mut body = if tool {
                            json!({
                                "id": saved.id,
                                "project_id": saved.project_id,
                                "title": saved.title,
                            })
                        } else {
                            json!(saved)
                        };
                        body["index_status"] = json!(status);
                        body["indexed_vector"] = json!(status == "indexed");
                        Ok(ok_response(body))
                    }
                    Err(_) => Ok(err_response(503, "memory write unavailable")),
                }
            }
            MemoryRequest::Delete { id } => {
                self.authorize(&plugin, &principal, CAP_MEMORY, "write", false)?;
                let trimmed = id.trim();
                if trimmed.is_empty() {
                    return Ok(err_response(400, "memory id is required"));
                }
                let lookup_repo = if principal.is_platform_superadmin() {
                    self.memory_resolver.superadmin_memories()
                } else {
                    let caller_tenant = normalize_tenant_id(&principal.tenant_id);
                    self.memory_resolver.memories_for_tenant(&caller_tenant)
                };
                let existing = match lookup_repo.find_by_id(trimmed).await {
                    Ok(Some(m)) => m,
                    Ok(None) => {
                        return Ok(err_response(404, format!("memory '{trimmed}' not found")))
                    }
                    Err(e) => return Ok(err_response(500, e.to_string())),
                };
                if !is_project_authorized(&principal, &existing.project_id) {
                    return Ok(err_response(
                        403,
                        format!("cross-tenant delete denied for memory '{trimmed}'"),
                    ));
                }
                self.authorize(&plugin, &principal, CAP_MEMORY, "write", false)?;
                let target_tenant = resolve_memory_tenant_id(&principal, &existing.project_id);
                let delete_repo = self.memory_resolver.memories_for_tenant(&target_tenant);
                Ok(match delete_repo.delete(trimmed).await {
                    Ok(deleted) => ok_response(json!({ "id": trimmed, "deleted": deleted })),
                    Err(e) => err_response(500, e.to_string()),
                })
            }
        }
    }

    async fn handle_graph(&self, env: EventEnvelope) -> RuntimeResult<Value> {
        let principal = event_principal(&env);
        let plugin = env.source_plugin.clone();
        let req: GraphRequest = serde_json::from_value(env.payload)
            .map_err(|e| RuntimeError::Other(format!("invalid host.graph payload: {e}")))?;

        match req {
            GraphRequest::Slice { project_id } => {
                self.authorize(&plugin, &principal, CAP_GRAPH, "read", false)?;
                let project = match resolve_authorized_project_id(&principal, project_id.as_deref())
                {
                    Ok(p) => p,
                    Err((status, msg)) => return Ok(err_response(status, msg)),
                };
                match self.graph.project_slice(&project).await {
                    Ok((nodes, edges)) => Ok(ok_response(json!({
                        "project_id": project,
                        "nodes": nodes,
                        "edges": edges,
                    }))),
                    Err(_) => Ok(err_response(503, "Knowledge graph unavailable")),
                }
            }
            GraphRequest::Query {
                project_id,
                query,
                depth,
                limit,
            } => {
                self.authorize(&plugin, &principal, CAP_GRAPH, "read", true)?;
                let project = match resolve_authorized_project_id(&principal, project_id.as_deref())
                {
                    Ok(p) => p,
                    Err((status, msg)) => return Ok(err_response(status, msg)),
                };
                let raw = serde_json::to_string(&json!({
                    "query": query,
                    "depth": depth,
                    "limit": limit,
                }))
                .map_err(|e| RuntimeError::Other(e.to_string()))?;
                match memory_tools::tool_graph_query(&project, &self.graph, &raw).await {
                    Ok(output) => Ok(ok_response(json!({ "output": output }))),
                    Err(CoreError::ToolRejected(msg)) => Ok(err_response(400, msg)),
                    Err(e) => Ok(err_response(500, e.to_string())),
                }
            }
            GraphRequest::Upsert {
                project_id,
                source,
                relation,
                target,
                source_type,
                target_type,
                fact,
            } => {
                self.authorize(&plugin, &principal, CAP_GRAPH, "write", true)?;
                let project = match resolve_authorized_project_id(&principal, project_id.as_deref())
                {
                    Ok(p) => p,
                    Err((status, msg)) => return Ok(err_response(status, msg)),
                };
                let raw = serde_json::to_string(&json!({
                    "source": source,
                    "relation": relation,
                    "target": target,
                    "source_type": source_type,
                    "target_type": target_type,
                    "fact": fact,
                }))
                .map_err(|e| RuntimeError::Other(e.to_string()))?;
                match memory_tools::tool_graph_upsert(&project, &self.graph, &raw).await {
                    Ok(output) => Ok(ok_response(json!({ "output": output }))),
                    Err(CoreError::ToolRejected(msg)) => Ok(err_response(400, msg)),
                    Err(e) => Ok(err_response(500, e.to_string())),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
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
}
