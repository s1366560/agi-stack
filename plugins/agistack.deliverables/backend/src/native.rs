use agistack_agent_runtime_contracts::{
    authorize_session_via_bus, normalize_tenant_id, tool_invoke_topic, AGENT_RUNTIME_PLUGIN_ID,
    TOPIC_AGENT_SESSION_DELETED, TOPIC_TOOLS_CATALOG,
};
use agistack_core::ports::ToolHost;
use agistack_plugin_sdk::native::{
    route_handler, PluginFactory, PluginHttpResponse, PluginManifestV2, RuntimeError,
    RuntimeResult, ScopedHostApi, ZeroPrivilegePlugin,
};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::Arc;

use crate::{
    DeliverableStore, DeliverablesService, DeliverablesTools, FixedWorkspaceReview,
    DELIVERABLES_PLUGIN_ID, PRESENT_DELIVERABLE_TOOL,
};

#[derive(Clone)]
pub struct DeliverablesFactory {
    persistence: Option<Arc<dyn DeliverableStore>>,
    fixed: Arc<dyn FixedWorkspaceReview>,
}

impl DeliverablesFactory {
    pub fn new(
        persistence: Option<Arc<dyn DeliverableStore>>,
        fixed: Arc<dyn FixedWorkspaceReview>,
    ) -> Self {
        Self { persistence, fixed }
    }
}
impl PluginFactory for DeliverablesFactory {
    fn manifest(&self) -> PluginManifestV2 {
        agistack_plugin_sdk::plugin_manifest!()
    }
    fn build(&self) -> Arc<dyn ZeroPrivilegePlugin> {
        Arc::new(DeliverablesPlugin(self.clone()))
    }
}

pub struct DeliverablesPlugin(DeliverablesFactory);

#[async_trait]
impl ZeroPrivilegePlugin for DeliverablesPlugin {
    fn manifest(&self) -> PluginManifestV2 {
        self.0.manifest()
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        let deliverables = DeliverablesService::new();
        if let Some(store) = &self.0.persistence {
            deliverables
                .attach_persistence(store.clone())
                .map_err(|e| RuntimeError::Other(e.to_string()))?;
        }
        let sample = DeliverablesTools::new("__schema__", deliverables.clone());
        let defs: Vec<Value> = sample
            .tool_definitions()
            .unwrap_or_default()
            .into_iter()
            .map(|d| {
                json!({
                    "plugin_id": DELIVERABLES_PLUGIN_ID,
                    "name": d.name,
                    "description": d.description,
                    "input_schema": d.input_schema,
                    "read_only": false,
                    "mutating": false,
                    "elevated": false,
                })
            })
            .collect();
        host.events_intercept(
            TOPIC_TOOLS_CATALOG,
            30,
            Arc::new(move |mut env, next| {
                let extra = defs.clone();
                Box::pin(async move {
                    let mut arr = env
                        .payload
                        .get("tools")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    arr.extend(extra);
                    env.payload["tools"] = Value::Array(arr);
                    next(env).await
                })
            }),
        )?;

        {
            let deliv = deliverables.clone();
            let scoped = host.clone();
            host.events_handle(
                tool_invoke_topic(PRESENT_DELIVERABLE_TOOL),
                Arc::new(move |env| {
                    let d = deliv.clone();
                    let host = scoped.clone();
                    Box::pin(async move {
                        let sid = env
                            .payload
                            .get("session_id")
                            .and_then(Value::as_str)
                            .unwrap_or("default");
                        let mut args = env
                            .payload
                            .get("arguments")
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                        let principal = env.to_principal();
                        let out = if !env.caller_superadmin {
                            let caller_tenant = normalize_tenant_id(&env.tenant_id);
                            authorize_session_via_bus(&host, &principal, sid)
                                .await
                                .map_err(|_| RuntimeError::PermissionDenied {
                                    plugin: DELIVERABLES_PLUGIN_ID.into(),
                                    capability: "session:tenant_isolation".into(),
                                    reason: "session is unavailable to caller".into(),
                                })?;
                            let title = args
                                .get("title")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .ok_or_else(|| {
                                    RuntimeError::Other(
                                        "invalid present_deliverable args: missing title".into(),
                                    )
                                })?
                                .to_string();
                            let kind = args
                                .get("kind")
                                .and_then(Value::as_str)
                                .ok_or_else(|| {
                                    RuntimeError::Other(
                                        "invalid present_deliverable args: missing kind".into(),
                                    )
                                })?
                                .to_string();
                            let content = crate::remote_fs::resolve_deliverable_content(
                                &host, &principal, sid, &args,
                            )
                            .await?;
                            let path = args.get("path").and_then(Value::as_str).map(str::to_string);
                            let item = d
                                .add_for_tenant(sid, &caller_tenant, title, kind, content, path)
                                .map_err(|e| RuntimeError::Other(e.to_string()))?
                                .ok_or_else(|| RuntimeError::PermissionDenied {
                                    plugin: DELIVERABLES_PLUGIN_ID.to_string(),
                                    capability: format!("{DELIVERABLES_PLUGIN_ID}:write"),
                                    reason: format!(
                                        "session '{sid}' deleted or not owned by caller tenant"
                                    ),
                                })?;
                            crate::receipt(&item)
                        } else {
                            if host.sandbox_uses_remote_fs(Some(sid)) {
                                let resolved = crate::remote_fs::resolve_deliverable_content(
                                    &host, &principal, sid, &args,
                                )
                                .await?;
                                if let Some(obj) = args.as_object_mut() {
                                    obj.insert("content".into(), Value::String(resolved));
                                    obj.remove("read_from_workspace");
                                }
                            }
                            let raw = serde_json::to_string(&args)
                                .map_err(|e| RuntimeError::Other(e.to_string()))?;
                            let th = DeliverablesTools::new(sid, d);
                            th.call(PRESENT_DELIVERABLE_TOOL, &raw)
                                .await
                                .map_err(|e| RuntimeError::Other(e.to_string()))?
                        };
                        Ok(json!({ "output": out }))
                    })
                }),
            )?;
        }

        {
            let deliv = deliverables.clone();
            host.events_subscribe(
                TOPIC_AGENT_SESSION_DELETED,
                "*",
                Arc::new(move |env| {
                    let d = deliv.clone();
                    Box::pin(async move {
                        if env.source_plugin != AGENT_RUNTIME_PLUGIN_ID {
                            return;
                        }
                        if let Some(sid) = env
                            .payload
                            .get("session_id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            d.remove_session(sid);
                        }
                    })
                }),
            )?;
        }

        {
            let deliv = deliverables.clone();
            let host_c = host.clone();
            host.routes_register(
                "GET",
                "/sessions/{id}/deliverables",
                route_handler(move |req| {
                    let d = deliv.clone();
                    let h = host_c.clone();
                    async move {
                        let sid = req.param("id").unwrap_or("");
                        if let Err(resp) = authorize_session_via_bus(&h, &req.principal, sid).await
                        {
                            return resp;
                        }
                        let cards = d.list(sid);
                        if let Some(id) = req.query_param("id") {
                            return match cards
                                .iter()
                                .find(|row| row.session_id == sid && row.id == id)
                            {
                                Some(item) => PluginHttpResponse::ok_json(item),
                                None => PluginHttpResponse::error(404, "deliverable not found"),
                            };
                        }
                        let newest = req.query_param("newest") == Some("true");
                        let limit = req.query_param("limit");
                        let cursor = req.query_param("cursor");
                        if newest || limit.is_some() || cursor.is_some() {
                            let Some(mut page) =
                                crate::page::Page::new(cards.len(), cursor, limit, newest)
                            else {
                                return PluginHttpResponse::error(400, "invalid cursor or limit");
                            };
                            while let Some(i) = page.index() {
                                if !page.push(cards[i].clone()) {
                                    break;
                                }
                            }
                            let page = page.finish();
                            if page.items.is_empty() && page.next_cursor.is_some() {
                                return PluginHttpResponse::error(
                                    413,
                                    "deliverable exceeds page budget",
                                );
                            }
                            return PluginHttpResponse::ok_json(&page);
                        }
                        if req.query_param("latest") == Some("true") {
                            return PluginHttpResponse::ok_json(&cards.last().as_slice());
                        }
                        PluginHttpResponse::ok_json(&cards)
                    }
                }),
            )?;
        }
        crate::review::register(host, self.0.fixed.clone())
    }
}
