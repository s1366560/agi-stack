//! Optional, explicit model invocation. A probe carries no content and never
//! falls through to a suggestion. Neither operation creates a schedule.
use super::*;
use agistack_agent_runtime_contracts::AGENT_RUNTIME_PLUGIN_ID;
use agistack_orchestration_contracts::{
    ScheduleTitleRequest as Request, ScheduleTitleResponse as Response,
};

const TOPIC: &str = "agent.command.suggest_schedule_title";

fn valid(input: &Request) -> bool {
    match input {
        Request::Probe { probe } => *probe,
        Request::Suggest { prompt, locale } => {
            !prompt.trim().is_empty()
                && prompt.chars().count() <= 4096
                && matches!(locale.as_str(), "zh" | "en")
        }
    }
}

fn response(probe: bool, result: Option<Value>) -> PluginHttpResponse {
    let parsed = result.and_then(|data| serde_json::from_value::<Response>(data).ok());
    if probe {
        return PluginHttpResponse::ok_json(&Response::Availability {
            available: matches!(parsed, Some(Response::Availability { available: true })),
        });
    }
    if let Some(Response::Suggestion { title }) = parsed {
        let title = title.trim();
        if !title.is_empty() && title.chars().count() <= 80 && !title.chars().any(char::is_control)
        {
            return PluginHttpResponse::ok_json(&Response::Suggestion {
                title: title.to_owned(),
            });
        }
    }
    PluginHttpResponse::error(503, "schedule title unavailable")
}

pub(super) async fn suggest(host: &ScopedHostApi, req: &PluginHttpRequest) -> PluginHttpResponse {
    let Ok(input) = req.json_body::<Request>() else {
        return PluginHttpResponse::error(400, "invalid schedule title request");
    };
    if !valid(&input) {
        return PluginHttpResponse::error(400, "invalid schedule title request");
    }
    let probe = matches!(input, Request::Probe { .. });
    let result = if host.provider_ready(AGENT_RUNTIME_PLUGIN_ID, TOPIC) {
        host.events_request_to(&req.principal, AGENT_RUNTIME_PLUGIN_ID, TOPIC, json!(input))
            .await
            .ok()
    } else {
        None
    };
    response(probe, result).with_header("Cache-Control", "no-store")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_probe_can_carry_instructions_or_accept_a_generated_title() {
        let parse = serde_json::from_value::<Request>;
        assert!(valid(&parse(json!({"probe":true})).unwrap()));
        for v in [
            json!({"probe":false}),
            json!({"probe":true,"prompt":"work","locale":"en"}),
            json!({"prompt":" ","locale":"en"}),
            json!({"prompt":"valid","locale":"en","identity":"x"}),
        ] {
            assert!(!parse(v).is_ok_and(|v| valid(&v)));
        }
        let reply = response(true, Some(json!({"title":"ignored"})));
        assert_eq!(
            serde_json::from_slice::<Value>(reply.body_bytes()).unwrap(),
            json!({"available":false})
        );
        let unavailable = response(true, None);
        assert_eq!(
            serde_json::from_slice::<Value>(unavailable.body_bytes()).unwrap(),
            json!({"available":false})
        );
    }

    #[test]
    fn accepted_titles_are_short_single_lines_and_diagnostics_are_not_echoed() {
        for reply in [
            json!({"title":" "}),
            json!({"title":"x".repeat(81)}),
            json!({"title":"a\nb"}),
            json!({"error":"private diagnostic"}),
            json!({"title":"valid","secret":"private diagnostic"}),
        ] {
            let invalid = response(false, Some(reply));
            assert_eq!(invalid.status, 503);
            assert!(!String::from_utf8_lossy(invalid.body_bytes()).contains("private diagnostic"));
        }
        let good = response(false, Some(json!({"title":"  周报  "})));
        assert_eq!(
            serde_json::from_slice::<Value>(good.body_bytes()).unwrap(),
            json!({"title":"周报"})
        );
    }
}
