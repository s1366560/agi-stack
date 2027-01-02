//! Only the package chooses model defaults, automatic targets and the
//! structured router prompt. Candidate indexes refer to this generation.
use super::catalog::PRIORITY;
use agistack_llm::wire::routing::{Candidate, Model, Provider, RouterPlan, RoutingPrompt};
use serde_json::{json, Value};

pub(super) fn priority(id: &str) -> usize {
    PRIORITY
        .iter()
        .position(|p| *p == id)
        .unwrap_or(PRIORITY.len())
}

fn rank(model: &Model) -> (bool, bool, bool, &str, u64, &str) {
    (
        model.chat,
        model.tool,
        model.status.is_none(),
        model
            .last_updated
            .as_deref()
            .or(model.release_date.as_deref())
            .unwrap_or(""),
        model.context,
        &model.id,
    )
}

fn default_model(provider: Provider) -> Option<String> {
    let best = provider
        .models
        .into_iter()
        .max_by(|a, b| rank(a).cmp(&rank(b)));
    best.map(|m| m.id).or_else(|| match provider.id.as_str() {
        "ollama" => Some("llama3.2".into()),
        "openai_compatible" => Some("default".into()),
        "openai_responses" => Some("gpt-4.1".into()),
        _ => None,
    })
}

fn route(candidates: &[Candidate]) -> Option<RouterPlan> {
    let mut targets: Vec<usize> = (0..candidates.len()).collect();
    targets.sort_by_key(|&i| priority(&candidates[i].provider));
    Some(RouterPlan {
        router: *targets.first()?,
        fallback: *targets.first()?,
        targets,
        max_tokens: 256,
        prompt: RoutingPrompt {
            system: "You are a model routing agent. Call `route_request` once with the best target_id and a brief rationale.".into(),
            tool_description: "Select the most appropriate model target from the eligible set and explain why.".into(),
            targets_label: "Eligible targets:".into(),
            message_label: "Latest user message:".into(),
            snippet_chars: 500,
        },
    })
}

pub(super) fn decide(operation: &str, input: Value) -> Result<Value, &'static str> {
    match operation {
        "model.probe" => {
            let models = input["models"].as_array().ok_or("missing models")?;
            let mut rows: Vec<usize> = (0..models.len())
                .filter(|&i| models[i]["chat"] == true)
                .collect();
            rows.sort_by_key(|&i| models[i]["id"].as_str());
            if input["live"] == true {
                // The transport projects one opaque lexical key per response row,
                // in wire order. The guest owns selection and duplicate policy.
                rows.dedup_by_key(|&mut i| models[i]["id"].as_str());
            }
            let fallback = !rows.is_empty() && matches!(input["status"].as_u64(), Some(404 | 405));
            Ok(json!({"rows":rows,"fallback":fallback}))
        }
        "model.realtime" => match input.as_str() {
            Some("google") => Ok(json!("gemini-2.5-flash-native-audio-preview")),
            Some("openai") => Ok(json!("gpt-realtime")),
            _ => Err("unsupported realtime provider"),
        },
        "model.defaults" | "model.auto" => {
            let rows: Vec<Provider> =
                serde_json::from_value(input).map_err(|_| "invalid providers")?;
            // Auto may return multiple candidates per provider. A normal
            // default is always zero or one model, including custom bindings.
            let selected: Vec<_> = rows
                .into_iter()
                .map(|provider| default_model(provider).into_iter().collect::<Vec<_>>())
                .collect();
            Ok(json!(selected))
        }
        "model.order" => {
            let providers: Vec<String> =
                serde_json::from_value(input).map_err(|_| "invalid provider ids")?;
            let mut order: Vec<_> = (0..providers.len()).collect();
            order.sort_by_key(|&i| priority(&providers[i]));
            Ok(json!(order))
        }
        "model.router" => {
            let rows: Vec<Candidate> =
                serde_json::from_value(input).map_err(|_| "invalid targets")?;
            Ok(json!(route(&rows).ok_or("no targets")?))
        }
        _ => Err("unsupported routing decision"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_use_chat_tools_stability_date_context_and_id() {
        let model = |id: &str,
                     chat: bool,
                     tool: bool,
                     status: Option<&str>,
                     date: &str,
                     context: u64| {
            json!({"id":id,"chat":chat,"tool":tool,"status":status,"release_date":date,"context":context})
        };
        let input = json!([{"id":"a","models":[
            model("embed",false,true,None,"3",100),
            model("no-tools",true,false,None,"3",100),
            model("old",true,true,Some("deprecated"),"3",100),
            model("short",true,true,None,"2",1),
            model("early",true,true,None,"1",100),
            model("alpha",true,true,None,"2",2),
            model("beta",true,true,None,"2",2)
        ]},{"id":"ollama","models":[]},{"id":"other","models":[]}]);
        for operation in ["model.defaults", "model.auto"] {
            assert_eq!(
                decide(operation, input.clone()).unwrap(),
                json!([["beta"], ["llama3.2"], []])
            );
        }
    }

    #[test]
    fn realtime_defaults_are_distinct_from_chat_catalog_entries() {
        assert_eq!(
            decide("model.realtime", json!("google")).unwrap(),
            "gemini-2.5-flash-native-audio-preview"
        );
        assert_eq!(
            decide("model.realtime", json!("openai")).unwrap(),
            "gpt-realtime"
        );
        assert!(decide("model.realtime", json!("other")).is_err());
    }

    #[test]
    fn package_chooses_router_fallback_and_prompt() {
        let candidate =
            |p| json!({"provider":p,"model":"m","vision":false,"tool":true,"context":128});
        let plan = decide(
            "model.router",
            json!([candidate("deepseek"), candidate("anthropic")]),
        )
        .unwrap();
        assert_eq!(plan["targets"], json!([1, 0]));
        assert_eq!(plan["router"], 1);
        assert_eq!(plan["fallback"], 1);
        assert!(plan["prompt"]["system"]
            .as_str()
            .unwrap()
            .contains("route_request"));
        assert!(decide("model.router", json!([])).is_err());
        assert_eq!(
            decide("model.order", json!(["deepseek", "anthropic"])).unwrap(),
            json!([1, 0])
        );
    }
}

#[test]
fn discovery_is_ordered_and_only_missing_endpoints_allow_catalog_fallback() {
    let input = |status| {
        json!({"status":status,"models":[
            {"id":"b","chat":true}, {"id":"a","chat":true}, {"id":"unused","chat":false}
        ]})
    };
    for status in [401, 404, 405, 500] {
        let choice = decide("model.probe", input(status)).unwrap();
        assert_eq!(choice["rows"], json!([1, 0]));
        assert_eq!(choice["fallback"], matches!(status, 404 | 405));
    }
}

#[test]
fn signed_discovery_decides_order_and_uniqueness_for_live_rows() {
    let input = json!({"live":true, "models":[
        {"id":"1","chat":true}, {"id":"0","chat":true}, {"id":"0","chat":true}
    ]});
    let reply = decide("model.probe", input).unwrap();
    assert_eq!(reply, json!({"rows":[1,0],"fallback":false}));
}
