//! Portable catalog, argument defaults and result presentation. Delegating
//! a formatting decision never gives a package credentials or write access.
use agistack_tools_workspace_contracts::definition;
use serde_json::{json, Value};

const READ_PREFIX: &str = "";

pub(crate) fn dispatch(op: &str, input: Value) -> Option<Value> {
    match op {
        "tools.catalog" => {
            let definitions = input
                .as_array()?
                .iter()
                .map(|name| {
                    let name = name.as_str()?;
                    let (description, input_schema) = definition(name)?;
                    Some(json!({"name":name,"description":description,"input_schema":input_schema}))
                })
                .collect::<Option<Vec<_>>>()?;
            Some(Value::Array(definitions))
        }
        "tools.plan" => {
            let name = input["name"].as_str()?;
            let (_, schema) = definition(name)?;
            let mut defaults = serde_json::Map::new();
            for (key, field) in schema["properties"].as_object()? {
                if let Some(value) = field.get("default") {
                    if input["provided"]
                        .as_array()
                        .is_none_or(|keys| !keys.iter().any(|k| k == key))
                    {
                        defaults.insert(key.to_string(), value.clone());
                    }
                }
            }
            let prefix = if name == "read" { READ_PREFIX } else { "" };
            Some(json!({"defaults":defaults,"content_prefix":prefix}))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn guest_selects_tool_definitions_and_never_advertises_extra_authority() {
        let defs = dispatch("tools.catalog", json!(["read", "write"])).unwrap();
        assert_eq!(defs.as_array().unwrap().len(), 2);
        assert_eq!(defs[0]["name"], "read");
        assert_eq!(
            defs[1]["input_schema"]["required"],
            json!(["path", "content"])
        );
        assert!(dispatch("tools.catalog", json!(["memory_save"])).is_none());
    }

    #[test]
    fn guest_applies_read_defaults_and_keeps_write_targets_opaque() {
        let plan = |name| dispatch("tools.plan", json!({"name":name})).unwrap();
        assert_eq!(plan("read")["defaults"]["limit_lines"], 400);
        assert_eq!(plan("read")["content_prefix"], "");
        assert_eq!(plan("write")["defaults"], json!({}));
        assert!(dispatch("tools.plan", json!({"name":"host.exec"})).is_none());
    }
}

/// Only the names of present fields influence the plan. Bind actual values,
/// write observations, approval fingerprints and caller identity on the host.
pub(crate) fn plan_input(topic: &str, payload: &Value) -> Option<Value> {
    let name = match topic {
        "tools.invoke.bot_workspace" => payload["tool"].as_str()?,
        "tools.invoke.bot_reference" => return None,
        _ => topic.strip_prefix("tools.invoke.")?,
    };
    let args = payload.get("arguments").unwrap_or(payload);
    let provided: Vec<_> = args.as_object()?.keys().collect();
    Some(json!({"name":name,"provided":provided}))
}

#[cfg(any(test, target_arch = "wasm32"))]
pub(crate) fn decision(topic: &str, payload: &Value) -> Option<Value> {
    let mut request = json!({});
    if matches!(
        topic,
        "tools.catalog" | "tools.bot.root" | "tools.invoke.bot_workspace"
    ) {
        let names: Vec<_> = crate::manifest()
            .events
            .handles
            .into_iter()
            .filter_map(|handler| {
                handler
                    .topic
                    .strip_prefix("tools.invoke.")
                    .filter(|name| !name.starts_with("bot_"))
                    .map(str::to_owned)
            })
            .collect();
        request["catalog"] = dispatch("tools.catalog", json!(names))?;
    }
    if let Some(input) = plan_input(topic, payload) {
        request["plan"] = dispatch("tools.plan", input)?;
    } else if !matches!(
        topic,
        "tools.catalog" | "tools.bot.root" | "tools.invoke.bot_reference"
    ) {
        return None;
    }
    Some(request)
}

#[test]
fn guest_decisions_send_no_input_authority_or_paths_to_the_resource_port() {
    let payload = json!({
        "tool":"read", "arguments":{"path":"private", "limit_lines":4},
        "observation":{"target":"secret"}, "principal":{"role":"admin"}
    });
    let request = decision("tools.invoke.read", &payload).unwrap();
    assert_eq!(
        request,
        json!({"plan":{"defaults":{"offset_line":1},"content_prefix":""}})
    );
    let bot = decision("tools.invoke.bot_workspace", &payload).unwrap();
    assert_eq!(request["plan"], bot["plan"]);
    assert_eq!(bot["catalog"].as_array().unwrap().len(), 10);
    assert_eq!(
        bot["catalog"],
        decision("tools.catalog", &Value::Null).unwrap()["catalog"]
    );
    assert_eq!(
        decision("tools.invoke.bot_reference", &payload).unwrap(),
        json!({})
    );
    assert!(decision("tools.invoke.other", &payload).is_none());
    assert!(decision("workspace.reload", &payload).is_none());
}
