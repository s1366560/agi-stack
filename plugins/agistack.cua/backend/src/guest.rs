use agistack_plugin_sdk::{
    agistack_plugin, async_trait, AgiStackPlugin, EventEnvelope, GuestHostApi, PluginError,
    PluginHttpRequest, PluginHttpResponse, PluginManifestV2,
};
use serde_json::{json, Value};
#[agistack_plugin(CuaGuestFactory)]
#[derive(Default)]
pub struct CuaGuest;
const PORT: &str = "host.desktop_control";

#[async_trait(?Send)]
impl AgiStackPlugin for CuaGuest {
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
        let parts = req
            .relative_path
            .trim_matches('/')
            .split('/')
            .collect::<Vec<_>>();
        let op = match (req.method.as_str(), parts.as_slice()) {
            ("GET", ["status"]) => "device_status",
            ("GET", ["access", "system"]) => "system_access",
            ("GET", ["access", "applications"]) => "applications",
            ("GET", ["access", "icons"]) => "icons",
            ("GET", ["access", "system-input"]) => "input_state",
            ("POST", ["access", "system-input"]) => "set_input_state",
            ("POST", ["access", "request-permission"]) => "request_access",
            ("POST", ["access", "open-settings"]) => "open_privacy_panel",
            ("GET", ["access", "catalog"]) => "consent_catalog",
            ("POST", ["access", "decision"]) => "decide_consent",
            ("POST", ["access", "revoke"]) => "revoke_consent",
            ("POST", ["access", "retry-approval"]) => "renew_consent",
            ("POST", ["reset"]) => "reset_device",
            ("GET", ["automation"]) => "automation_state",
            ("POST", ["automation"]) => "set_automation",
            _ => return Ok(PluginHttpResponse::not_found()),
        };

        host.resource_route(PORT, op).await
    }
    async fn handle_event(
        &self,
        mut env: EventEnvelope,
        host: &GuestHostApi,
    ) -> Result<Value, PluginError> {
        let op = match env.topic.as_str() {
            "cua.list_order" => {
                return crate::policy::dispatch(&env.topic, env.payload)
                    .ok_or_else(|| PluginError::new("invalid_input", "invalid listing policy"))
            }
            "cua.skill" => return Ok(crate::skill::skill()),
            "agent.session.deleted" => "close_deleted",
            "host.plugin.activated" if env.payload["plugin_id"] == "agistack.skills-rules" => {
                "renew_skill"
            }
            "tools.catalog" => {
                let unlocked = host.settings_get()["require_skill_activation"] != true
                    || env.payload["activated_skills"]
                        .as_array()
                        .is_some_and(|arr| {
                            arr.iter()
                                .any(|v| v == crate::skill::COMPUTER_USE_SKILL_NAME)
                        });
                if !unlocked {
                    return Ok(Value::Null);
                }
                let entries = host.resource_event(PORT, "inspect_tools").await?;
                let mut tools = env.payload["tools"]
                    .take()
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                for t in entries.as_array().into_iter().flatten() {
                    if t["name"].is_string() && !tools.iter().any(|item| item["name"] == t["name"])
                    {
                        tools.push(t.clone())
                    }
                }
                env.payload["tools"] = Value::Array(tools);
                return Ok(json!({"payload":env.payload}));
            }
            "cua.permission.check" => "check_consent",
            "cua.permission.review" => "review_consent",
            "tools.invoke.cua" => "dispatch",
            "tools.invoke.cua_run_code" => "run_script",
            "tools.invoke.cua_reset" => "release_session",
            "tools.invoke.cua_get_api_reference" => "api_reference",

            _ => return Ok(Value::Null),
        };
        host.resource_event(PORT, op)
            .await
            .map_err(crate::policy::tool_error)
    }
}
