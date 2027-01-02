//! Instance-scoped resources for the independently deployed workspace guest.
//! The ABI conveys policy decisions only. Recover command, caller and arguments
//! from the authenticated event, and permit one execution per invocation.
use std::sync::Arc;

use agistack_runtime::{
    host_api::ResourceHandler, manifest::resource_ports::CAP_TOOL_RUNTIME, HostKernel,
    ResourceOrigin, RuntimeError, RuntimeResult,
};
use agistack_tool_resources::{
    FsLockStripes, ToolResources, DEFAULT_DOCKER_SANDBOX_IMAGE, TOOLS_PLUGIN_ID,
};
use serde_json::Value;

fn denied() -> RuntimeError {
    RuntimeError::Other("workspace resource requires an authenticated, unused tool request".into())
}

fn validate(topic: &str, request: &Value) -> RuntimeResult<()> {
    let keys: &[&str] = match topic {
        "tools.catalog" | "tools.bot.root" => &["catalog"],
        "tools.invoke.bot_workspace" => &["catalog", "plan"],
        "tools.invoke.bot_reference" => &[],
        t if t.starts_with("tools.invoke.") => &["plan"],
        _ => return Err(denied()),
    };
    let fields = request.as_object().ok_or_else(denied)?;
    if keys.len() != fields.len() || !keys.iter().all(|key| fields.contains_key(*key)) {
        return Err(denied());
    }
    Ok(())
}

pub(super) fn register(kernel: &HostKernel, defaults: &super::Resources) -> RuntimeResult<()> {
    let root = super::dev_workspace_registry::canonicalize_or_keep(&defaults.workspace_root);
    let backend = if defaults.enforce_docker_sandbox
        && !defaults
            .default_sandbox_backend
            .eq_ignore_ascii_case("cubesandbox")
    {
        "docker".to_string()
    } else {
        defaults.default_sandbox_backend.clone()
    };
    let mode = defaults.default_sandbox_mode;
    let network = defaults.default_allow_network;
    let timeout = defaults.default_timeout_ms;
    let image = if defaults.default_docker_image.trim().is_empty() {
        DEFAULT_DOCKER_SANDBOX_IMAGE.to_string()
    } else {
        defaults.default_docker_image.clone()
    };
    let enforce = defaults.enforce_docker_sandbox;
    let hardening = defaults.docker_hardening.clone();
    kernel.set_plugin_default_settings_overlay(
        TOOLS_PLUGIN_ID,
        serde_json::json!({
            "backend": backend, "sandbox_mode": mode.as_str(), "allow_network": network,
            "timeout_ms": timeout, "docker_image": image,
        }),
    );
    // Retained and live generations must serialize CAS writes on the same pool.
    let locks = FsLockStripes::default();
    kernel.register_resource_port(
        TOOLS_PLUGIN_ID,
        "host.tool_runtime",
        CAP_TOOL_RUNTIME,
        &["sandbox:exec", "network:public_https"],
        move |host| {
            let driver = ToolResources::from_config(
                Arc::new(super::workspace_sync::WorkspaceAdapter),
                root.clone(),
                backend.clone(),
                mode,
                network,
                timeout,
                image.clone(),
            )
            .with_enforce_docker(enforce)
            .with_docker_hardening(hardening.clone())
            .with_file_locks(locks.clone());
            async move {
                let session = Arc::new(driver.mount(&host).await?);
                let handler: ResourceHandler = Arc::new(move |_, request, origin| {
                    let session = session.clone();
                    let admitted = match &origin {
                        ResourceOrigin::Event(env) => validate(&env.topic, &request)
                            .and_then(|()| host.claim_resource_request(&origin)),
                        ResourceOrigin::Route(route)
                            if route.plugin_id == TOOLS_PLUGIN_ID
                                && route.method == "GET"
                                && route.relative_path == "/status"
                                && request.as_object().is_some_and(|obj| obj.is_empty()) =>
                        {
                            Ok(())
                        }
                        _ => Err(denied()),
                    };
                    Box::pin(async move {
                        admitted?;
                        match origin {
                            ResourceOrigin::Event(env) => {
                                session.event((*env).clone(), request).await
                            }
                            ResourceOrigin::Route(route) => {
                                Ok(session.status(&route.principal).await)
                            }
                            ResourceOrigin::None => Err(denied()),
                        }
                    })
                });
                Ok(handler)
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejects_forged_arguments_and_unrelated_events() {
        let topic = "tools.invoke.write";
        assert!(validate(topic, &json!({"plan":{}})).is_ok());
        for forged in [
            json!({"plan":{}, "arguments":{"path":"other"}}),
            json!({"plan":{}, "principal":{"role":"owner"}}),
            json!({"plan":{}, "fs_guard":null}),
            json!({"catalog":[]}),
        ] {
            assert!(validate(topic, &forged).is_err());
        }
        assert!(validate("workspace.switched", &json!({"plan":{}})).is_err());
    }
}
