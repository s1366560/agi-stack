//! Bind workspace credentials and execute the Host tool pipeline. Each
//! request repeats the provider checks for the currently authenticated user.
use super::*;

pub(super) async fn call(
    h: &ScopedHostApi,
    p: &PrincipalContext,
    v: Value,
) -> RuntimeResult<Value> {
    let input = v["input"].clone();
    let path = || {
        input["workspace"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(denied)
    };
    match v["op"].as_str().ok_or_else(denied)? {
        "tokenizer" => {
            let model = input["model"]
                .as_str()
                .filter(|m| m.len() <= 512)
                .ok_or_else(denied)?
                .to_string();
            let text = input["text"].as_str().map(str::to_string);
            let proxy = input["proxy"] == true;
            tokio::task::spawn_blocking(move || {
                let context = tiktoken_rs::model::get_context_size(&model);
                let exact = tiktoken_rs::bpe_for_model(&model).ok();
                let count = text.as_deref().and_then(|t| {
                    let codec = if proxy {
                        Some(tiktoken_rs::o200k_base_singleton())
                    } else {
                        exact
                    };
                    codec.map(|bpe| bpe.count_ordinary(t))
                });
                json!({"context":context,"exact":exact.is_some(),"tokens":count})
            })
            .await
            .map_err(|_| denied())
        }
        "directories" => Ok(json!(bot_ports::directories(h, p, path()?).await?)),
        "folder" => Ok(json!(
            bot_ports::system_folder(h, p, path()?, input["resolve_only"] == true).await?
        )),
        "workspace.snapshot" => bot_ports::workspace_snapshot(h, p, input).await,
        "tools.inventory" => bot_ports::source_inventory(h, p, path()?).await,
        "tools.catalog" => match input["workspace"].as_str().filter(|w| !w.is_empty()) {
            Some(ws) if input["check_terminal"] == true => {
                bot_ports::resolve_catalog(h, p, ws, true, input["client_sandbox"] == true).await
            }
            Some(ws) => bot_ports::catalog_for(h, p, ws).await,
            None => bot_ports::catalog(h, p).await,
        },
        "tools.invoke" => bot_ports::execute(h, p, input).await,
        "acp.preview" => {
            bot_ports::permission(h, p, "bot.acp.v1", "agistack.bot-acp:use")?;
            bot_ports::preview_acp(h, p, input).await
        }
        "bot.acp.v1" => {
            bot_ports::permission(h, p, "bot.acp.v1", "agistack.bot-acp:use")?;
            bot_ports::dispatch_acp(h, p, input).await
        }
        "provider" => {
            let topic = input["topic"].as_str().ok_or_else(denied)?;
            let permission = match topic {
                bot_ports::GENERATE | bot_ports::MODELS => "agistack.llm-router:generate",
                bot_ports::WORKSPACE => "agistack.tools-workspace:execute",
                bot_ports::MCP => "agistack.mcp:execute",
                "bot.agent.v1" => "agistack.agent-runtime:write",
                "bot.acp.v1" => "agistack.bot-acp:use",
                bot_ports::REFERENCE => "agistack.tools-workspace:reference",
                _ => return Err(denied()),
            };
            h.require_capability(&p.tenant_id, &format!("event:request:{topic}"))?;
            let owner = bot_ports::provider(h, &p.tenant_id, topic).ok();
            let allowed = if h.is_current() {
                h.check_principal_permission(p, permission).is_ok()
            } else {
                bot_ports::permission(h, p, topic, permission).is_ok()
            };
            Ok(json!({"authorized":allowed,"provider":owner}))
        }
        _ => Err(denied()),
    }
}
