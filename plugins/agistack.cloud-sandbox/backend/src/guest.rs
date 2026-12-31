//! Independent HTTP and orchestration layer. Driver credentials, handles and
//! workspace authorization never cross the resource port into the guest.
use agistack_cloud_sandbox_contracts::{
    resource::{Configuration, Failure, Operation, Scope},
    CloudSandboxInstanceDto, CloudSandboxStatusDto, CloudWorkspaceDetailDto, CloudWorkspaceDto,
    CloudWorkspaceListResponse, CloudWorkspaceVmSnapshotDto, CloudWorkspaceVolumeVersionDto,
    ConfigureCloudSandboxRequest, CreateWorkspaceVmSnapshotRequest, DeleteWorkspaceResponse,
    RecordWorkspaceVolumeVersionRequest, RecoverWorkspaceRequest, SandboxProviderCapabilitiesDto,
    SandboxProviderSummaryDto, TestCloudSandboxResponse,
};
use agistack_plugin_sdk::{PluginHttpRequest as Request, PluginHttpResponse as Response};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};

mod config;
#[cfg(test)]
mod tests;
mod workspaces;

type Outcome<T> = Result<T, Response>;

trait Port {
    async fn call(&self, op: Operation) -> Outcome<Value>;
    async fn rebound(&self, payload: Value);
}

#[cfg(target_arch = "wasm32")]
mod entry {
    use super::*;
    use agistack_cloud_sandbox_contracts::resource::{Reply, TOPIC};
    use agistack_plugin_sdk::{
        agistack_plugin, async_trait, AgiStackPlugin, GuestHostApi, PluginError, PluginManifestV2,
    };

    #[agistack_plugin(CloudSandboxGuestFactory)]
    #[derive(Default)]
    pub struct CloudSandboxGuest;

    #[async_trait(?Send)]
    impl AgiStackPlugin for CloudSandboxGuest {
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
            Ok(dispatch(req, host)
                .await
                .unwrap_or_else(|response| response))
        }
    }

    impl Port for GuestHostApi {
        async fn call(&self, op: Operation) -> Outcome<Value> {
            let payload =
                serde_json::to_value(op).map_err(|_| error(400, "invalid resource request"))?;
            let value = self
                .events_request(TOPIC, payload)
                .await
                .map_err(|_| error(503, "sandbox resource is unavailable"))?;
            decode::<Reply>(value)?.map_err(|(code, msg)| failure(code, msg))
        }

        async fn rebound(&self, payload: Value) {
            let _ = self
                .events_publish("sandbox.provider.rebound", payload)
                .await;
        }
    }
}

fn response(status: u16, value: impl Serialize) -> Response {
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

fn error(status: u16, message: impl Into<String>) -> Response {
    response(status, json!({"error":message.into()}))
}

fn failure(code: Failure, message: String) -> Response {
    let status = match code {
        Failure::Invalid => 400,
        Failure::Forbidden => 403,
        Failure::Missing => 404,
        Failure::Conflict => 409,
        Failure::Quota => {
            return response(429, json!({"error":"quota_exceeded","message":message}))
        }
        Failure::Internal => 500,
        Failure::Unsupported => 501,
        Failure::Health => 502,
        Failure::Unavailable => 503,
    };
    error(status, message)
}

fn decode<T: DeserializeOwned>(value: Value) -> Outcome<T> {
    serde_json::from_value(value).map_err(|_| error(502, "invalid sandbox resource reply"))
}

fn body<T: DeserializeOwned>(req: &Request) -> Outcome<T> {
    serde_json::from_slice(&req.body).map_err(|_| error(400, "invalid request body"))
}

async fn dispatch(req: Request, host: &impl Port) -> Outcome<Response> {
    let parts = req
        .relative_path
        .trim_matches('/')
        .split('/')
        .collect::<Vec<_>>();
    let id = |key, component: &str| {
        req.path_params
            .get(key)
            .cloned()
            .unwrap_or_else(|| component.to_owned())
    };
    match (req.method.as_str(), parts.as_slice()) {
        ("GET", ["status"]) => config::status(host.call(Operation::Inspect).await?),
        ("GET", ["providers"]) => {
            let raw = host.call(Operation::Drivers).await?;
            let mut providers = Vec::new();
            for mut driver in decode::<Vec<Value>>(raw["drivers"].clone())? {
                driver["active"] = json!(driver["provider_id"] == raw["active"]);
                providers.push(decode::<SandboxProviderSummaryDto>(driver)?);
            }
            Ok(response(200, json!({"providers":providers})))
        }
        ("POST", ["configure"]) => config::configure(&req, host).await,
        ("POST", ["test"]) => config::probe(&req, host).await,
        ("GET", ["sandboxes"]) => {
            let rows: Vec<CloudSandboxInstanceDto> = decode(host.call(Operation::Leases).await?)?;
            Ok(response(200, json!({"sandboxes":rows})))
        }
        ("POST", ["sandboxes", value, "pause"]) => {
            let id = id("sandbox_id", value);
            host.call(Operation::Pause { id: id.clone() }).await?;
            Ok(response(
                200,
                json!({"ok":true,"sandbox_id":id,"state":"paused"}),
            ))
        }
        ("POST", ["sandboxes", value, "resume"]) => {
            let raw = host
                .call(Operation::Resume {
                    id: id("sandbox_id", value),
                })
                .await?;
            Ok(response(200, decode::<CloudSandboxInstanceDto>(raw)?))
        }
        ("DELETE", ["sandboxes", value]) => {
            let id = id("sandbox_id", value);
            host.call(Operation::Destroy { id: id.clone() }).await?;
            Ok(response(200, json!({"ok":true,"sandbox_id":id})))
        }
        (method, ["workspaces", rest @ ..]) => workspaces::dispatch(&req, method, rest, host).await,
        _ => Err(Response::not_found()),
    }
}
