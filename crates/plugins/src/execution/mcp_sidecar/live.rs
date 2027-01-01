//! One typed lease per mount. Workspace notifications are invalidations only.
//! Roots are always obtained directly from the active workspace authority.
use super::*;
use std::{collections::BTreeMap, sync::Weak};

const CAP_DEV_WORKSPACE: &str = "capability:dev-workspace";
const CONNECT: &str = "mcp.server.connect";
const DISCONNECT: &str = "mcp.server.disconnect";

#[derive(Default)]
struct Connection {
    program_status: Option<status::SidecarProgramDto>,
    active_bindings: Option<Value>,
    cleanup_registered: bool,
    error: Option<&'static str>,
    // Only a confirmed empty catalog or an already spawned peer closing
    // during the handshake can represent an unchanged offline installation.
    offline: bool,
    workspace: Option<(String, u64)>,
    workspace_provider: Option<String>,
}

// Each manager tracks its own published mount. Only a singleton optional
// server can be compared without dropping a sibling's readiness constraint.
#[derive(Clone, Default)]
pub(crate) struct PublishedSidecars(Arc<std::sync::Mutex<BTreeMap<String, Weak<LiveSidecar>>>>);

impl PublishedSidecars {
    pub(super) async fn prepare(
        &self,
        server: &Arc<LiveSidecar>,
        replacing: bool,
        required: bool,
    ) -> RuntimeResult<()> {
        let manifest = server.host.manifest();
        let optional = !required
            && manifest.runtime.kind == PluginRuntimeKind::Mcp
            && manifest.runtime.mcp_servers.len() == 1;
        let id = server.host.plugin_id().to_owned();
        let current = server.state.lock().await;
        let mut held = None;
        if let Some(code) = current.error.filter(|_| required || replacing) {
            if optional && current.offline {
                let old = self
                    .0
                    .lock()
                    .ok()
                    .and_then(|map| map.get(&id)?.upgrade())
                    .filter(|old| server.same_target(old));
                if let Some(old) = old {
                    let guard = tokio::time::timeout(
                        std::time::Duration::from_millis(1500),
                        old.state.clone().lock_owned(),
                    )
                    .await
                    .ok();
                    held = guard.filter(|prior| {
                        prior.offline
                            && prior.error == current.error
                            && prior.active_bindings == current.active_bindings
                            && prior.workspace == current.workspace
                            && prior.workspace_provider == current.workspace_provider
                    });
                }
            }
            if held.is_none() {
                let action = if replacing {
                    "replacement deferred"
                } else {
                    "activation failed"
                };
                return Err(agistack_runtime::RuntimeError::Other(format!(
                    "MCP sidecar '{}' not ready ({code}): {action}",
                    server.lease.name
                )));
            }
        }
        if !optional {
            return Ok(());
        }
        // Keep a workspace refresh from restoring the old connection between
        // comparison and cutover. Register synchronously inside `seal()` under
        // `host.lifecycle` lock so adjacent commits cannot invert sidecar pointers.
        // A discarded draft drops this closure and releases `held` immediately.
        let published = self.clone();
        let weak = Arc::downgrade(server);
        server.host.on_committed(move || {
            drop(held);
            let mut entries = published.0.lock().unwrap_or_else(|e| e.into_inner());
            entries.retain(|_, value| value.strong_count() != 0);
            entries.insert(id, weak);
        })
    }
}

pub(super) struct LiveSidecar {
    host: ScopedHostApi,
    resolved: ResolvedMcpServer,
    scoped: bool,
    lease: McpSidecarRequest,
    state: Arc<Mutex<Connection>>,
}

impl LiveSidecar {
    fn same_target(&self, old: &Self) -> bool {
        if old.host.effects().state() != agistack_runtime::EffectState::Active
            || old.host.has_published_replacement()
            || !self.host.manifest().runtime.parallel
            || !self.resolved.config["program_sha256"].is_string()
        {
            return false;
        }
        let new = &self.host.manifest().runtime.mcp_servers[0];
        let before = &old.host.manifest().runtime.mcp_servers[0];
        let Some(program) = new["program"].as_str() else {
            return false;
        };
        if before["sidecar_bin"] != program
            || before["workspace_snapshot"] != new["workspace_snapshot"]
            || (!old.resolved.config["program_sha256"].is_string()
                && old.resolved.command.as_deref() != Some(&resolve_sidecar_bin("", program)))
        {
            return false;
        }
        // Compare the effective invocation after settings expansion. A signed
        // program has a new private pathname and digest for every release.
        let target = |server: &Self| {
            let (mut config, _) = server.invocation();
            if let Some(object) = config.as_object_mut() {
                object.remove("program_sha256");
                object.remove("command");
                // These attest the signed launch mechanism, not a target.
                // The effective args, environment and workspace must agree.
                object.remove("desktop_program");
                object.remove("restricted_program");
            }
            config
        };
        target(self) == target(old)
    }

    // Only re-expand manifest-declared bindings. Never accept a command, an
    // arbitrary environment key or a working directory from the form.
    fn binding(&self) -> Option<&Value> {
        self.host.manifest().runtime.mcp_servers.iter().find(|raw| {
            raw["name"] == self.lease.name
                && raw["program"].is_string()
                && (raw["desktop_profile"].is_string()
                    || raw["args_from_settings"].is_array()
                    || raw["env_from_settings"].is_object())
        })
    }

    fn invocation(&self) -> (Value, bool) {
        let mut config = self.resolved.config.clone();
        if let Some(raw) = self.binding() {
            let Some(next) =
                resolve_mcp_server_config(raw, &self.lease.plugin_id, &self.host.settings_get())
            else {
                return (config, true);
            };
            for key in ["args", "env"] {
                if let Some(value) = next.config.get(key) {
                    config[key] = value.clone();
                } else if let Some(object) = config.as_object_mut() {
                    object.remove(key);
                }
            }
            return (config, next.override_denied);
        }
        (config, self.resolved.override_denied)
    }

    pub(super) async fn mount(
        host: &ScopedHostApi,
        plugin_id: &str,
        resolved: ResolvedMcpServer,
        scoped: bool,
        replacing: bool,
    ) -> RuntimeResult<Arc<Self>> {
        let this = Arc::new(Self {
            host: host.clone(),
            lease: McpSidecarRequest {
                plugin_id: plugin_id.to_string(),
                instance_id: uuid::Uuid::new_v4().to_string(),
                name: resolved.name.clone(),
                replacing: false,
                config: None,
            },
            resolved,
            scoped,
            state: Default::default(),
        });
        if this.binding().is_some() {
            let weak = Arc::downgrade(&this);
            let runtime = tokio::runtime::Handle::current();
            host.on_settings_change(move |_| {
                if let Some(server) = weak.upgrade() {
                    runtime.spawn(async move {
                        if server.host.effects().state() == agistack_runtime::EffectState::Active
                            && !server.host.has_published_replacement()
                        {
                            server.refresh(false).await;
                        }
                    });
                }
            });
        }
        if scoped {
            for topic in [
                "workspace.switched",
                "workspace.reload",
                "host.plugin.activated",
                "host.plugin.deactivated",
            ] {
                let server = Arc::clone(&this);
                let host_sub = host.clone();
                host.events_subscribe(
                    topic,
                    "*",
                    Arc::new(move |event| {
                        let server = Arc::clone(&server);
                        let host_sub = host_sub.clone();
                        Box::pin(async move {
                            let workspace = event.caller_superadmin
                                && host_sub.is_capability_provider(
                                    &event.source_plugin,
                                    CAP_DEV_WORKSPACE,
                                );
                            let lifecycle = event.source_plugin == "host"
                                && event.payload["plugin_id"].as_str().is_some_and(|pid| {
                                    host_sub.is_capability_provider(pid, CAP_DEV_WORKSPACE)
                                        || event.topic == "host.plugin.deactivated"
                                });
                            if workspace || lifecycle {
                                server.refresh(false).await;
                            }
                        })
                    }),
                )?;
            }
        }
        this.refresh(replacing).await;
        Ok(this)
    }

    async fn refresh(&self, replacing: bool) {
        let scoped = self.scoped;
        let mut state = self.state.lock().await;
        state.offline = false;
        state.program_status = None;
        let system = PrincipalContext::system();
        let (mut config, denied) = self.invocation();
        let host = &self.host;
        if denied {
            self.invalidate(&mut state, "program_override_denied").await;
            return;
        }
        if self.binding().is_some() {
            let bindings = json!([config["args"], config["env"]]);
            if state
                .active_bindings
                .as_ref()
                .is_some_and(|previous| previous != &bindings)
            {
                // Changing arguments must never retarget a live lease. Retire it first, even if
                // the new executable is unavailable, so the old server cannot answer by mistake.
                self.invalidate(&mut state, "reconnecting").await;
                if state.error == Some("disconnect_denied") {
                    return;
                }
            }
            state.active_bindings = Some(bindings);
        }
        state.workspace = None;
        state.workspace_provider = None;
        if scoped {
            let Some(ws_provider) = host.primary_provider_for(CAP_DEV_WORKSPACE) else {
                state.workspace_provider = None;
                self.invalidate(&mut state, "workspace_unavailable").await;
                return;
            };
            state.workspace_provider = Some(ws_provider.clone());
            let reply = host
                .events_request_to(&system, &ws_provider, "workspace.snapshot", json!({}))
                .await
                .ok();
            let root = reply.as_ref().and_then(|r| r["root"].as_str());
            let revision = reply.as_ref().and_then(|r| r["revision"].as_u64());
            let (Some(root), Some(revision)) =
                (root.filter(|r| !r.is_empty()), revision.filter(|r| *r > 0))
            else {
                self.invalidate(&mut state, "workspace_unavailable").await;
                return;
            };
            state.workspace = Some((root.to_owned(), revision));
            config["cwd"] = json!(root);
            config["workspace_revision"] = json!(revision);
        }
        let request = McpSidecarRequest {
            config: Some(config),
            replacing,
            ..self.lease.clone()
        };
        let reply = if state.cleanup_registered {
            // The original cleanup envelope is still bound to this lease.
            host.events_request(&system, CONNECT, json!(request)).await
        } else {
            host.events_request_with_cleanup(
                &system,
                CONNECT,
                json!(request),
                DISCONNECT,
                json!(&self.lease),
            )
            .await
        };
        // A no-tools response is a successful RPC. Its disposal hook stays
        // registered even if we invalidate the catalog until the next snapshot.
        state.cleanup_registered |= reply.is_ok();
        state.program_status = reply
            .as_ref()
            .ok()
            .and_then(|r| status::SidecarProgramDto::parse(&r["program_status"]));
        state.error = match reply {
            Ok(reply) if reply["connected"] == true && reply["tool_count"].is_u64() => {
                (reply["tool_count"] == 0).then_some("no_tools")
            }
            Ok(reply) if reply["error"] == "no_tools" => {
                state.offline = reply["connected"] == false && reply["tool_count"] == 0;
                Some("no_tools")
            }
            Err(agistack_runtime::RuntimeError::Other(s))
                if s == "MCP desktop browser unavailable" =>
            {
                state.offline = true;
                Some("browser_unavailable")
            }
            Err(agistack_runtime::RuntimeError::Other(s))
                if s == "MCP sidecar closed during handshake" =>
            {
                state.offline = true;
                Some("connection_failed")
            }
            Err(agistack_runtime::RuntimeError::PermissionDenied { .. }) => {
                Some("permission_denied")
            }
            _ => Some("connection_failed"),
        };
        if let Some(code) = state.error {
            if scoped {
                self.invalidate(&mut state, code).await;
            }
            tracing::warn!(plugin = %self.lease.plugin_id, server = %self.lease.name, code, "MCP sidecar unavailable");
        }
    }

    // Reconnect atomically on success. Only invalidate on failure, so requests
    // already assigned to the previous root can finish on their own client.
    async fn invalidate(&self, state: &mut Connection, code: &'static str) {
        state.error = Some(code);
        if state.cleanup_registered
            && self
                .host
                .events_request(&PrincipalContext::system(), DISCONNECT, json!(&self.lease))
                .await
                .is_err()
        {
            state.offline = false;
            state.error = Some("disconnect_denied");
        }
    }

    /// A retry never accepts a new peer, executable, environment or root.
    pub(super) fn register_reconnect(self: &Arc<Self>) -> RuntimeResult<()> {
        let server = self.clone();
        self.host.routes_register(
            "POST",
            "/reconnect",
            route_handler(move |req| {
                let server = server.clone();
                async move {
                    if server
                        .host
                        .check_principal_permission(&req.principal, "agistack.mcp:manage")
                        .is_err()
                        || server.host.has_published_replacement()
                    {
                        return PluginHttpResponse::error(403, "RECONNECT_DENIED");
                    }
                    if !req.query.is_empty()
                        || !req.body.is_empty()
                            && !matches!(req.json_value(), Ok(Value::Object(map)) if map.is_empty())
                    {
                        return PluginHttpResponse::error(400, "INVALID_OPERATION");
                    }
                    let mut status = server.status(&req.principal).await;
                    if !status.connected && status.retryable {
                        server.refresh(false).await;
                        status = server.status(&req.principal).await;
                    }
                    PluginHttpResponse::ok_json(&status).with_header("Cache-Control", "no-store")
                }
            }),
        )?;
        Ok(())
    }

    /// Forward only the mounted lease. Never accept a peer name, an actor or
    /// an execution identity from the renderer. The owner validates the command.
    pub(super) fn register_control(self: &Arc<Self>) -> RuntimeResult<()> {
        for route in self
            .host
            .manifest()
            .routes
            .iter()
            .filter(|r| r.path == "/automation")
        {
            let write = route.method == "POST";
            let server = self.clone();
            self.host.routes_register(
                &route.method,
                &route.path,
                route_handler(move |req| {
                    let server = server.clone();
                    async move {
                        let command = if write {
                            let Ok(body @ Value::Object(_)) = req.json_value() else {
                                return PluginHttpResponse::error(400, "INVALID_OPERATION");
                            };
                            body
                        } else {
                            Value::Null
                        };
                        let payload = json!({"lease":server.lease,"command":command});
                        match server
                            .host
                            .events_request(&req.principal, "mcp.server.automation", payload)
                            .await
                        {
                            Ok(data) => PluginHttpResponse::ok_json(&data)
                                .with_header("Cache-Control", "no-store"),
                            Err(agistack_runtime::RuntimeError::PermissionDenied { .. }) => {
                                PluginHttpResponse::error(403, "CONTROL_DENIED")
                            }
                            Err(agistack_runtime::RuntimeError::Other(code))
                                if code == "STALE_TARGET" =>
                            {
                                PluginHttpResponse::error(409, "STALE_TARGET")
                            }
                            Err(_) => PluginHttpResponse::error(503, "CONTROL_UNAVAILABLE"),
                        }
                    }
                }),
            )?;
        }
        Ok(())
    }

    pub(super) async fn status(&self, principal: &PrincipalContext) -> status::SidecarServerDto {
        let (mut error, workspace_revision, program_status) = {
            let state = self.state.lock().await;
            let mut error = state.error;
            // Settings notifications are asynchronous. Avoid reporting the last invocation as current
            // in the brief interval between committing the form and the reconnect acquiring this lock.
            if self.binding().is_some() {
                let (config, denied) = self.invocation();
                if denied {
                    error = Some("program_override_denied");
                } else if state.active_bindings.as_ref()
                    != Some(&json!([config["args"], config["env"]]))
                    && error != Some("disconnect_denied")
                {
                    error = Some("reconnecting");
                }
            }
            (
                error,
                state.workspace.as_ref().map(|(_, revision)| *revision),
                state.program_status.clone(),
            )
        };
        let mut tool_count = 0;
        if error.is_none() {
            match self
                .host
                .events_request(principal, "mcp.server.status", json!(&self.lease))
                .await
            {
                Ok(status) if status["connected"] == true => {
                    tool_count = status["tool_count"].as_u64().unwrap_or_default();
                }
                Ok(_) => error = Some("disconnected"),
                Err(_) => error = Some("status_unavailable"),
            }
        }
        status::SidecarServerDto {
            name: self.lease.name.clone(),
            command: self
                .resolved
                .command
                .as_deref()
                .and_then(|p| std::path::Path::new(p).file_name())
                .and_then(|s| s.to_str())
                .map(str::to_owned),
            connected: error.is_none(),
            error,
            retryable: error.is_some() && error != Some("permission_denied"),
            tool_count: u32::try_from(tool_count).unwrap_or(u32::MAX),
            workspace_revision,
            program_sha256: self
                .resolved
                .config
                .get("program_sha256")
                .and_then(Value::as_str)
                .map(str::to_owned),
            program_status: if matches!(error, Some("reconnecting" | "program_override_denied")) {
                None
            } else {
                program_status
            },
        }
    }
}
