//! Resource-backed guests select an operation using a small view of an event.
//! Full command arguments, attachments, credentials and write proofs remain on
//! the host. Pure policy invocations already carry separately checked evidence.
use super::{guest::GuestEventKind, EventEnvelope, ScopedHostApi, Value};
use serde_json::json;

fn project(package: &str, kind: GuestEventKind, topic: &str, payload: &mut Value) {
    if topic.starts_with("mcp.server.") {
        *payload = Value::Null;
        return;
    }
    if kind == GuestEventKind::PurePolicy {
        return;
    }
    match package {
        "agistack.agent-runtime" => *payload = Value::Null,
        // The CUA selector only chooses a method. Target, decision and
        // revision stay on the authenticated native event.
        "agistack.cua" if topic == crate::scoped_api::desktop::REVIEW_TOPIC => {
            *payload = Value::Null
        }
        "agistack.tools-workspace" => match topic {
            "tools.catalog" => {}
            "tools.invoke.bot_reference" | "tools.bot.root" => *payload = Value::Null,
            topic if topic.starts_with("tools.invoke.") => {
                let keys = payload
                    .get("arguments")
                    .unwrap_or(payload)
                    .as_object()
                    .map(|args| args.keys().map(|key| (key.clone(), Value::Null)).collect())
                    .map(Value::Object)
                    .unwrap_or(Value::Null);
                let mut plan = json!({"arguments":keys});
                if topic == "tools.invoke.bot_workspace" {
                    plan["tool"] = json!(payload["tool"].as_str());
                }
                *payload = plan;
            }
            _ => *payload = Value::Null,
        },
        _ => {}
    }
}

impl ScopedHostApi {
    /// Project only after creating the non-serializable resource origin.
    pub fn guest_resource_event(
        &self,
        kind: GuestEventKind,
        event: EventEnvelope,
    ) -> agistack_plugin_abi::EventEnvelope {
        let mut env = agistack_plugin_abi::EventEnvelope::from(event);
        if self.manifest().requires_resource_rpc() {
            project(self.package_id(), kind, &env.topic, &mut env.payload);
        }
        env
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_attachments_stay_on_the_host_but_policy_sees_its_message() {
        let mut body = json!({"inline_attachments":[{"data_base64":"private"}]});
        project(
            "agistack.agent-runtime",
            GuestEventKind::Request,
            "agent.command.send_message",
            &mut body,
        );
        assert_eq!(body, Value::Null);
        let mut evidence = json!({"message":"reply"});
        project(
            "agistack.agent-runtime",
            GuestEventKind::PurePolicy,
            "agent.command",
            &mut evidence,
        );
        assert_eq!(evidence["message"], "reply");
        project(
            "agistack.mcp",
            GuestEventKind::Request,
            "mcp.server.put",
            &mut evidence,
        );
        assert_eq!(evidence, Value::Null);
    }

    #[test]
    fn inline_desktop_decisions_never_enter_the_guest_frame() {
        let mut body = json!({
            "target":{"app":"private"},"revision":"bound","action":"allow"
        });
        project(
            "agistack.cua",
            GuestEventKind::Request,
            "cua.permission.review",
            &mut body,
        );
        assert_eq!(body, Value::Null);
    }

    #[test]
    fn workspace_defaults_see_only_field_presence_and_the_selected_bot_tool() {
        let view = |topic, mut value| {
            project(
                "agistack.tools-workspace",
                GuestEventKind::Request,
                topic,
                &mut value,
            );
            value
        };
        let input = json!({"tool":"write","session_id":"private","arguments":{"path":"secret","content":"secret"}});
        let keys = json!({"path":null,"content":null});
        assert_eq!(
            view("tools.invoke.write", input.clone()),
            json!({"arguments":keys})
        );
        assert_eq!(
            view("tools.invoke.bot_workspace", input.clone()),
            json!({"tool":"write","arguments":keys})
        );
        assert_eq!(
            view("tools.invoke.read", json!({"path":"hidden"})),
            json!({"arguments":{"path":null}})
        );
        assert_eq!(view("tools.invoke.bot_reference", input), Value::Null);
        let catalog = json!({"tools":[{"name":"other"}]});
        assert_eq!(view("tools.catalog", catalog.clone()), catalog);
    }
}
