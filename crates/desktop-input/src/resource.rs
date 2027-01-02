//! Process and application handles never cross this boundary. Only the
//! desktop activation that owns them can service an authenticated call.
use super::*;
use agistack_runtime::{host_api::ResourceHandler, HostKernel, ResourceOrigin};
use agistack_skills_rules_contracts::TOPIC_SKILLS_REGISTER_RUNTIME;

impl CuaFactory {
    pub fn register(
        self,
        kernel: &HostKernel,
        device: impl Fn() -> Arc<agistack_automation_control::Device> + Send + Sync + 'static,
    ) -> RuntimeResult<()> {
        kernel.register_resource_port(
            CUA_PLUGIN_ID,
            "host.desktop_control",
            agistack_runtime::manifest::resource_ports::CAP_DESKTOP_CONTROL,
            &["desktop:control"],
            move |host| {
                let mut input =
                    CuaPlugin::new(self.permissions_path.clone(), self.ptc_runtime.clone());
                input.desktop = self.desktop.clone();
                input.desktop.1 = device();
                input.image_store = self.image_store.clone();
                input.hardware_arbiter = self.hardware_arbiter.clone();
                async move { input.mount(host).await }
            },
        )
    }
}

async fn publish_skill(host: &ScopedHostApi) {
    let caller = PrincipalContext::system();
    let Ok(mut data) = host
        .resource_policy(&caller, "cua.skill", Value::Null)
        .await
    else {
        return;
    };
    if data["name"] != "computer-use" || !host.is_current() {
        return;
    }
    data["activation_id"] = json!(host.execution_activation(host.plugin_id()));
    let _ = host
        .events_request(&caller, TOPIC_SKILLS_REGISTER_RUNTIME, data)
        .await;
}

impl CuaPlugin {
    async fn mount(self, host: ScopedHostApi) -> RuntimeResult<ResourceHandler> {
        for r in &host.manifest().routes {
            if (r.method != "GET" || matches!(r.path.as_str(), "/automation" | "/access/catalog"))
                && r.permission.as_deref() != Some("agistack.cua:manage")
            {
                return Err(RuntimeError::Other(
                    "desktop effect requires management access".into(),
                ));
            }
        }
        let desktop = host.runtime_profile() == "desktop";
        let engine = self.acquire(&host).await?;
        let ops = host.resource_operations(
            |api| {
                routes::register_routes(api, engine.clone())?;
                if desktop {
                    self.operations(api, engine.clone())?;
                }
                Ok(())
            },
            operation,
        )?;
        if desktop {
            let api = host.clone();
            host.on_published(move || async move { publish_skill(&api).await })?;
        }
        Ok(Arc::new(move |caller, payload, origin| {
            let ops = ops.clone();
            let host = host.clone();
            let engine = engine.clone();
            Box::pin(async move {
                if let ResourceOrigin::Event(env) = &origin {
                    match (env.topic.as_str(), payload["operation"].as_str()) {
                        (TOPIC_TOOLS_CATALOG, Some("inspect_tools")) => {
                            return Ok(if desktop {
                                json!(engine.catalog_entries(CUA_PLUGIN_ID))
                            } else {
                                json!([])
                            })
                        }
                        ("host.plugin.activated", Some("renew_skill"))
                            if desktop
                                && env.payload["plugin_id"] == "agistack.skills-rules"
                                && env.source_plugin == "host" =>
                        {
                            publish_skill(&host).await;
                            return Ok(Value::Null);
                        }
                        (TOPIC_AGENT_SESSION_DELETED, Some("close_deleted"))
                            if desktop
                                && env.tenant_id == "default"
                                && !env.caller_superadmin
                                && env.caller_role == "member"
                                && env.payload["tenant_id"] == env.tenant_id
                                && env.payload["session_id"].is_string() =>
                        {
                            let id = bound_session(env)?;
                            let _ = engine.reset_session(&id).await;
                            return Ok(Value::Null);
                        }
                        _ => {}
                    }
                }
                ops(caller, payload, origin).await
            })
        }))
    }
}
pub(super) fn operation(method: &str, path: &str) -> Option<&'static str> {
    match (method, path) {
        ("GET", "/status") => Some("device_status"),
        ("GET", "/access/system") => Some("system_access"),
        ("GET", "/access/applications") => Some("applications"),
        ("GET", "/access/icons") => Some("icons"),
        ("GET", "/access/system-input") => Some("input_state"),
        ("POST", "/access/system-input") => Some("set_input_state"),
        ("POST", "/access/request-permission") => Some("request_access"),
        ("POST", "/access/open-settings") => Some("open_privacy_panel"),
        ("GET", "/access/catalog") => Some("consent_catalog"),
        ("POST", "/access/decision") => Some("decide_consent"),
        ("POST", "/access/revoke") => Some("revoke_consent"),
        ("POST", "/access/retry-approval") => Some("renew_consent"),
        ("POST", "/reset") => Some("reset_device"),
        ("GET", "/automation") => Some("automation_state"),
        ("POST", "/automation") => Some("set_automation"),
        ("EVENT", "cua.permission.check") => Some("check_consent"),
        ("EVENT", "cua.permission.review") => Some("review_consent"),
        ("EVENT", "tools.invoke.cua") => Some("dispatch"),
        ("EVENT", "tools.invoke.cua_run_code") => Some("run_script"),
        ("EVENT", "tools.invoke.cua_reset") => Some("release_session"),
        ("EVENT", "tools.invoke.cua_get_api_reference") => Some("api_reference"),
        _ => None,
    }
}
