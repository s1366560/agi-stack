//! Session-facing schema and policy are derived from the host's delegation limits.
//! Neither grants permission. Every invocation still goes through the guest and host.
use super::*;
use agistack_runtime::scoped_api::guest::MANAGEMENT_DELEGATION;

struct Selection {
    name: &'static str,
    topic: &'static str,
    field: &'static str,
    values: &'static [&'static str],
}

const OPTIONS: &[Selection] = &[
    Selection {
        name: "plugin_manager",
        topic: TOPIC_HOST_PLUGINS_MANAGE,
        field: "action",
        values: &["list"],
    },
    Selection {
        name: "plugin_market",
        topic: TOPIC_HOST_PLUGINS_MARKET,
        field: "action",
        values: &["list_indexes", "search", "versions"],
    },
    Selection {
        name: "runtime_inspect",
        topic: TOPIC_HOST_PLUGINS_RUNTIME_INSPECT,
        field: "scope",
        values: &["services", "plugins", "runtime", "tools", "client_slots"],
    },
];

pub(super) fn allowed(topic: &str, args: &Value) -> bool {
    OPTIONS.iter().any(|rule| {
        rule.topic == topic
            && args[rule.field]
                .as_str()
                .is_some_and(|v| rule.values.contains(&v))
    }) || matches!(
        topic,
        TOPIC_HOST_PLUGINS_RECOMMEND | crate::session_plugins::TOPIC_HOST_PLUGINS_SESSION_PLUGIN
    )
}

pub(super) fn is_management_tool(name: &Value) -> bool {
    matches!(name.as_str(), Some("session_plugin" | "plugin_recommend"))
        || OPTIONS.iter().any(|rule| name == rule.name)
}

fn local(manager: &PluginManager, env: &EventEnvelope) -> bool {
    !manager.profile_name.eq_ignore_ascii_case("cloud")
        && env.tenant_id == "default"
        && matches!(
            env.caller_auth_method.as_str(),
            "session_tool" | "session_delegate"
        )
        && env.user_id.strip_prefix("session:").is_some_and(|id| {
            !id.is_empty() && env.payload.get("session_id").is_none_or(|sid| sid == id)
        })
}

fn options(rule: &Selection, schema: &Value) -> Vec<&'static str> {
    let declared = schema["properties"][rule.field]["enum"].as_array();
    rule.values
        .iter()
        .copied()
        .filter(|v| declared.is_none_or(|items| items.iter().any(|item| item == v)))
        .collect()
}

fn project(manager: &PluginManager, tenant: &str, session: bool, item: &mut Value) -> bool {
    let (Some(name), Some(owner)) = (item["name"].as_str(), item["plugin_id"].as_str()) else {
        return true;
    };
    let rule = OPTIONS.iter().find(|r| r.name == name);
    if rule.is_none() && !matches!(name, "session_plugin" | "plugin_recommend") {
        return true;
    }
    if !manager.kernel.active_manifest(owner).is_some_and(|m| {
        m.permissions
            .required
            .iter()
            .any(|p| p == MANAGEMENT_DELEGATION)
    }) {
        return true;
    }
    if !session
        || manager
            .kernel
            .permissions()
            .check_plugin_capability(owner, tenant, MANAGEMENT_DELEGATION)
            .is_err()
    {
        return false;
    }
    if let Some(rule) = rule {
        let values = options(rule, &item["input_schema"]);
        if values.is_empty() || !item["input_schema"]["properties"][rule.field].is_object() {
            return false;
        }
        item["input_schema"]["properties"][rule.field]["enum"] = json!(values);
        item["description"] = json!(format!(
            "{}: available {} values for this session: {}.",
            rule.name,
            rule.field,
            values.join(", ")
        ));
    }
    true
}

impl PluginManager {
    pub(super) fn register_management_catalog(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        self.kernel.events().intercept(
            "tools.catalog",
            0,
            Arc::new(move |env, next| {
                let weak = weak.clone();
                Box::pin(async move {
                    // A live kernel may outlast its management handlers. Keep
                    // independent tools available and hide all management entries.
                    let manager = weak.upgrade();
                    if env.caller_superadmin && manager.is_some() {
                        return next(env).await;
                    }
                    let session = manager.as_ref().is_some_and(|mgr| local(mgr, &env));
                    let tenant = env.tenant_id.clone();
                    let mut result = next(env).await?;
                    if let Some(items) = result.get_mut("tools").and_then(Value::as_array_mut) {
                        items.retain_mut(|item| match &manager {
                            Some(mgr) => project(mgr, &tenant, session, item),
                            None => !is_management_tool(&item["name"]),
                        });
                    }
                    Ok(result)
                })
            }),
            self.kernel.context().effects(),
        );
    }

    pub(super) fn deny_management_option(&self, env: &mut EventEnvelope) -> bool {
        if env.caller_superadmin || env.caller_auth_method != "session_tool" {
            return false;
        }
        let Some(rule) = OPTIONS.iter().find(|r| env.payload["tool"] == r.name) else {
            return false;
        };
        let scope = agistack_runtime::ScopePath::for_session(
            &env.tenant_id,
            env.payload["session_id"].as_str().unwrap_or_default(),
        );
        let requests = self
            .kernel
            .events()
            .request_snapshot_in(&scope, &env.to_principal());
        let topic = format!("tools.invoke.{}", rule.name);
        let Some(owner) = requests.provider_for(&topic, &format!("tool:{}", rule.name)) else {
            return false;
        };
        let Some(manifest) = self.kernel.active_manifest(&owner) else {
            return false;
        };
        if !manifest
            .permissions
            .required
            .iter()
            .any(|p| p == MANAGEMENT_DELEGATION)
        {
            return false;
        }
        let values = if local(self, env)
            && requests.provider_holds_capability(&topic, &owner, MANAGEMENT_DELEGATION)
        {
            manifest
                .runtime
                .tools
                .iter()
                .find(|t| t.name == rule.name)
                .map(|t| options(rule, &t.input_schema))
                .unwrap_or_default()
        } else {
            vec![]
        };
        if env.payload["arguments"][rule.field]
            .as_str()
            .is_some_and(|v| values.contains(&v))
        {
            return false;
        }
        env.payload["denied_code"] = json!("SESSION_MANAGEMENT_DENIED");
        env.payload["allowed_options"] = json!(values);
        env.payload["denied_reason"] = json!(format!(
            "{} not dispatched. Session access is limited without platform superadmin privileges. Allowed {} options: {:?}",
            rule.name, rule.field, values
        ));
        true
    }
}
