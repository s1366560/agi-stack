//! Authenticated tunnel and durable handoff operations. Driver state is held by
//! a single host activation. Authority always comes from the original call.
use crate::{
    cloud_client::{
        hub::HubRequest, proxy::ExecutionRoute, CloudEdgeClient, RemoteTurn, SharedCloudEdgeClient,
    },
    device_registry::{DeviceRegistry, SharedDeviceRegistry},
    relay::spawn_relay_subscriber,
    task_dispatcher::{SharedTaskDispatcher, TaskDispatcher},
    tunnel_server::handle_device_tunnel,
    DeviceTunnelRelayPort, CLOUD_EDGE_PLUGIN_ID,
};
use agistack_cloud_edge_contracts::{
    transport::{Operation, Reply, CAPABILITY, TOPIC},
    ConnectCloudRequest, DevicePresenceRequest, DispatchTaskRequest, ExecutionTarget,
};
use agistack_runtime::{
    host_api::ResourceHandler, HostKernel, PrincipalContext, ResourceOrigin, RuntimeResult,
    ScopedHostApi,
};
use serde_json::{json, Value};
use std::sync::Arc;

const READ: &str = "agistack.cloud-edge:read";
const DISPATCH: &str = "agistack.cloud-edge:dispatch";
const CONNECT: &str = "agistack.cloud-edge:connect";
type Fault = (u16, String);

pub fn register(
    kernel: &HostKernel,
    profile: String,
    relay: Option<Arc<dyn DeviceTunnelRelayPort>>,
) -> RuntimeResult<()> {
    kernel.register_resource_port(
        CLOUD_EDGE_PLUGIN_ID,
        TOPIC,
        CAPABILITY,
        &[
            "secret:self",
            "storage:kv:self",
            "storage:journal:self",
            "device:transport",
        ],
        move |host| attach(host, profile.clone(), relay.clone()),
    )
}

struct Transport {
    host: ScopedHostApi,
    client: SharedCloudEdgeClient,
    devices: SharedDeviceRegistry,
    tasks: SharedTaskDispatcher,
    cloud: bool,
}

async fn attach(
    host: ScopedHostApi,
    profile: String,
    relay: Option<Arc<dyn DeviceTunnelRelayPort>>,
) -> RuntimeResult<ResourceHandler> {
    let cloud = profile.eq_ignore_ascii_case("cloud");
    let mut registry = DeviceRegistry::new(host.clone());
    if let Some(relay) = &relay {
        registry = registry.with_tunnel_relay(relay.clone());
    }
    let devices = Arc::new(registry);
    let tasks = Arc::new(TaskDispatcher::new(host.clone(), devices.clone()));
    let client = Arc::new(CloudEdgeClient::new(host.clone(), profile)?);
    let settings = client.clone();
    if let Some(allow) = host.settings_get()["allow_remote_dispatch"].as_bool() {
        settings.set_allow_remote_dispatch(allow);
    }
    host.on_settings_change(move |config| {
        if let Some(allow) = config["allow_remote_dispatch"].as_bool() {
            settings.set_allow_remote_dispatch(allow);
        }
    });
    let auth = host.clone();
    let peers = devices.clone();
    let delivery = tasks.clone();
    host.ws_register_with_journal("/device-tunnel", move |session, journal| {
        let driver = auth.clone();
        let peers = peers.clone();
        let delivery = delivery.clone();
        async move {
            if driver.is_current()
                && driver
                    .require_capability(&session.principal.tenant_id, "device:transport")
                    .is_ok()
            {
                handle_device_tunnel(session, peers, delivery, journal.ok()).await;
            }
        }
    })?;
    let listener = match relay {
        Some(relay) => {
            let rx = relay.subscribe().await?;
            Some((relay, rx))
        }
        None => None,
    };
    let published = host.clone();
    let reaper = devices.clone();
    let active = client.clone();
    host.on_published(move || async move {
        if let Some((relay, rx)) = listener {
            let task = spawn_relay_subscriber(reaper.clone(), relay, rx);
            published.on_dispose_sync(move || task.abort());
        }
        let task = tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(15));
            loop {
                interval.tick().await;
                let _ = reaper.reap_stale(reaper.heartbeat_ttl_secs()).await;
            }
        });
        published.on_dispose_sync(move || task.abort());
        if !cloud {
            if active.init_identity().await.is_err() {
                active.set_tunnel_state(
                    "disconnected",
                    Some("device identity storage unavailable".into()),
                );
                return;
            }
            active.restore_binding().await;
        }
    })?;
    let closing = client.clone();
    host.on_dispose_async(move || async move {
        closing.shutdown().await;
    });
    let transport = Arc::new(Transport {
        host,
        devices,
        tasks,
        client,
        cloud,
    });
    Ok(Arc::new(move |caller, request, origin| {
        let driver = transport.clone();
        Box::pin(async move {
            let reply = match serde_json::from_value(request) {
                Ok(op) => driver.execute(&caller, origin, op).await,
                Err(_) => Err((400, "invalid transport operation".into())),
            };
            Ok(json!(reply))
        })
    }))
}

fn denied() -> Fault {
    (403, "device transport denied".into())
}
fn invalid(e: impl std::fmt::Display) -> Fault {
    (400, e.to_string())
}
fn unavailable(_: impl std::fmt::Display) -> Fault {
    (503, "remote operation unconfirmed".into())
}

impl Transport {
    async fn execute(
        &self,
        caller: &PrincipalContext,
        origin: ResourceOrigin,
        op: Operation,
    ) -> Reply {
        use Operation::*;
        if !self.host.resource_execution_active()
            || (!self.host.is_current()
                && matches!(op, Bind | Unbind | Presence | Forget { .. } | Assign { .. }))
            || self
                .host
                .require_capability(&caller.tenant_id, "device:transport")
                .is_err()
        {
            return Err(denied());
        }
        let permission = match op {
            Bind | Unbind | Presence | Forget { .. } => CONNECT,
            Enqueue { .. } | Cancel { .. } | Resolve { .. } | Assign { .. } => DISPATCH,
            _ => READ,
        };
        if matches!(
            op,
            Bind | Unbind
                | Presence
                | Forget { .. }
                | Assign { .. }
                | Enqueue { .. }
                | Cancel { .. }
                | Resolve { .. }
                | Send { .. }
                | Control { .. }
                | Forward
        ) {
            self.host
                .claim_resource_request(&origin)
                .map_err(|_| denied())?;
        }
        let journal = match &origin {
            ResourceOrigin::Route(req)
                if req.plugin_id == CLOUD_EDGE_PLUGIN_ID && &req.principal == caller =>
            {
                if self
                    .host
                    .check_principal_permission(caller, permission)
                    .is_err()
                    || !matches_route(req, &op)
                {
                    return Err(denied());
                }
                self.host
                    .bind_journal_caller(permission, &self.host.journal_caller_from_route(caller))
            }
            ResourceOrigin::Event(env)
                if env.tenant_id == caller.tenant_id
                    && env.user_id == caller.user_id
                    && env.to_principal().role == caller.role =>
            {
                match (&op, env.topic.as_str()) {
                    (Forward, topic) if topic.starts_with("wire.") => {
                        self.client.forward_wire_frame(topic, &env.payload);
                        return Ok(Value::Null);
                    }
                    (Peers, "tools.invoke.list_user_devices") => {}
                    (Enqueue { request }, "tools.invoke.dispatch_device_task") => {
                        let raw = env.payload.get("arguments").unwrap_or(&env.payload);
                        if !same_dispatch(raw, request) {
                            return Err(denied());
                        }
                    }
                    (Target { .. } | Model { .. } | Send { .. }, "agent.execution.dispatch")
                    | (Target { .. } | Poll { .. } | Control { .. }, "agent.execution.control") => {
                        return self.remote(env, op).await;
                    }
                    _ => return Err(denied()),
                }
                self.host
                    .bind_journal_caller(permission, &self.host.journal_caller_from_event(env))
            }
            _ => return Err(denied()),
        }
        .map(|(j, _, _)| j);
        let p = if matches!(origin, ResourceOrigin::Event(_)) {
            journal
                .as_ref()
                .map_err(|_| denied())?
                .bound_principal()
                .map_err(|_| denied())?
        } else {
            caller.clone()
        };
        let raw = match &origin {
            ResourceOrigin::Route(req) => req.body.as_slice(),
            _ => &[],
        };
        let bound = || journal.as_ref().map_err(|_| denied());
        match op {
            Metrics if self.client.owns_binding(&p) => Ok(json!({
                "connection":self.client.status(),
                "active":self.client.active_dispatched_task_count(),"dropped":self.devices.dropped_frames(),
            })),
            Bind if !self.cloud => {
                let request: ConnectCloudRequest = serde_json::from_slice(raw).map_err(invalid)?;
                Ok(json!(self
                    .client
                    .connect(&p, request)
                    .await
                    .map_err(invalid)?))
            }
            Unbind if !self.cloud && self.client.owns_binding(&p) => {
                Ok(json!(self.client.disconnect().await))
            }
            Presence => {
                let request: DevicePresenceRequest =
                    serde_json::from_slice(raw).map_err(invalid)?;
                Ok(json!(self
                    .devices
                    .record_web_presence(&p, request)
                    .await
                    .map_err(invalid)?))
            }
            Target { session_id } => Ok(json!(self
                .client
                .get_session_target(&p.tenant_id, &session_id, journal.as_ref().ok())
                .await
                .map_err(unavailable)?)),
            Assign { session_id, target } => Ok(json!(self
                .client
                .set_session_target(&p.tenant_id, &session_id, target, journal)
                .await
                .map_err(invalid)?)),
            Peers => match self.forward(&p, HubRequest::Devices).await? {
                Some(v) => Ok(v["devices"].clone()),
                None => Ok(json!(self
                    .devices
                    .visible_devices(&p, journal.as_ref().ok())
                    .await
                    .map_err(unavailable)?)),
            },
            Forget { device_id } => match self.forward(&p, HubRequest::Forget(&device_id)).await? {
                Some(v) => Ok(v["removed"].clone()),
                None => Ok(json!(self
                    .devices
                    .forget_with_journal(&p, bound()?, &device_id)
                    .await
                    .map_err(invalid)?)),
            },
            Enqueue { request } => {
                let j = bound()?;
                match self.forward(&p, HubRequest::Dispatch(&request)).await? {
                    Some(v) => Ok(v),
                    None => Ok(json!(self
                        .tasks
                        .dispatch_task(&p, j, request)
                        .await
                        .map_err(invalid)?)),
                }
            }
            Receipts => {
                let j = bound()?;
                match self.forward(&p, HubRequest::Tasks).await? {
                    Some(v) => Ok(v["tasks"].clone()),
                    None => Ok(json!(self
                        .tasks
                        .list_tasks(&p, j)
                        .await
                        .map_err(unavailable)?)),
                }
            }
            Receipt { task_id } => {
                let j = bound()?;
                match self.forward(&p, HubRequest::Task(&task_id)).await? {
                    Some(v) => Ok(v),
                    None => Ok(json!(self
                        .tasks
                        .get_task(&p, j, &task_id)
                        .await
                        .map_err(unavailable)?)),
                }
            }
            Cancel { task_id } => {
                let j = bound()?;
                match self.forward(&p, HubRequest::Cancel(&task_id)).await? {
                    Some(v) => Ok(v),
                    None => Ok(json!(self
                        .tasks
                        .cancel_task(&p, j, &task_id)
                        .await
                        .map_err(invalid)?)),
                }
            }
            Resolve {
                task_id,
                call_id,
                decision,
            } => {
                self.tasks
                    .resolve_approval(&p, bound()?, &task_id, call_id, decision)
                    .await
                    .map_err(invalid)?;
                Ok(Value::Null)
            }
            _ => Err(denied()),
        }
    }

    async fn forward(
        &self,
        p: &PrincipalContext,
        request: HubRequest<'_>,
    ) -> Result<Option<Value>, Fault> {
        self.client
            .forward(p, request)
            .await
            .map_err(|code| (code, "cloud device request unconfirmed".into()))
    }
}

// Reject requests the transport cannot preserve. A guest cannot reinterpret
// an inspection or strip unsupported inputs from the bound user message.
fn valid_dispatch_body(body: &Value) -> bool {
    (body["operation_id"].is_null() || body["operation_id"].is_string())
        && body["query_only"] != true
        && body["has_overrides"] != true
        && body["has_inline_attachments"] != true
        && (body["attachment_ids"].is_null()
            || body["attachment_ids"].as_array().is_some_and(Vec::is_empty))
}

fn same_dispatch(value: &Value, expected: &DispatchTaskRequest) -> bool {
    serde_json::from_value::<DispatchTaskRequest>(value.clone())
        .is_ok_and(|received| json!(received) == json!(expected))
}

fn matches_route(req: &agistack_runtime::PluginHttpRequest, op: &Operation) -> bool {
    use Operation::*;
    let path = req
        .relative_path
        .trim_matches('/')
        .split('/')
        .collect::<Vec<_>>();
    let param = |key: &str, id: &String| req.path_params.get(key) == Some(id);
    let body = || serde_json::from_slice::<Value>(&req.body).unwrap_or_default();
    match (req.method.as_str(), path.as_slice(), op) {
        ("GET", ["status"] | ["sync", "status"] | ["cloud", "status"], Metrics)
        | ("GET", ["devices"], Peers)
        | ("POST", ["devices", "presence"], Presence)
        | ("GET", ["tasks"], Receipts)
        | ("POST", ["cloud", "connect"], Bind)
        | ("POST", ["cloud", "disconnect"], Unbind) => true,
        ("POST", ["tasks"], Enqueue { request }) => same_dispatch(&body(), request),
        ("DELETE", ["devices", _], Forget { device_id }) => param("device_id", device_id),
        ("GET", ["tasks", _], Receipt { task_id })
        | ("POST", ["tasks", _, "cancel"], Cancel { task_id }) => param("task_id", task_id),
        (
            "POST",
            ["tasks", _, "approve"],
            Resolve {
                task_id,
                call_id,
                decision,
            },
        ) => {
            let original = body();
            param("task_id", task_id)
                && original["call_id"].as_str().unwrap_or_default() == call_id
                && original["decision"].as_str().unwrap_or("deny") == decision
        }
        ("GET", ["sessions", _, "target"], Target { session_id }) => {
            param("session_id", session_id)
        }
        ("PUT", ["sessions", _, "target"], Assign { session_id, target }) => {
            param("session_id", session_id)
                && serde_json::from_slice::<ExecutionTarget>(&req.body).is_ok_and(|t| &t == target)
        }
        _ => false,
    }
}

impl Transport {
    async fn remote(&self, env: &agistack_runtime::EventEnvelope, op: Operation) -> Reply {
        let body = &env.payload;
        let sid = body["session_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(denied)?;
        if body["tenant_id"]
            .as_str()
            .is_some_and(|id| id != env.tenant_id)
        {
            return Err(denied());
        }
        let journal = self
            .host
            .bind_journal_caller(READ, &self.host.journal_caller_from_event(env))
            .map(|(j, _, _)| j);
        let target = self
            .client
            .get_session_target(&env.tenant_id, sid, journal.as_ref().ok())
            .await
            .map_err(unavailable)?;
        if let Operation::Target { session_id } = &op {
            if session_id != sid {
                return Err(denied());
            }
            return Ok(json!(target));
        }
        if target == ExecutionTarget::Local {
            return Err(denied());
        }
        let route = ExecutionRoute {
            client: &self.client,
            tasks: &self.tasks,
            principal: env.to_principal(),
            sid,
            target: &target,
            journal,
        };
        match op {
            Operation::Model { target: expected }
                if expected == target && body["query_only"] == true && body["view"] == "model" =>
            {
                Ok(json!(self
                    .client
                    .destination_model(
                        &route.principal,
                        &self.devices,
                        route.journal.as_ref().ok(),
                        &target
                    )
                    .await
                    .map_err(unavailable)?))
            }
            Operation::Send { target: expected }
                if expected == target && valid_dispatch_body(body) =>
            {
                route
                    .turn(RemoteTurn::Dispatch {
                        message: body["message"].as_str().unwrap_or_default(),
                        preset_id: body["preset_id"].as_str(),
                        operation_id: body["operation_id"].as_str(),
                    })
                    .await
                    .map_err(unavailable)
            }
            Operation::Poll { target: expected }
                if expected == target && body["action"] == "query_operation" =>
            {
                route
                    .turn(RemoteTurn::Query {
                        task_id: body["task_id"].as_str().ok_or_else(denied)?,
                        operation_id: body["operation_id"].as_str().ok_or_else(denied)?,
                        include_final_text: env.source_plugin == "agistack.agent-runtime"
                            && body["include_final_text"] == true,
                    })
                    .await
                    .map_err(unavailable)
            }
            Operation::Control { target: expected }
                if expected == target
                    && body["action"] != "query_operation"
                    && body["expected_turn"].is_null()
                    && body["operation_id"].is_null() =>
            {
                route
                    .control(
                        body["action"].as_str().unwrap_or_default(),
                        body["message"].as_str(),
                    )
                    .await
                    .map_err(unavailable)
            }
            _ => Err(denied()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dispatch_must_not_drop_model_overrides_or_attachment_inputs() {
        assert!(valid_dispatch_body(
            &json!({"message":"hello","operation_id":"op","attachment_ids":[]})
        ));
        for body in [
            json!({"query_only":true,"view":"model"}),
            json!({"has_overrides":true}),
            json!({"has_inline_attachments":true}),
            json!({"attachment_ids":["item"]}),
            json!({"operation_id":33}),
            json!({"attachment_ids":"bad-input"}),
        ] {
            assert!(!valid_dispatch_body(&body));
        }
    }

    #[test]
    fn a_device_lookup_cannot_select_dispatch_or_another_target() {
        let mut request = agistack_runtime::PluginHttpRequest {
            principal: PrincipalContext::local_desktop(),
            method: "GET".into(),
            plugin_id: CLOUD_EDGE_PLUGIN_ID.into(),
            relative_path: "/sessions/s/target".into(),
            full_path: String::new(),
            path_params: [("session_id".into(), "s".into())].into(),
            query: Default::default(),
            headers: Default::default(),
            body: br#"{"mode":"cloud"}"#.to_vec(),
            trace_id: "request".into(),
        };
        let set = Operation::Assign {
            session_id: "s".into(),
            target: ExecutionTarget::Cloud,
        };
        assert!(!matches_route(&request, &set));
        assert!(!matches_route(
            &request,
            &Operation::Target {
                session_id: "other".into()
            }
        ));
        request.method = "PUT".into();
        assert!(matches_route(&request, &set));
        request.body = br#"{"mode":"local"}"#.to_vec();
        assert!(!matches_route(&request, &set));
    }
}
