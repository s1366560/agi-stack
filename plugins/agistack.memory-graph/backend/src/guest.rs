//! Stateless standalone Wasm guest for `agistack.memory-graph`.
//!
//! Routes all memory, hybrid vector indexing, and knowledge graph storage
//! operations through the fail-closed generic Host ports `host.memory` and
//! `host.graph`, keeping `policy.rs` normalization and tool validation in Wasm
//! with zero `host.service.*` adapter coupling.
use agistack_agent_runtime_contracts::{
    normalize_tenant_id, tool_invoke_topic, validate_session_id, AGENT_RUNTIME_PLUGIN_ID,
    TOPIC_AGENT_CMD_AUTHORIZE, TOPIC_TOOLS_CATALOG,
};
use agistack_memory_graph_contracts::{
    CreateMemoryRequest, DistillPlan, TOPIC_AGENT_SESSION_DISTILL,
};
use agistack_plugin_sdk::{
    agistack_plugin, async_trait, AgiStackPlugin, EventEnvelope, GuestHostApi, PluginError,
    PluginHttpRequest, PluginHttpResponse, PluginManifestV2,
};
use serde_json::{json, Value};

const MEMORY_PLUGIN_ID: &str = "agistack.memory-graph";
const HOST_MEMORY: &str = "host.memory";
const HOST_GRAPH: &str = "host.graph";

#[agistack_plugin(MemoryGraphGuestFactory)]
#[derive(Default)]
pub struct MemoryGraphGuest;

fn json_response(status: u16, body: Value) -> PluginHttpResponse {
    PluginHttpResponse {
        status,
        headers: [
            ("content-type".into(), "application/json".into()),
            ("cache-control".into(), "no-store".into()),
        ]
        .into(),
        body: body.to_string().into_bytes(),
    }
}

fn error_response(status: u16, message: impl Into<String>) -> PluginHttpResponse {
    json_response(status, json!({ "error": message.into() }))
}

fn unwrap_port_http(reply: Value, fallback_error: &str) -> PluginHttpResponse {
    let status = reply["status"].as_u64().unwrap_or(500) as u16;
    if (200..300).contains(&status) {
        return json_response(status, reply["data"].clone());
    }
    let detail = reply["error"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_error);
    error_response(status, detail)
}

fn map_port_err_http(
    err: PluginError,
    fallback_status: u16,
    fallback_msg: &str,
) -> PluginHttpResponse {
    if err.code == "permission_denied" {
        return error_response(403, err.message);
    }
    if fallback_msg.is_empty() {
        error_response(fallback_status, err.message)
    } else {
        error_response(fallback_status, fallback_msg)
    }
}

fn unwrap_port_data(reply: Value) -> Result<Value, PluginError> {
    let status = reply["status"].as_u64().unwrap_or(500) as u16;
    if (200..300).contains(&status) {
        return Ok(reply["data"].clone());
    }
    let detail = reply["error"]
        .as_str()
        .unwrap_or("memory or graph operation failed");
    let code = if status == 403 {
        "permission_denied"
    } else if status == 400 {
        "invalid_request"
    } else {
        "internal"
    };
    Err(PluginError::new(code, detail))
}

struct PreparedMemory {
    title: String,
    content: String,
    tags: Vec<String>,
    index_fields: Vec<String>,
}

fn prepare_memory(input: Value) -> Option<PreparedMemory> {
    let value = crate::policy::dispatch("memory.prepare", input)?;
    let body: CreateMemoryRequest = serde_json::from_value(value.clone()).ok()?;
    if body.title.trim().is_empty() || body.content.trim().is_empty() || !body.project_id.is_empty()
    {
        return None;
    }
    let raw_fields = value["index_fields"].as_array().filter(|v| v.len() <= 2)?;
    let mut index_fields = Vec::with_capacity(raw_fields.len());
    for field in raw_fields {
        match field.as_str() {
            Some("title") => index_fields.push("title".to_owned()),
            Some("content") => index_fields.push("content".to_owned()),
            _ => return None,
        }
    }
    Some(PreparedMemory {
        title: body.title,
        content: body.content,
        tags: body.tags,
        index_fields,
    })
}

fn parse_optional_usize(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    default: usize,
) -> Result<usize, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| format!("field '{key}' must be a non-negative integer")),
    }
}

fn parse_optional_string(
    obj: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<String>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .map(|s| Some(s.to_owned()))
            .ok_or_else(|| format!("field '{key}' must be a string")),
    }
}

fn validate_memory_search_args(args: &Value) -> Result<(String, usize), PluginError> {
    let reject = |msg: String| {
        PluginError::new(
            "tool_rejected",
            format!("invalid memory_search args: {msg}"),
        )
    };
    let obj = args
        .as_object()
        .ok_or_else(|| reject("expected JSON object".into()))?;
    for key in obj.keys() {
        if !matches!(key.as_str(), "query" | "limit") {
            return Err(reject(format!("unknown field '{key}'")));
        }
    }
    let query = obj
        .get("query")
        .and_then(Value::as_str)
        .ok_or_else(|| reject("missing string field 'query'".into()))?
        .to_owned();
    let limit = parse_optional_usize(obj, "limit", 10).map_err(reject)?;
    Ok((query, limit))
}

fn validate_graph_query_args(args: &Value) -> Result<(String, usize, usize), PluginError> {
    let reject =
        |msg: String| PluginError::new("tool_rejected", format!("invalid graph_query args: {msg}"));
    let obj = args
        .as_object()
        .ok_or_else(|| reject("expected JSON object".into()))?;
    for key in obj.keys() {
        if !matches!(key.as_str(), "query" | "depth" | "limit") {
            return Err(reject(format!("unknown field '{key}'")));
        }
    }
    let query = obj
        .get("query")
        .and_then(Value::as_str)
        .ok_or_else(|| reject("missing string field 'query'".into()))?
        .to_owned();
    let depth = parse_optional_usize(obj, "depth", 1).map_err(reject)?;
    let limit = parse_optional_usize(obj, "limit", 10).map_err(reject)?;
    Ok((query, depth, limit))
}

struct GraphUpsertValidated {
    source: String,
    relation: String,
    target: String,
    source_type: Option<String>,
    target_type: Option<String>,
    fact: Option<String>,
}

fn validate_graph_upsert_args(args: &Value) -> Result<GraphUpsertValidated, PluginError> {
    let reject = |msg: String| {
        PluginError::new("tool_rejected", format!("invalid graph_upsert args: {msg}"))
    };
    let obj = args
        .as_object()
        .ok_or_else(|| reject("expected JSON object".into()))?;
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "source" | "relation" | "target" | "source_type" | "target_type" | "fact"
        ) {
            return Err(reject(format!("unknown field '{key}'")));
        }
    }
    let req_str = |key: &str| {
        obj.get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| reject(format!("missing string field '{key}'")))
    };
    let source = req_str("source")?;
    let relation = req_str("relation")?;
    let target = req_str("target")?;
    if source.trim().is_empty() || relation.trim().is_empty() || target.trim().is_empty() {
        return Err(PluginError::new(
            "tool_rejected",
            "graph_upsert requires non-empty source, relation, and target",
        ));
    }
    Ok(GraphUpsertValidated {
        source,
        relation,
        target,
        source_type: parse_optional_string(obj, "source_type").map_err(reject)?,
        target_type: parse_optional_string(obj, "target_type").map_err(reject)?,
        fact: parse_optional_string(obj, "fact").map_err(reject)?,
    })
}

fn catalog_definitions() -> Vec<Value> {
    vec![
        json!({
            "plugin_id": MEMORY_PLUGIN_ID,
            "name": "memory_save",
            "description": "Save a durable semantic memory into the current project.",
            "input_schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["title", "content"],
                "properties": {
                    "title": { "type": "string", "minLength": 1 },
                    "content": { "type": "string", "minLength": 1 },
                    "tags": { "type": "array", "items": { "type": "string" } }
                }
            },
            "read_only": false,
            "mutating": true,
            "elevated": false,
        }),
        json!({
            "plugin_id": MEMORY_PLUGIN_ID,
            "name": "memory_search",
            "description": "Search semantic memories in the current project.",
            "input_schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["query"],
                "properties": {
                    "query": { "type": "string", "minLength": 1 },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 10 }
                }
            },
            "read_only": true,
            "mutating": false,
            "elevated": false,
        }),
        json!({
            "plugin_id": MEMORY_PLUGIN_ID,
            "name": "graph_query",
            "description": "Search entities and traverse connected subgraphs in the project knowledge graph.",
            "input_schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["query"],
                "properties": {
                    "query": { "type": "string", "minLength": 1 },
                    "depth": { "type": "integer", "minimum": 0, "maximum": 3, "default": 1 },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 20, "default": 10 }
                }
            },
            "read_only": true,
            "mutating": false,
            "elevated": false,
        }),
        json!({
            "plugin_id": MEMORY_PLUGIN_ID,
            "name": "graph_upsert",
            "description": "Upsert a directed entity relationship into the project knowledge graph.",
            "input_schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["source", "relation", "target"],
                "properties": {
                    "source": { "type": "string", "minLength": 1 },
                    "relation": { "type": "string", "minLength": 1 },
                    "target": { "type": "string", "minLength": 1 },
                    "source_type": { "type": "string" },
                    "target_type": { "type": "string" },
                    "fact": { "type": "string" }
                }
            },
            "read_only": false,
            "mutating": true,
            "elevated": false,
        }),
    ]
}

async fn resolve_tool_project_id(
    host: &GuestHostApi,
    env: &EventEnvelope,
) -> Result<String, PluginError> {
    let mut project_id = normalize_tenant_id(&env.tenant_id);
    if project_id == "default" && env.caller_superadmin {
        if let Some(sid) = env
            .payload
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty() && *s != "__schema__")
        {
            let auth = host
                .events_request_to(
                    AGENT_RUNTIME_PLUGIN_ID,
                    TOPIC_AGENT_CMD_AUTHORIZE,
                    json!({ "session_id": sid, "create_if_missing": false }),
                )
                .await?;
            let tenant = auth["tenant_id"]
                .as_str()
                .filter(|v| !v.trim().is_empty() && auth["session_id"] == sid)
                .ok_or_else(|| {
                    PluginError::new("internal", "invalid memory session authorization")
                })?;
            project_id = normalize_tenant_id(tenant);
        }
    }
    Ok(project_id)
}

#[async_trait(?Send)]
impl AgiStackPlugin for MemoryGraphGuest {
    fn manifest() -> PluginManifestV2 {
        Self::build_manifest()
    }

    async fn activate(&mut self, _: &GuestHostApi) -> Result<(), PluginError> {
        Ok(())
    }

    async fn handle_route(
        &self,
        req: PluginHttpRequest,
        host: &GuestHostApi,
    ) -> Result<PluginHttpResponse, PluginError> {
        let path = req.relative_path.trim_end_matches('/');
        match (req.method.as_str(), path) {
            ("GET", "/memories") => {
                let raw_limit = req.query.get("limit").and_then(|s| s.parse::<usize>().ok());
                let Some(limit) =
                    crate::policy::dispatch("memory.list", json!({ "limit": raw_limit }))
                        .and_then(|v| v["limit"].as_u64())
                        .filter(|n| (1..=500).contains(n))
                else {
                    return Ok(error_response(503, "memory policy unavailable"));
                };
                match host
                    .events_request_to(
                        "host",
                        HOST_MEMORY,
                        json!({
                            "op": "list",
                            "project_id": req.query.get("project_id"),
                            "q": req.query.get("q"),
                            "limit": limit,
                            "offset": 0,
                        }),
                    )
                    .await
                {
                    Ok(reply) => Ok(unwrap_port_http(reply, "failed to list memories")),
                    Err(err) => Ok(map_port_err_http(err, 500, "")),
                }
            }
            ("POST", "/memories") => {
                let body: CreateMemoryRequest = match serde_json::from_slice(&req.body) {
                    Ok(v) => v,
                    Err(e) => return Ok(error_response(400, format!("invalid JSON body: {e}"))),
                };
                let title = body.title.trim();
                let content = body.content.trim();
                if title.is_empty() || content.is_empty() {
                    return Ok(error_response(400, "title and content are required"));
                }
                let Some(prepared) = prepare_memory(json!({
                    "title": title,
                    "content": content,
                    "tags": body.tags,
                })) else {
                    return Ok(error_response(503, "memory write unavailable"));
                };
                let req_project =
                    (!body.project_id.trim().is_empty()).then_some(body.project_id.as_str());
                match host
                    .events_request_to(
                        "host",
                        HOST_MEMORY,
                        json!({
                            "op": "save",
                            "project_id": req_project,
                            "title": prepared.title,
                            "content": prepared.content,
                            "tags": prepared.tags,
                            "index_fields": prepared.index_fields,
                            "tool": false,
                        }),
                    )
                    .await
                {
                    Ok(reply) => Ok(unwrap_port_http(reply, "memory write unavailable")),
                    Err(err) => Ok(map_port_err_http(err, 503, "memory write unavailable")),
                }
            }
            ("PUT", p) if p.starts_with("/memories/") => {
                let id = req
                    .path_params
                    .get("id")
                    .map(String::as_str)
                    .unwrap_or("")
                    .trim();
                if id.is_empty() {
                    return Ok(error_response(400, "memory id is required"));
                }
                let body: CreateMemoryRequest = match serde_json::from_slice(&req.body) {
                    Ok(v) => v,
                    Err(e) => return Ok(error_response(400, format!("invalid JSON body: {e}"))),
                };
                let title = body.title.trim();
                let content = body.content.trim();
                if title.is_empty() || content.is_empty() {
                    return Ok(error_response(400, "title and content are required"));
                }
                let Some(prepared) = prepare_memory(json!({
                    "title": title,
                    "content": content,
                    "tags": body.tags,
                })) else {
                    return Ok(error_response(503, "memory write unavailable"));
                };
                match host
                    .events_request_to(
                        "host",
                        HOST_MEMORY,
                        json!({
                            "op": "update",
                            "id": id,
                            "title": prepared.title,
                            "content": prepared.content,
                            "tags": prepared.tags,
                            "index_fields": prepared.index_fields,
                        }),
                    )
                    .await
                {
                    Ok(reply) => Ok(unwrap_port_http(reply, "memory write unavailable")),
                    Err(err) => Ok(map_port_err_http(err, 503, "memory write unavailable")),
                }
            }
            ("DELETE", p) if p.starts_with("/memories/") => {
                let id = req
                    .path_params
                    .get("id")
                    .map(String::as_str)
                    .unwrap_or("")
                    .trim();
                if id.is_empty() {
                    return Ok(error_response(400, "memory id is required"));
                }
                match host
                    .events_request_to("host", HOST_MEMORY, json!({ "op": "delete", "id": id }))
                    .await
                {
                    Ok(reply) => Ok(unwrap_port_http(reply, "memory delete failed")),
                    Err(err) => Ok(map_port_err_http(err, 500, "")),
                }
            }
            ("GET", "/graph") => {
                match host
                    .events_request_to(
                        "host",
                        HOST_GRAPH,
                        json!({
                            "op": "slice",
                            "project_id": req.query.get("project_id"),
                        }),
                    )
                    .await
                {
                    Ok(reply) => Ok(unwrap_port_http(reply, "Knowledge graph unavailable")),
                    Err(err) => Ok(map_port_err_http(err, 503, "Knowledge graph unavailable")),
                }
            }
            ("POST", p) if p.starts_with("/distill/") => {
                let raw_sid = req
                    .path_params
                    .get("session_id")
                    .map(String::as_str)
                    .unwrap_or("");
                let sid = match validate_session_id(raw_sid) {
                    Ok(v) => v.to_owned(),
                    Err(agistack_agent_runtime_contracts::SessionAuthError::BadRequest(msg)) => {
                        return Ok(error_response(400, msg));
                    }
                    Err(agistack_agent_runtime_contracts::SessionAuthError::NotFound(msg)) => {
                        return Ok(error_response(404, msg));
                    }
                    Err(agistack_agent_runtime_contracts::SessionAuthError::Forbidden(msg)) => {
                        return Ok(error_response(403, msg));
                    }
                    Err(agistack_agent_runtime_contracts::SessionAuthError::QuotaExceeded(msg)) => {
                        return Ok(error_response(429, msg));
                    }
                    Err(agistack_agent_runtime_contracts::SessionAuthError::Internal(msg)) => {
                        return Ok(error_response(500, msg));
                    }
                };
                let Some(plan) = crate::policy::dispatch("memory.distill", json!({}))
                    .and_then(|v| serde_json::from_value::<DistillPlan>(v).ok())
                    .filter(DistillPlan::valid)
                else {
                    return Ok(error_response(503, "memory policy unavailable"));
                };
                match host
                    .events_request_to(
                        AGENT_RUNTIME_PLUGIN_ID,
                        TOPIC_AGENT_SESSION_DISTILL,
                        json!({ "session_id": sid, "distill_plan": plan }),
                    )
                    .await
                {
                    Ok(outcome) => Ok(json_response(200, outcome)),
                    Err(err) if err.code == "permission_denied" => {
                        Ok(error_response(403, err.message))
                    }
                    Err(err)
                        if err.message
                            == format!(
                                "no active plugin handles event topic '{TOPIC_AGENT_SESSION_DISTILL}'"
                            ) =>
                    {
                        Ok(json_response(
                            503,
                            json!({
                                "code": "agent_unavailable",
                                "capability": TOPIC_AGENT_SESSION_DISTILL,
                                "error": "Session distillation requires an active Agent Runtime",
                            }),
                        ))
                    }
                    Err(err)
                        if err.message.contains("not found")
                            || err.message.contains("was deleted")
                            || err.message.contains("no longer exists") =>
                    {
                        Ok(error_response(404, err.message))
                    }
                    Err(err) => Ok(error_response(502, err.message)),
                }
            }
            _ => Ok(error_response(404, "unknown memory-graph route")),
        }
    }

    async fn handle_event(
        &self,
        mut env: EventEnvelope,
        host: &GuestHostApi,
    ) -> Result<Value, PluginError> {
        if env.topic == TOPIC_TOOLS_CATALOG {
            let mut tools = env
                .payload
                .get("tools")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for def in catalog_definitions() {
                let name = def["name"].as_str().unwrap_or_default();
                if !tools
                    .iter()
                    .any(|t| t.get("name").and_then(Value::as_str) == Some(name))
                {
                    tools.push(def);
                }
            }
            env.payload["tools"] = Value::Array(tools);
            return Ok(json!({ "payload": env.payload }));
        }

        let args = env
            .payload
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| env.payload.clone());

        if env.topic == tool_invoke_topic("memory_save") {
            // Validate strictly before any Host call so invalid arguments preserve
            // the zero-host-call ToolRejected guarantee.
            let prepared = prepare_memory(args)
                .ok_or_else(|| PluginError::new("tool_rejected", "invalid memory_save args"))?;
            let project_id = resolve_tool_project_id(host, &env).await?;
            let reply = host
                .events_request_to(
                    "host",
                    HOST_MEMORY,
                    json!({
                        "op": "save",
                        "project_id": project_id,
                        "title": prepared.title,
                        "content": prepared.content,
                        "tags": prepared.tags,
                        "index_fields": prepared.index_fields,
                        "tool": true,
                    }),
                )
                .await?;
            let saved = unwrap_port_data(reply)?;
            return Ok(json!({ "output": saved.to_string() }));
        }

        if env.topic == tool_invoke_topic("memory_search") {
            let (query, limit) = validate_memory_search_args(&args)?;
            let project_id = resolve_tool_project_id(host, &env).await?;
            let reply = host
                .events_request_to(
                    "host",
                    HOST_MEMORY,
                    json!({
                        "op": "tool_search",
                        "project_id": project_id,
                        "query": query,
                        "limit": limit,
                    }),
                )
                .await?;
            let data = unwrap_port_data(reply)?;
            return Ok(json!({ "output": data["output"].as_str().unwrap_or_default() }));
        }

        if env.topic == tool_invoke_topic("graph_query") {
            let (query, depth, limit) = validate_graph_query_args(&args)?;
            let project_id = resolve_tool_project_id(host, &env).await?;
            let reply = host
                .events_request_to(
                    "host",
                    HOST_GRAPH,
                    json!({
                        "op": "query",
                        "project_id": project_id,
                        "query": query,
                        "depth": depth,
                        "limit": limit,
                    }),
                )
                .await?;
            let data = unwrap_port_data(reply)?;
            return Ok(json!({ "output": data["output"].as_str().unwrap_or_default() }));
        }

        if env.topic == tool_invoke_topic("graph_upsert") {
            let validated = validate_graph_upsert_args(&args)?;
            let project_id = resolve_tool_project_id(host, &env).await?;
            let reply = host
                .events_request_to(
                    "host",
                    HOST_GRAPH,
                    json!({
                        "op": "upsert",
                        "project_id": project_id,
                        "source": validated.source,
                        "relation": validated.relation,
                        "target": validated.target,
                        "source_type": validated.source_type,
                        "target_type": validated.target_type,
                        "fact": validated.fact,
                    }),
                )
                .await?;
            let data = unwrap_port_data(reply)?;
            return Ok(json!({ "output": data["output"].as_str().unwrap_or_default() }));
        }

        Err(PluginError::new(
            "invalid_operation",
            format!("unsupported memory-graph topic '{}'", env.topic),
        ))
    }
}
