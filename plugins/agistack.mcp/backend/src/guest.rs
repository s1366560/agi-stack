//! Management API, tool discovery and MCP presentation live in the package.
//! Endpoints and credentials stay on the authenticated connection owner.
use agistack_plugin_sdk::{
    agistack_plugin, async_trait, AgiStackPlugin, EventEnvelope, GuestHostApi, PluginError,
    PluginHttpRequest, PluginHttpResponse, PluginManifestV2,
};
use serde_json::{json, Value};

#[agistack_plugin(McpGuestFactory)]
#[derive(Default)]
pub struct McpGuest;

async fn request(host: &GuestHostApi, op: &str) -> Result<Value, PluginError> {
    host.events_request("host.mcp_connections", json!({"op":op}))
        .await
}

fn policy(name: &str, data: Value) -> Result<Value, PluginError> {
    crate::policy::process(name, data).map_err(|e| PluginError::new("invalid_mcp_request", e))
}

#[async_trait(?Send)]
impl AgiStackPlugin for McpGuest {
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
        let path = req
            .relative_path
            .trim_matches('/')
            .split('/')
            .collect::<Vec<_>>();
        let op = match (req.method.as_str(), path.as_slice()) {
            ("GET", ["capabilities"]) => "capabilities",
            ("GET", ["servers"]) => "servers",
            ("POST", ["servers"]) => "connect",
            ("DELETE", ["servers", _]) => "disconnect",
            ("POST", ["servers", _, "reload"]) => "reconnect",
            ("POST", ["execd", "mount"]) => "mount",
            _ => return Ok(PluginHttpResponse::not_found()),
        };
        let mut result = request(host, op).await?;
        let mut value = result["value"].take();
        if op == "capabilities" && result["status"] == 200 {
            let allowed = value["can_manage"] == true;
            let (transports, modes) = match (allowed, value["cloud"] == true) {
                (false, _) => (vec![], vec![]),
                (_, true) => (vec!["http", "ws"], vec!["docker", "ssh"]),
                (_, false) => (vec!["stdio", "http", "ws"], vec!["local", "docker", "ssh"]),
            };
            value = json!({"can_manage":allowed,"transports":transports,"execd_modes":modes});
        }
        Ok(PluginHttpResponse {
            status: result["status"]
                .as_u64()
                .and_then(|s| u16::try_from(s).ok())
                .unwrap_or(503),
            headers: [("content-type".into(), "application/json".into())].into(),
            body: value.to_string().into_bytes(),
        })
    }

    async fn handle_event(
        &self,
        mut env: EventEnvelope,
        host: &GuestHostApi,
    ) -> Result<Value, PluginError> {
        match env.topic.as_str() {
            "tools.catalog" => {
                let entries = policy("mcp.catalog", request(host, "catalog").await?)?;
                let mut tools = env.payload["tools"]
                    .take()
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                tools.extend(entries.as_array().into_iter().flatten().cloned());
                env.payload["tools"] = Value::Array(tools);
                Ok(json!({"payload":env.payload}))
            }
            "mcp.server.connect" | "mcp.server.disconnect" | "mcp.server.status" => {
                request(host, "lease").await
            }
            "mcp.server.automation" => request(host, "automation").await,
            "tools.invoke.bot_mcp" => request(host, "bot").await,
            topic if topic.starts_with("tools.invoke.mcp__") => {
                let args = env
                    .payload
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                policy(
                    "mcp.call",
                    json!({"name":&topic["tools.invoke.".len()..],"arguments":args}),
                )?;
                let mut value = request(host, "invoke").await.map_err(|err| {
                    if err.message.contains("MCP protocol error (") {
                        PluginError::new("protocol_error", "MCP protocol error")
                    } else {
                        err
                    }
                })?;
                let output = policy("mcp.result", json!({"parts":value["parts"].take()}))?;
                let mut response = json!({"output":output});
                if value["media"].as_array().is_some_and(|m| !m.is_empty()) {
                    response["media"] = value["media"].take();
                }
                Ok(response)
            }
            _ => Err(PluginError::new("unknown_mcp_event", "invalid operation")),
        }
    }
}
