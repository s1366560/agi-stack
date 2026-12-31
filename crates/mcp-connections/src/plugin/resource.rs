//! Reuse the transport pool across activations. Server commands, secrets,
//! lease identifiers and caller identity only come from the bound request.
use super::*;

pub fn register(
    kernel: &HostKernel,
    config_file: PathBuf,
    config_store: Option<Arc<dyn McpConfigStore>>,
    load_device: impl Fn() -> Arc<agistack_automation_control::Device> + Send + Sync + 'static,
) -> RuntimeResult<()> {
    let pool = std::sync::OnceLock::new();
    kernel.register_resource_port(
        MCP_PLUGIN_ID,
        "host.mcp_connections",
        agistack_runtime::manifest::resource_ports::CAP_MCP_CONNECTIONS,
        &["mcp:connections", "secret:self"],
        move |host| {
            let resources = pool.get_or_init(|| {
                let mut shared = Shared::default();
                shared.automation = load_device();
                Arc::new(shared)
            });
            let instance = Instance::new(
                config_file.clone(),
                config_store.clone(),
                Arc::clone(resources),
            );
            async move {
                let is_cloud = host.runtime_profile().eq_ignore_ascii_case("cloud");
                instance
                    .managed
                    .set_secret_store(Arc::new(ScopedHostMcpSecretStore { host: host.clone() }));
                instance.prepare(&host, is_cloud).await?;
                let handler: ResourceHandler = Arc::new(move |_, request, origin| {
                    let host = host.clone();
                    let instance = instance.clone();
                    Box::pin(async move {
                        host.claim_resource_request(&origin)?;
                        let invalid = || {
                            RuntimeError::Other(
                                "MCP operation does not match the original request".into(),
                            )
                        };
                        let op = request
                            .get("op")
                            .and_then(Value::as_str)
                            .ok_or_else(invalid)?;
                        match origin {
                            ResourceOrigin::Route(req) => {
                                let action: Action =
                                    serde_json::from_value(json!(op)).map_err(|_| invalid())?;
                                let (method, right) = match action {
                                    Action::Capabilities | Action::Servers => {
                                        ("GET", "agistack.mcp:read")
                                    }
                                    Action::Disconnect => ("DELETE", "agistack.mcp:manage"),
                                    _ => ("POST", "agistack.mcp:manage"),
                                };
                                if req.method != method {
                                    return Err(invalid());
                                }
                                host.check_principal_permission(&req.principal, right)?;
                                let reply =
                                    apply(&instance, &host, Arc::unwrap_or_clone(req), action)
                                        .await;
                                let value: Value = serde_json::from_slice(reply.body_bytes())
                                    .map_err(|_| invalid())?;
                                Ok(json!({"status":reply.status,"value":value}))
                            }
                            ResourceOrigin::Event(env) => match (op, env.topic.as_str()) {
                                ("catalog", "tools.catalog") => {
                                    let bot = env.source_plugin == "agistack.bot";
                                    if bot
                                        && !(bot_ports::enabled(&host, &[bot_ports::MCP])
                                            && bot_ports::mcp_enabled(&host, &env.to_principal()))
                                    {
                                        return Ok(json!([]));
                                    }
                                    dispatch::catalog(&instance, &host, &env, bot)
                                        .await
                                        .map(Value::Array)
                                }
                                ("invoke", topic) if topic.starts_with("tools.invoke.mcp__") => {
                                    dispatch::invoke(&instance, &host, &env, false).await
                                }
                                ("bot", bot_ports::MCP)
                                    if bot_ports::enabled(&host, &[bot_ports::MCP]) =>
                                {
                                    dispatch::invoke(&instance, &host, &env, true).await
                                }
                                (
                                    "lease",
                                    "mcp.server.connect"
                                    | "mcp.server.disconnect"
                                    | "mcp.server.status",
                                ) => {
                                    sidecars::handle(
                                        &host,
                                        &instance,
                                        Arc::unwrap_or_clone(env),
                                        is_cloud,
                                    )
                                    .await
                                }
                                ("automation", automation::TOPIC) => {
                                    automation::handle(host, instance, Arc::unwrap_or_clone(env))
                                        .await
                                }
                                _ => Err(invalid()),
                            },
                            ResourceOrigin::None => Err(invalid()),
                        }
                    })
                });
                Ok(handler)
            }
        },
    )
}
