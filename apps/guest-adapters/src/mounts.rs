//! Keep the registered mount authority across compatible Wasm replacements.
//! Only a host-captured dispatch can supply paths, session IDs and caller state.
use super::dev_workspace_registry::DesktopFolders;
use agistack_runtime::{
    host_api::ResourceHandler, manifest::resource_ports::CAP_MOUNTS, HostKernel, ResourceOrigin,
    RuntimeError, RuntimeResult,
};
use agistack_workspace_mounts::Mounts;
use serde_json::{json, Value};
use std::{path::PathBuf, sync::Arc};

pub(super) fn register(kernel: &HostKernel, root: PathBuf) -> RuntimeResult<()> {
    let mounts = Mounts::<DesktopFolders>::new(root);
    kernel.register_resource_port(
        "agistack.dev-workspace",
        "host.mounts",
        CAP_MOUNTS,
        &["workspace:mounts", "storage:kv:self"],
        move |api| {
            let mounts = mounts.clone();
            async move {
                mounts.mount(&api).await?;
                let handler: ResourceHandler = Arc::new(move |_, input, origin| {
                    let api = api.clone();
                    let mounts = mounts.clone();
                    Box::pin(async move {
                        api.claim_resource_request(&origin)?;
                        let invalid = || RuntimeError::Other("invalid mount operation".into());
                        let op = serde_json::from_value(input).map_err(|_| invalid())?;
                        match origin {
                            ResourceOrigin::Route(req) => {
                                let response =
                                    mounts.execute(&api, Arc::unwrap_or_clone(req), op).await;
                                let value: Value = serde_json::from_slice(response.body_bytes())
                                    .map_err(|_| invalid())?;
                                Ok(json!({"status":response.status,"value":value}))
                            }
                            ResourceOrigin::Event(env) => {
                                mounts.event(&api, Arc::unwrap_or_clone(env), op).await
                            }
                            ResourceOrigin::None => Err(invalid()),
                        }
                    })
                });
                Ok(handler)
            }
        },
    )
}
