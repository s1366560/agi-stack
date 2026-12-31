//! Session target routing, dispatch, tools, and the public device management
//! API. The host port owns the authenticated connection, journal and tunnels.
use agistack_cloud_edge_contracts::{
    transport::{Operation, Reply},
    CloudConnectResponse, CloudConnectionStatusDto, DevicePresenceRequest, DispatchTaskRequest,
    DispatchedTaskDto, ExecutionTarget, UserDeviceDto,
};
use agistack_plugin_sdk::{PluginHttpRequest as Request, PluginHttpResponse as Response};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

#[cfg(test)]
mod tests;

#[cfg(target_arch = "wasm32")]
mod entry {
    use super::*;
    use agistack_cloud_edge_contracts::transport::TOPIC;
    use agistack_plugin_sdk::{
        agistack_plugin, async_trait, AgiStackPlugin, EventEnvelope, GuestHostApi, PluginError,
        PluginManifestV2,
    };

    #[agistack_plugin(CloudEdgeGuestFactory)]
    #[derive(Default)]
    pub struct CloudEdgeGuest;

    #[async_trait(?Send)]
    impl AgiStackPlugin for CloudEdgeGuest {
        fn manifest() -> PluginManifestV2 {
            Self::build_manifest()
        }

        async fn activate(&mut self, _: &GuestHostApi) -> Result<(), PluginError> {
            Ok(())
        }

        async fn handle_route(
            &self,
            req: Request,
            host: &GuestHostApi,
        ) -> Result<Response, PluginError> {
            Ok(render(route(&req, host).await))
        }

        async fn handle_event(
            &self,
            env: EventEnvelope,
            host: &GuestHostApi,
        ) -> Result<Value, PluginError> {
            event(host, &env.topic, &env.tenant_id, env.payload)
                .await
                .map_err(|(_, message)| PluginError::new("device_transport", message))
        }
    }

    impl Port for GuestHostApi {
        async fn call(&self, op: Operation) -> Reply {
            let result = self
                .events_request(TOPIC, json!(op))
                .await
                .map_err(|_| (503, "device transport unavailable".into()))?;
            decode(result)?
        }
    }
}

type Fault = (u16, String);

trait Port {
    async fn call(&self, op: Operation) -> Reply;
}

fn bad(message: &str) -> Fault {
    (400, message.to_owned())
}
fn decode<T: DeserializeOwned>(value: Value) -> Result<T, Fault> {
    serde_json::from_value(value).map_err(|_| (502, "invalid device transport reply".into()))
}
fn payload<T: DeserializeOwned>(req: &Request) -> Result<T, Fault> {
    serde_json::from_slice(&req.body).map_err(|_| bad("invalid request body"))
}
fn render(reply: Reply) -> Response {
    let (status, value) = match reply {
        Ok(v) => (200, v),
        Err((status, message)) => (status, json!({"error":message})),
    };
    Response {
        status,
        headers: [
            ("content-type".into(), "application/json".into()),
            ("cache-control".into(), "no-store".into()),
        ]
        .into(),
        body: serde_json::to_vec(&value).unwrap_or_default(),
    }
}

async fn peers(host: &impl Port) -> Reply {
    let devices: Vec<UserDeviceDto> = decode(host.call(Operation::Peers).await?)?;
    Ok(json!({"devices":devices}))
}

async fn dispatch(host: &impl Port, request: DispatchTaskRequest) -> Reply {
    if request.device_id.trim().is_empty() || request.prompt.trim().is_empty() {
        return Err(bad("a device and prompt are required"));
    }
    let task: DispatchedTaskDto = decode(host.call(Operation::Enqueue { request }).await?)?;
    Ok(json!(task))
}

async fn route(req: &Request, host: &impl Port) -> Reply {
    let parts = req
        .relative_path
        .trim_matches('/')
        .split('/')
        .collect::<Vec<_>>();
    let id = |key| {
        req.path_params
            .get(key)
            .cloned()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| bad("missing resource ID"))
    };
    match (req.method.as_str(), parts.as_slice()) {
        ("GET", ["status"] | ["cloud", "status"] | ["sync", "status"]) => {
            let metrics = host.call(Operation::Metrics).await?;
            let st: CloudConnectionStatusDto = decode(metrics["connection"].clone())?;
            if parts[0] == "sync" {
                return Ok(json!({
                    "enabled":st.connected,"connected":st.connected,"tunnel_state":st.tunnel_state,
                    "runtime_profile":st.runtime_profile,"device_id":st.device_id,
                    "active_dispatched_tasks":metrics["active"],"dropped_frames":metrics["dropped"],"last_error":st.last_error,
                }));
            }
            Ok(json!(st))
        }
        ("GET", ["devices"]) => peers(host).await,
        ("POST", ["devices", "presence"]) => {
            let _: DevicePresenceRequest = payload(req)?;
            let device: UserDeviceDto = decode(host.call(Operation::Presence).await?)?;
            Ok(json!(device))
        }
        ("DELETE", ["devices", _]) => {
            let device_id = id("device_id")?;
            let removed = host
                .call(Operation::Forget {
                    device_id: device_id.clone(),
                })
                .await?;
            Ok(json!({"ok":true,"device_id":device_id,"removed":removed}))
        }
        ("GET", ["tasks"]) => {
            let tasks: Vec<DispatchedTaskDto> = decode(host.call(Operation::Receipts).await?)?;
            Ok(json!({"tasks":tasks}))
        }
        ("POST", ["tasks"]) => dispatch(host, payload(req)?).await,
        ("GET", ["tasks", _]) => {
            let task_id = id("task_id")?;
            let task: Option<DispatchedTaskDto> = decode(
                host.call(Operation::Receipt {
                    task_id: task_id.clone(),
                })
                .await?,
            )?;
            task.map(|task| json!(task))
                .ok_or_else(|| (404, format!("task '{task_id}' not found")))
        }
        ("POST", ["tasks", _, "cancel"]) => {
            let task: DispatchedTaskDto = decode(
                host.call(Operation::Cancel {
                    task_id: id("task_id")?,
                })
                .await?,
            )?;
            Ok(json!(task))
        }
        ("POST", ["tasks", _, "approve"]) => {
            let input = payload::<Value>(req)?;
            let call_id = input["call_id"].as_str().unwrap_or_default().to_owned();
            let decision = input["decision"].as_str().unwrap_or("deny").to_owned();
            host.call(Operation::Resolve {
                task_id: id("task_id")?,
                call_id,
                decision,
            })
            .await?;
            Ok(json!({"ok":true}))
        }
        ("POST", ["cloud", "connect"]) => {
            let result: CloudConnectResponse = decode(host.call(Operation::Bind).await?)?;
            if !req.query.get("interactive").is_some_and(|s| s == "true")
                && !matches!(result, CloudConnectResponse::Bound(_))
            {
                return Err(bad("cloud login could not be completed"));
            }
            Ok(json!(result))
        }
        ("POST", ["cloud", "disconnect"]) => {
            let state: CloudConnectionStatusDto = decode(host.call(Operation::Unbind).await?)?;
            Ok(json!(state))
        }
        ("GET" | "PUT", ["sessions", _, "target"]) => {
            let session_id = id("session_id")?;
            let command = if req.method == "GET" {
                Operation::Target {
                    session_id: session_id.clone(),
                }
            } else {
                Operation::Assign {
                    session_id: session_id.clone(),
                    target: payload(req)?,
                }
            };
            let target: ExecutionTarget = decode(host.call(command).await?)?;
            Ok(json!({"session_id":session_id,"target":target}))
        }
        _ => Err((404, "route not found".into())),
    }
}

async fn event(host: &impl Port, topic: &str, tenant: &str, mut body: Value) -> Reply {
    match topic {
        "tools.catalog" => {
            let mut list = body["tools"].as_array().cloned().unwrap_or_default();
            list.extend(tool_definitions());
            body["tools"] = Value::Array(list);
            Ok(json!({"payload":body}))
        }
        "tools.invoke.list_user_devices" => Ok(json!({"output":peers(host).await?.to_string()})),
        "tools.invoke.dispatch_device_task" => {
            let request = serde_json::from_value(body.get("arguments").cloned().unwrap_or(body))
                .map_err(|_| bad("invalid dispatch arguments"))?;
            let task = dispatch(host, request).await?;
            Ok(json!({"output":serde_json::to_string_pretty(&task).unwrap_or_default()}))
        }
        "agent.execution.dispatch" | "agent.execution.control" => {
            let sid = body["session_id"].as_str().unwrap_or_default();
            if sid.is_empty() || body["tenant_id"].as_str().is_some_and(|t| t != tenant) {
                return Err(bad("execution target scope mismatch"));
            }
            let target: ExecutionTarget = decode(
                host.call(Operation::Target {
                    session_id: sid.into(),
                })
                .await?,
            )?;
            // A local target yields to the next execution handler. A failed
            // remote call must never cause a duplicate local turn.
            if target == ExecutionTarget::Local {
                return Ok(Value::Null);
            }
            let op = if topic == "agent.execution.dispatch" {
                if body["query_only"] == true && body["view"] == "model" {
                    Operation::Model { target }
                } else {
                    if (!body["operation_id"].is_null() && !body["operation_id"].is_string())
                        || body["query_only"] == true
                        || body["has_overrides"] == true
                        || body["has_inline_attachments"] == true
                        || body["attachment_ids"]
                            .as_array()
                            .is_some_and(|v| !v.is_empty())
                    {
                        return Err(bad("unsupported remote request"));
                    }
                    Operation::Send { target }
                }
            } else if body["action"] == "query_operation" {
                if !body["operation_id"].is_string() || !body["task_id"].is_string() {
                    return Err(bad("remote receipt identity missing"));
                }
                Operation::Poll { target }
            } else {
                if !body["expected_turn"].is_null() || !body["operation_id"].is_null() {
                    return Err(bad("remote control task unconfirmed"));
                }
                Operation::Control { target }
            };
            let result = host.call(op).await?;
            if result.is_null() {
                return Err((503, "remote operation unconfirmed".into()));
            }
            Ok(result)
        }
        t if t.starts_with("wire.") => host.call(Operation::Forward).await,
        _ => Err(bad("unsupported edge event")),
    }
}

fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "plugin_id": crate::CLOUD_EDGE_PLUGIN_ID,
            "name": "list_user_devices",
            "description": "List all logged-in devices (Desktop and Web) belonging to the current user, including online status, OS/arch, workspaces, and capabilities.",
            "input_schema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            },
            "read_only": true,
            "mutating": false,
            "elevated": false
        }),
        json!({
            "plugin_id": crate::CLOUD_EDGE_PLUGIN_ID,
            "name": "dispatch_device_task",
            "description": "Dispatch an agent task from Cloud to one of the current user's online client devices (e.g. their Desktop workstation) and return the dispatched task record.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "device_id": { "type": "string", "description": "Target online device_id from list_user_devices" },
                    "prompt": { "type": "string", "description": "Clear instruction for the remote device agent to execute" },
                    "workspace_hint": { "type": "string", "description": "Optional workspace path or label hint on the target device" },
                    "timeout_ms": { "type": "integer", "description": "Optional timeout in milliseconds" }
                },
                "required": ["device_id", "prompt"],
                "additionalProperties": false
            },
            "read_only": false,
            "mutating": true,
            "elevated": false
        }),
    ]
}
