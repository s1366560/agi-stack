//! Only facts from the authorized workspace and live tool catalog determine
//! availability. A separate, opt-in model call can select one of those actions.
use super::{policy, workspace, HarnessResources};
use agistack_contracts::session::{StarterOptionsDto, StarterRequest};
use agistack_plugin_sdk::native::{
    route_handler, PluginHttpResponse, RuntimeResult, ScopedHostApi,
};
use std::{path::Path, sync::Arc};

use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Starter {
    id: String,
    tool: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Prompt {
    system: String,
    input: String,
    description: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    items: Vec<Starter>,
    recommendation: Option<Prompt>,
}

// A selected label never authorizes execution. Restrict the model's enum
// to distinct short identifiers backed by tools actually permitted here.
fn checked(reply: Value, tools: &[&str], requested: bool) -> Option<(Vec<String>, Option<Prompt>)> {
    let plan: Selection = serde_json::from_value(reply).ok()?;
    if plan.items.len() > 32 {
        return None;
    }
    let mut ids = vec![];
    for item in plan.items {
        if item.id.is_empty()
            || item.id.len() > 64
            || item.id == "skip"
            || !item
                .id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
            || ids.contains(&item.id)
            || !tools.contains(&item.tool.as_str())
        {
            return None;
        }
        ids.push(item.id);
    }
    if let Some(prompt) = &plan.recommendation {
        if !requested
            || ids.is_empty()
            || [&prompt.system, &prompt.input, &prompt.description]
                .iter()
                .any(|s| s.trim().is_empty() || s.len() > 4096)
        {
            return None;
        }
    }
    Some((ids, plan.recommendation))
}

fn marker_names(reply: Value) -> Option<Vec<String>> {
    let names = serde_json::from_value::<Vec<String>>(reply).ok()?;
    if names.len() > 16
        || names.iter().enumerate().any(|(i, name)| {
            name.is_empty()
                || name.len() > 96
                || name.starts_with('.')
                || name.ends_with('.')
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
                || names[..i].contains(name)
        })
    {
        return None;
    }
    Some(names)
}

impl HarnessResources {
    pub(super) fn register_starters(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        const PATH: &str = "/starters";
        if !host
            .manifest()
            .routes
            .iter()
            .any(|r| r.path == PATH && r.method == "POST")
        {
            return Ok(());
        }
        let h = Arc::clone(&self.harness);
        let api = host.clone();
        let registered = host.routes_register(
            "POST",
            PATH,
            route_handler(move |req| {
                let rt = Arc::clone(&h);
                let api = api.clone();
                async move {
                    let caller = &req.principal;
                    if api
                        .require_capability(&caller.tenant_id, "llm:use")
                        .is_err()
                    {
                        return PluginHttpResponse::error(403, "model access denied");
                    }
                    let input: StarterRequest = match req.json_body() {
                        Ok(value) => value,
                        Err(err) => return PluginHttpResponse::error(400, err),
                    };
                    let session = req.query_param("session_id");
                    if let Some(id) = session {
                        if let Err(response) =
                            super::auth::authorize_http_existing(&rt, id, caller).await
                        {
                            return response;
                        }
                        if !super::execution_router::confirmed_local(&api, caller, id).await {
                            return PluginHttpResponse::ok_json(&StarterOptionsDto {
                                available: Vec::new(),
                                recommended: None,
                            })
                            .with_header("Cache-Control", "no-store");
                        }
                    }
                    starter_options(&api, caller, &rt, input, session).await
                }
            }),
        );
        super::routes::optional_route(PATH, registered)
    }
}

async fn starter_options(
    api: &ScopedHostApi,
    caller: &agistack_plugin_sdk::native::PrincipalContext,
    rt: &agistack_harness::HarnessRuntime,
    input: StarterRequest,
    session: Option<&str>,
) -> PluginHttpResponse {
    let binding = match workspace::resolve_binding(api, caller, input.workspace_binding, None).await
    {
        Ok(binding) => binding,
        Err(resp) => return resp,
    };
    let Some(primary) = binding.folders.first() else {
        return PluginHttpResponse::error(409, "workspace unavailable");
    };
    let Some(preset) = rt.presets().get(
        input
            .preset_id
            .as_deref()
            .unwrap_or_else(|| rt.default_preset_id()),
    ) else {
        return PluginHttpResponse::error(409, "preset unavailable");
    };
    if !preset.discoverable
        || !matches!(policy::presets(api,caller,rt.presets(),Some(&preset.id)).await, Ok(ids) if ids.contains(&preset.id))
    {
        return PluginHttpResponse::error(403, "preset unavailable");
    }
    if input.recommend
        && !rt
            .execution_model_metadata()
            .is_some_and(|m| m.llm_intelligence)
    {
        return PluginHttpResponse::error(409, "model unavailable");
    }
    let tools = rt.starter_tools(caller, session).await;
    let authorized: Vec<_> = tools
        .iter()
        .map(String::as_str)
        .filter(|&name| preset.permits_tool(name))
        .collect();
    let unavailable = || PluginHttpResponse::error(503, "starter policy unavailable");
    // Only a principal with directory listing access can confirm a guest's
    // bounded set of direct children. Never follow a link or read file data.
    let mut markers = Vec::new();
    if authorized.contains(&"list") {
        let names = if api.manifest().delivery.is_some() {
            let Ok(names) = api
                .resource_policy(caller, "agent.starter_markers", Value::Null)
                .await
            else {
                return unavailable();
            };
            names
        } else {
            #[cfg(any(feature = "legacy-services", test))]
            {
                crate::legacy_policy::starter_markers()
            }
            #[cfg(not(any(feature = "legacy-services", test)))]
            return unavailable();
        };
        let Some(names) = marker_names(names) else {
            return unavailable();
        };
        for file in names {
            if tokio::fs::symlink_metadata(Path::new(&primary.path).join(&file))
                .await
                .is_ok_and(|m| m.is_file())
            {
                markers.push(file);
            }
        }
    }
    let facts = json!({
        "tools":authorized,"markers":markers,"recommend":input.recommend,
        "git":primary.head.is_some() || primary.branch.is_some(),
    });
    let reply = if api.manifest().delivery.is_some() {
        let Ok(reply) = api.resource_policy(caller, "agent.starters", facts).await else {
            return unavailable();
        };
        reply
    } else {
        #[cfg(any(feature = "legacy-services", test))]
        {
            crate::legacy_policy::starters(facts)
        }
        #[cfg(not(any(feature = "legacy-services", test)))]
        return unavailable();
    };
    let Some((available, prompt)) = checked(reply, &authorized, input.recommend) else {
        return unavailable();
    };
    let recommended = if let Some(p) = prompt {
        if api
            .require_capability(&caller.tenant_id, "llm:use")
            .is_err()
        {
            return PluginHttpResponse::error(403, "model access denied");
        }
        rt.recommend_starter(&available, &p.system, &p.input, &p.description)
            .await
    } else {
        None
    };
    PluginHttpResponse::ok_json(&StarterOptionsDto {
        available,
        recommended,
    })
    .with_header("Cache-Control", "no-store")
}

#[test]
fn suggestions_cannot_expand_access_or_request_an_unsolicited_model_call() {
    let item = json!({"id":"draft","tool":"list"});
    let plan = json!({"items":[item],"recommendation":{"system":"choose","input":"select","description":"draft"}});
    assert!(checked(plan.clone(), &["list"], true).is_some());
    assert!(checked(plan.clone(), &["list"], false).is_none());
    assert!(checked(plan, &[], true).is_none());
    assert!(checked(json!({"items":[item,item]}), &["list"], true).is_none());
    assert!(checked(
        json!({"items":[{"id":"skip","tool":"list"}]}),
        &["list"],
        true
    )
    .is_none());
}

#[test]
fn marker_probes_are_bounded_to_literal_non_hidden_names() {
    for invalid in [
        "",
        ".",
        "..",
        ".env",
        "../project",
        "C:foo",
        "dir/file",
        "dir\\file",
        "*.json",
        "id\0",
    ] {
        assert!(marker_names(json!([invalid])).is_none(), "{invalid:?}");
    }
    assert!(marker_names(json!(["one", "one"])).is_none());
    assert!(marker_names(json!((0..17).map(|n| n.to_string()).collect::<Vec<_>>())).is_none());
    assert_eq!(
        marker_names(json!(["pyproject.toml"])).unwrap(),
        ["pyproject.toml"]
    );
}
