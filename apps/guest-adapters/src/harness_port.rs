//! The authenticated harness retains the journal, model, operation locks and
//! wire receiver. Each signed guest supplies its own command and recovery policy.
use std::sync::Arc;

use agistack_harness_resources::{operation, HarnessResources, AGENT_RUNTIME_PLUGIN_ID};
use agistack_runtime::{
    manifest::resource_ports::CAP_HARNESS, HostKernel, RouteAuthMode, RuntimeError, RuntimeResult,
};

pub(super) fn register(kernel: &HostKernel, defaults: &super::Resources) -> RuntimeResult<()> {
    kernel.set_plugin_default_settings_overlay(
        AGENT_RUNTIME_PLUGIN_ID,
        serde_json::json!({"preset":defaults.default_permission_preset}),
    );
    let shared = HarnessResources::new(
        defaults.harness.clone(),
        defaults.default_permission_preset.clone(),
        Arc::new(super::workspace_sync::WorkspaceAdapter),
    );
    kernel.register_resource_port(
        AGENT_RUNTIME_PLUGIN_ID,
        "host.harness",
        CAP_HARNESS,
        &["llm:use", "storage:journal:self"],
        move |host| {
            let driver = shared.clone();
            async move {
                for route in &host.manifest().routes {
                    check_route(route)?;
                }
                driver.mount(&host).await?;
                host.resource_operations(|private| driver.declare(private), operation)
            }
        },
    )
}

// Unknown paths can be handled entirely in Wasm. Only routes declared by
// HarnessResources have a native handler and can consume a resource proof.
fn check_route(route: &agistack_runtime::PluginRouteSpec) -> RuntimeResult<()> {
    let permission = if route.method == "GET" {
        "agistack.agent-runtime:read"
    } else {
        "agistack.agent-runtime:write"
    };
    if route.auth != RouteAuthMode::Required || route.permission.as_deref() != Some(permission) {
        return Err(RuntimeError::Other(
            "invalid session route authority".into(),
        ));
    }

    Ok(())
}

#[test]
fn authenticated_guest_only_routes_need_no_harness_operation() {
    let mut route: agistack_runtime::PluginRouteSpec = serde_json::from_value(serde_json::json!({
        "method":"GET", "path":"/guest/version", "permission":"agistack.agent-runtime:read"
    }))
    .unwrap();
    assert!(operation(&route.method, &route.path).is_none());
    check_route(&route).unwrap();
    route.auth = RouteAuthMode::Public;
    assert!(check_route(&route).is_err());
    route.auth = RouteAuthMode::Required;
    route.method = "POST".into();
    assert!(check_route(&route).is_err());
}
