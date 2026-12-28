use agistack_plugin_sdk::{GuestHostApi, PluginHttpRequest, PluginHttpResponse};
use agistack_subagent_team_contracts::{
    TOPIC_AGENT_SUBAGENT_CANCEL, TOPIC_AGENT_SUBAGENT_LIST, TOPIC_AGENT_SUBAGENT_SPAWN,
};
use serde_json::{json, Value};

fn reply(status: u16, data: Value) -> PluginHttpResponse {
    PluginHttpResponse {
        status,
        headers: [
            ("content-type".into(), "application/json".into()),
            ("cache-control".into(), "no-store".into()),
        ]
        .into(),
        body: data.to_string().into_bytes(),
    }
}

pub(super) async fn handle(req: PluginHttpRequest, host: &GuestHostApi) -> PluginHttpResponse {
    let invalid = || reply(400, json!({"error":"INVALID_TEAM_CONTROL"}));
    let (topic, input) = match req.method.as_str() {
        "GET" => (
            TOPIC_AGENT_SUBAGENT_LIST,
            json!({
                "action":"inspect", "session_id":req.query.get("session_id"),"task_id":req.query.get("task_id"),
                "revision":req.query.get("revision").and_then(|r| r.parse::<u64>().ok()), "owner_id":req.query.get("owner_id"),
            }),
        ),
        "POST" => {
            let Ok(command) = serde_json::from_slice::<Value>(&req.body) else {
                return invalid();
            };
            let topic = match command["action"].as_str() {
                Some("cancel") => TOPIC_AGENT_SUBAGENT_CANCEL,
                Some("retry") => TOPIC_AGENT_SUBAGENT_SPAWN,
                _ => return invalid(),
            };
            if !command["expected_attempt"].is_string() {
                return invalid();
            }
            (topic, command)
        }
        _ => return PluginHttpResponse::not_found(),
    };
    if !input["session_id"].is_string()
        || !input["owner_id"].is_string()
        || !input["task_id"].is_string()
        || !input["revision"].is_u64()
    {
        return invalid();
    }
    let result = host
        .events_request(topic, json!({"team_control":input}))
        .await;
    match result {
        Ok(receipt)
            if receipt["attempt_id"].is_string()
                && receipt["owner_id"] == input["owner_id"]
                && receipt["session_id"] == input["session_id"]
                && receipt["task_id"] == input["task_id"]
                && receipt["revision"] == input["revision"] =>
        {
            reply(200, receipt)
        }
        _ => reply(409, json!({"error":"TEAM_TASK_UNCONFIRMED"})),
    }
}
