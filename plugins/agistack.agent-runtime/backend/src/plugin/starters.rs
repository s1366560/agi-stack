//! Only facts from the authorized workspace and live tool catalog determine
//! availability. A separate, opt-in model call can select one of those actions.
use super::{policy, workspace, AgentRuntimePlugin};
use agistack_contracts::session::{StarterOptionsDto, StarterRequest};
use agistack_harness::guards::PermissionPreset;
use agistack_plugin_sdk::native::{
    route_handler, PluginHttpResponse, RuntimeResult, ScopedHostApi,
};
use std::{path::Path, sync::Arc};

fn eligible(
    has: impl Fn(&str) -> bool,
    permission: PermissionPreset,
    git: bool,
    cargo: bool,
) -> Vec<String> {
    let shell = has("bash") && permission != PermissionPreset::ReadOnly;
    [
        ("files", has("list")),
        ("diff", git && shell),
        ("test", cargo && shell),
        ("memory", has("memory_search")),
    ]
    .into_iter()
    .filter(|(_, enabled)| *enabled)
    .map(|(id, _)| id.into())
    .collect()
}

impl AgentRuntimePlugin {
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
    if !rt
        .execution_model_metadata()
        .is_some_and(|m| m.llm_intelligence)
    {
        return PluginHttpResponse::error(409, "model unavailable");
    }
    let tools = rt.starter_tools(caller, session).await;
    let has = |name: &str| preset.permits_tool(name) && tools.iter().any(|tool| tool.name == name);
    let git = primary.head.is_some() || primary.branch.is_some();
    // Check only the manifest's existence under the authorized primary
    // directory. Never follow a manifest symlink or read file contents.
    let cargo = has("bash")
        && tokio::fs::symlink_metadata(Path::new(&primary.path).join("Cargo.toml"))
            .await
            .is_ok_and(|m| m.is_file());
    let available = eligible(has, rt.permission_preset(), git, cargo);
    let recommended = if input.recommend && available.len() > 1 {
        rt.recommend_starter(&available).await
    } else {
        None
    };
    PluginHttpResponse::ok_json(&StarterOptionsDto {
        available,
        recommended,
    })
    .with_header("Cache-Control", "no-store")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn actions_require_project_evidence_and_the_corresponding_tools() {
        use PermissionPreset::{ReadOnly, WorkspaceWrite};
        let tools = |name: &str| matches!(name, "list" | "bash");
        assert_eq!(eligible(tools, WorkspaceWrite, false, false), ["files"]);
        assert_eq!(
            eligible(tools, WorkspaceWrite, true, false),
            ["files", "diff"]
        );
        assert_eq!(
            eligible(tools, WorkspaceWrite, false, true),
            ["files", "test"]
        );
        assert_eq!(eligible(tools, ReadOnly, true, true), ["files"]);
        assert_eq!(
            eligible(|t| t == "memory_search", ReadOnly, false, false),
            ["memory"]
        );
        assert!(eligible(|_| false, WorkspaceWrite, true, true).is_empty());
    }
}
