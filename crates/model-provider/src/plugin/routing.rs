//! Project public catalog facts to the mounted generation. Keep keys, URLs,
//! provider clients and routing requests entirely in the resource adapter.
use super::llm_secrets::ProviderKeys;
use agistack_core::agent::session::EpochHeader;
use agistack_llm::{
    wire::routing::{Candidate, Model, Provider, RouterPlan},
    AutoBroker, ModelTarget, ModelsDevCatalog, ModelsDevProvider,
};
use serde_json::json;

fn unavailable() -> String {
    "MODEL_POLICY_UNAVAILABLE: invalid or unavailable routing policy".into()
}

// A stable row index is a transport fact. In mixed builds only a genuine
// v2 caller can request the archived presentation order.
pub(super) fn catalog_ids(host: &dyn ProviderKeys, catalog: &ModelsDevCatalog) -> Vec<String> {
    #[cfg(feature = "legacy")]
    if host.decision_policy().is_none() {
        return super::ordered_catalog_provider_ids(catalog);
    }
    #[cfg(not(feature = "legacy"))]
    let _ = host;
    catalog.providers.keys().cloned().collect()
}

fn project(id: &str, source: Option<&ModelsDevProvider>) -> Provider {
    Provider {
        id: id.into(),
        models: source
            .into_iter()
            .flat_map(|p| p.models.iter())
            .map(|(key, m)| Model {
                id: key.clone(),
                chat: m.is_chat_eligible(),
                tool: m.tool_call,
                status: m.status.clone(),
                last_updated: m.last_updated.clone(),
                release_date: m.release_date.clone(),
                context: m.context_limit(),
            })
            .collect(),
    }
}

/// Project comparison keys, never upstream model identifiers. Each response
/// row retains its original position, including duplicates. Equal identifiers
/// get the same key. Fixed-width decimal keys also support v1 guest sorting.
fn live_probe_rows(models: &[String]) -> Vec<serde_json::Value> {
    use std::collections::{BTreeMap, BTreeSet};
    let names: BTreeSet<_> = models.iter().collect();
    let keys: BTreeMap<_, _> = names
        .into_iter()
        .enumerate()
        .map(|(i, name)| (name, format!("{i:020}")))
        .collect();
    models
        .iter()
        .map(|name| json!({"id":keys[name], "chat":true}))
        .collect()
}

/// A live transport has no authority to set presentation order. Keep the
/// actual response, credentials and connection verification local.
pub(super) async fn probe(
    host: &dyn ProviderKeys,
    source: Option<&ModelsDevProvider>,
    status: Option<u16>,
    live: &[String],
) -> Result<(Vec<String>, bool), String> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Decision {
        rows: Vec<usize>,
        fallback: bool,
    }
    let policy = host.decision_policy();
    let (ids, evidence) = if live.is_empty() {
        let models: Vec<_> = source
            .into_iter()
            .flat_map(|p| p.models.values())
            .map(|m| (m.id.as_str(), m.is_chat_eligible()))
            .collect();
        #[cfg(any(feature = "legacy", test))]
        if policy.is_none() {
            return Ok(super::policy::legacy_probe(models, status));
        }
        let rows = models
            .iter()
            .map(|(id, chat)| json!({"id":id,"chat":chat}))
            .collect::<Vec<_>>();
        (
            models.into_iter().map(|(id, _)| id.to_owned()).collect(),
            rows,
        )
    } else {
        #[cfg(any(feature = "legacy", test))]
        if policy.is_none() {
            return Ok(super::policy::legacy_probe(
                live.iter().map(|s| (s.as_str(), true)).collect(),
                None,
            ));
        }
        (live.to_vec(), live_probe_rows(live))
    };
    let input = json!({"status":status, "models":evidence, "live":!live.is_empty()});
    let reply = policy
        .ok_or_else(unavailable)?
        .apply("model.probe", input)
        .await
        .map_err(|_| unavailable())?;
    let decision: Decision = serde_json::from_value(reply).map_err(|_| unavailable())?;
    let selected = select(ids, decision.rows).ok_or_else(unavailable)?;
    let fallback = live.is_empty() && decision.fallback && !selected.is_empty();
    Ok((selected, fallback))
}

pub(super) async fn defaults(
    host: &dyn ProviderKeys,
    catalog: &ModelsDevCatalog,
    ids: &[&str],
    auto: bool,
) -> Result<Vec<Vec<String>>, String> {
    let policy = host.decision_policy();
    let mut result = Vec::with_capacity(ids.len());
    // Bound each frame and never split a single provider's candidate set.
    for batch in ids.chunks(16) {
        let mut rows = Vec::with_capacity(batch.len());
        for &id in batch {
            let source = match id {
                "openai_responses" => catalog.provider("openai"),
                "openai_compatible" | "ollama" => None,
                _ => Some(catalog.provider(id).ok_or_else(unavailable)?),
            };
            #[cfg(any(feature = "legacy", test))]
            if policy.is_none() {
                result.push(
                    super::policy::legacy_default(id, source)
                        .into_iter()
                        .collect(),
                );
                continue;
            }
            rows.push(project(id, source));
        }
        if rows.is_empty() {
            continue;
        }
        let policy = policy.as_ref().ok_or_else(unavailable)?;
        let op = if auto { "model.auto" } else { "model.defaults" };
        let reply = policy
            .apply(op, json!(rows))
            .await
            .map_err(|_| unavailable())?;
        let selected: Vec<Vec<String>> =
            serde_json::from_value(reply).map_err(|_| unavailable())?;
        if selected.len() != rows.len() {
            return Err(unavailable());
        }
        for (row, models) in rows.into_iter().zip(selected) {
            if !valid_selection(&row, &models, auto) {
                return Err(unavailable());
            }
            result.push(models);
        }
    }
    Ok(result)
}

fn valid_selection(row: &Provider, models: &[String], auto: bool) -> bool {
    let custom = row.models.is_empty()
        && matches!(
            row.id.as_str(),
            "openai_compatible" | "openai_responses" | "ollama"
        );
    models.len() <= if auto { 32 } else { 1 }
        && models.iter().enumerate().all(|(i, id)| {
            !id.trim().is_empty()
                && id.len() <= 512
                && !id.chars().any(char::is_control)
                && !models[..i].contains(id)
                && (custom || row.models.iter().any(|m| m.id == *id))
        })
}

pub(super) async fn default_model(
    host: &dyn ProviderKeys,
    catalog: &ModelsDevCatalog,
    id: &str,
) -> Result<Option<String>, String> {
    Ok(defaults(host, catalog, &[id], false)
        .await?
        .into_iter()
        .flatten()
        .next())
}

pub(super) async fn order(host: &dyn ProviderKeys, ids: Vec<String>) -> Vec<String> {
    if ids.is_empty() {
        return ids;
    }
    let Some(policy) = host.decision_policy() else {
        return ids;
    };
    let Ok(reply) = policy.apply("model.order", json!(ids)).await else {
        return Vec::new();
    };
    // A package may order the authorized provider list, never change it.
    let Some(order) = serde_json::from_value::<Vec<usize>>(reply)
        .ok()
        .filter(|v| v.len() == ids.len())
    else {
        return Vec::new();
    };
    select(ids, order).unwrap_or_default()
}

pub(super) fn select<T>(rows: Vec<T>, order: Vec<usize>) -> Option<Vec<T>> {
    let mut slots: Vec<_> = rows.into_iter().map(Some).collect();
    order
        .into_iter()
        .map(|i| slots.get_mut(i)?.take())
        .collect()
}

pub(super) async fn broker(
    host: &dyn ProviderKeys,
    targets: Vec<ModelTarget>,
) -> Result<AutoBroker, String> {
    let candidates = targets
        .iter()
        .map(|t| Candidate {
            provider: t.meta.provider.clone(),
            model: t.meta.model.clone(),
            vision: t.meta.supports_vision,
            tool: t.meta.supports_tools,
            context: t.meta.max_context_tokens,
        })
        .collect::<Vec<_>>();
    let plan = if let Some(policy) = host.decision_policy() {
        let reply = policy
            .apply("model.router", json!(candidates))
            .await
            .map_err(|_| unavailable())?;
        serde_json::from_value(reply).map_err(|_| unavailable())?
    } else {
        #[cfg(feature = "legacy")]
        {
            super::policy::legacy_plan(targets.len())
        }
        #[cfg(not(feature = "legacy"))]
        return Err(unavailable());
    };
    bind(targets, plan)
}

fn bind(targets: Vec<ModelTarget>, plan: RouterPlan) -> Result<AutoBroker, String> {
    let p = &plan.prompt;
    if !plan.targets.contains(&plan.router)
        || !plan.targets.contains(&plan.fallback)
        || !(1..=1024).contains(&plan.max_tokens)
        || p.snippet_chars > 1024
        || [
            &p.system,
            &p.tool_description,
            &p.targets_label,
            &p.message_label,
        ]
        .iter()
        .any(|s| s.trim().is_empty() || s.len() > 4096)
    {
        return Err(unavailable());
    }
    let default_id = targets
        .get(plan.fallback)
        .ok_or_else(unavailable)?
        .meta
        .id
        .clone();
    let router = targets.get(plan.router).ok_or_else(unavailable)?;
    let router_port = router.port.clone();
    let header = EpochHeader {
        provider: router.meta.provider.clone(),
        model: router.meta.model.clone(),
        reasoning_effort: None,
        max_tokens: Some(plan.max_tokens),
        tool_names: vec!["route_request".into()],
    };
    let selected = select(targets, plan.targets).ok_or_else(unavailable)?;
    Ok(AutoBroker::new(selected, default_id)
        .map_err(|e| e.to_string())?
        .with_router_agent(router_port, header)
        .with_routing_prompt(plan.prompt))
}

#[cfg(test)]
#[path = "routing_tests.rs"]
mod tests;
