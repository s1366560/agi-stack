//! Independent desktop policy, route selection, tool advertisement and SSE framing.
use agistack_opensky_contracts::{
    resource::operation, OpenskyStreamEvent, OPENSKY_PLUGIN_ID, TOOL_DESKTOP,
};
use agistack_plugin_sdk::{PluginError, PluginHttpResponse};
use serde_json::{json, Value};
#[cfg(target_arch = "wasm32")]
mod entry {
    use super::*;
    use agistack_opensky_contracts::resource::TOPIC;
    use agistack_plugin_sdk::{
        agistack_plugin, async_trait, AgiStackPlugin, EventEnvelope, GuestHostApi,
        PluginHttpRequest, PluginManifestV2,
    };

    #[agistack_plugin(OpenskyGuestFactory)]
    #[derive(Default)]
    pub struct OpenskyGuest;

    #[async_trait(?Send)]
    impl AgiStackPlugin for OpenskyGuest {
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
            let Some(op) = operation(&req.method, &req.relative_path) else {
                return Ok(PluginHttpResponse::not_found());
            };
            let response = host.resource_route(TOPIC, op).await?;
            if op == "activity.read" && response.status == 200 {
                frame(response)
            } else {
                Ok(response)
            }
        }

        async fn handle_event(
            &self,
            env: EventEnvelope,
            host: &GuestHostApi,
        ) -> Result<Value, PluginError> {
            if env.source_plugin == "host" {
                if let Some(result) = crate::policy::dispatch(&env.topic, env.payload.clone()) {
                    return Ok(result);
                }
            }
            if env.topic == "tools.catalog" {
                return Ok(catalog(env.payload));
            }
            let op = operation("EVENT", &env.topic).ok_or_else(|| {
                PluginError::new("invalid_operation", "unknown desktop operation")
            })?;
            host.resource_event(TOPIC, op).await
        }
    }
}

fn catalog(mut payload: Value) -> Value {
    let mut tools = payload["tools"].as_array().cloned().unwrap_or_default();
    if !tools.iter().any(|t| t["name"] == TOOL_DESKTOP) {
        tools.push(desktop_tool_catalog_entry());
    }
    payload["tools"] = json!(tools);
    json!({"payload":payload})
}

fn desktop_tool_catalog_entry() -> Value {
    json!({
        "name": TOOL_DESKTOP,
        "plugin_id": OPENSKY_PLUGIN_ID,
        "description": "Execute a validated closed-set batch of desktop actions (click, double_click, right_click, middle_click, move, drag, scroll, type, press, wait, screenshot, label, zoom, click_control) behind risk classification, Host consent, and post-approval drift verification.",
        "read_only": false,
        "mutating": true,
        "elevated": true,
        "host_consent_surface": true,
        "input_schema": {
            "type": "object",
            "required": ["actions"],
            "properties": {
                "actions": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 16,
                    "items": {
                        "type": "object",
                        "required": ["action", "effect"],
                        "properties": {
                            "action": { "type": "string" },
                            "effect": { "type": "string" },
                            "x": { "type": "number", "minimum": 0, "maximum": 1000 },
                            "y": { "type": "number", "minimum": 0, "maximum": 1000 },
                            "to_x": { "type": "number", "minimum": 0, "maximum": 1000 },
                            "to_y": { "type": "number", "minimum": 0, "maximum": 1000 },
                            "w": { "type": "number", "minimum": 0, "maximum": 1000 },
                            "h": { "type": "number", "minimum": 0, "maximum": 1000 },
                            "dx": { "type": "integer", "minimum": -3000, "maximum": 3000 },
                            "dy": { "type": "integer", "minimum": -3000, "maximum": 3000 },
                            "text": { "type": "string" },
                            "control_ref": { "type": "string" },
                            "duration_ms": { "type": "integer", "minimum": 0, "maximum": 15000 }
                        }
                    }
                },
                "display_id": { "type": "string" },
                "window_only": { "type": "boolean" }
            }
        }
    })
}

fn frame(mut page: PluginHttpResponse) -> Result<PluginHttpResponse, PluginError> {
    let invalid = || PluginError::new("invalid_activity", "invalid desktop activity page");
    let raw: Value = serde_json::from_slice(&page.body).map_err(|_| invalid())?;
    let cursor = raw["cursor"].as_u64().ok_or_else(invalid)?;
    let mut data = String::new();
    for row in raw["events"].as_array().ok_or_else(invalid)? {
        let id = row["seq"]
            .as_u64()
            .filter(|v| *v <= cursor)
            .ok_or_else(invalid)?;
        let event: OpenskyStreamEvent =
            serde_json::from_value(row["event"].clone()).map_err(|_| invalid())?;
        let value = json!(event);
        let kind = value["kind"].as_str().ok_or_else(invalid)?;
        data.push_str(&format!("event: {kind}\nid: {id}\ndata: {value}\n\n"));
    }
    if data.is_empty() {
        data.push_str(": keepalive\n\n");
    }
    page.headers = [
        ("content-type".into(), "text/event-stream".into()),
        ("x-agistack-stream-cursor".into(), cursor.to_string()),
        ("x-agistack-stream-delay-ms".into(), "250".into()),
    ]
    .into();
    page.body = data.into_bytes();
    Ok(page)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn desktop_routes_and_events_have_explicit_operations() {
        let m = crate::manifest();
        assert_eq!(m.routes.len(), 28);
        for route in &m.routes {
            assert!(
                operation(&route.method, &route.path).is_some(),
                "{}",
                route.path
            );
        }
        for topic in m
            .events
            .subscribes
            .iter()
            .map(|s| s.topic.as_str())
            .chain(m.events.handles.iter().map(|s| s.topic.as_str()))
            .chain(m.events.intercepts.iter().map(|s| s.topic.as_str()))
        {
            assert!(operation("EVENT", topic).is_some(), "{topic}");
        }
        assert_eq!(operation("GET", "/workflows/test"), Some("workflow.get"));
        assert_eq!(
            operation("POST", "/workflows/test/run"),
            Some("workflow.start")
        );
        assert_eq!(operation("POST", "/workflows/unexpected/invalid"), None);
        let twice = catalog(catalog(json!({"tools":[]}))["payload"].clone());
        assert_eq!(twice["payload"]["tools"].as_array().unwrap().len(), 1);
    }
    #[test]
    fn idle_page_continues_with_the_same_cursor() {
        let reply = frame(PluginHttpResponse {
            status: 200,
            headers: Default::default(),
            body: serde_json::to_vec(&json!({"events":[],"cursor":12})).unwrap(),
        })
        .unwrap();
        assert_eq!(reply.headers["x-agistack-stream-cursor"], "12");
        assert_eq!(reply.body, b": keepalive\n\n");
    }
}
