//! Frozen v2 query behavior for archived pre-policy packages.
use super::llm_catalog_dto::model_sort_key;
use agistack_llm::{CanonicalModelEntry, ModelsDevCatalog, ModelsDevModel, ModelsDevProvider};
use agistack_llm_router_contracts::ModelsDevProviderSummaryDto;
use agistack_runtime::PluginHttpRequest;

pub(super) fn providers(
    req: &PluginHttpRequest,
    catalog: &ModelsDevCatalog,
    rows: Vec<ModelsDevProviderSummaryDto>,
) -> Vec<ModelsDevProviderSummaryDto> {
    let needle = req
        .query_param("q")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let configured_only = req.query_param("configured_only") == Some("true");
    let supported_only = req.query_param("supported_only") == Some("true");

    let mut providers = Vec::new();
    for summary in rows {
        let Some(prov) = catalog.provider(&summary.id) else {
            continue;
        };
        if configured_only && !summary.configured {
            continue;
        }
        if supported_only && !summary.supported {
            continue;
        }
        if let Some(q) = &needle {
            let matches_provider = summary.id.to_ascii_lowercase().contains(q)
                || summary.name.to_ascii_lowercase().contains(q)
                || summary
                    .env
                    .iter()
                    .any(|e| e.to_ascii_lowercase().contains(q))
                || prov.models.values().any(|m| {
                    m.id.to_ascii_lowercase().contains(q) || m.name.to_ascii_lowercase().contains(q)
                });
            if !matches_provider {
                continue;
            }
        }
        providers.push(summary);
    }

    providers.sort_by_key(|p| {
        (
            u8::from(!p.active),
            u8::from(!p.configured),
            u8::from(!p.supported),
        )
    });

    providers
}

pub(super) fn models<'a>(
    req: &PluginHttpRequest,
    provider: &'a ModelsDevProvider,
) -> Vec<&'a ModelsDevModel> {
    let needle = req
        .query_param("q")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let req_tools = req.query_param("tool_call") == Some("true");
    let req_vision = req.query_param("vision") == Some("true");
    let req_reasoning = req.query_param("reasoning") == Some("true");
    let include_deprecated = req.query_param("include_deprecated") == Some("true");

    let mut models: Vec<&ModelsDevModel> = provider
        .models
        .values()
        .filter(|m| {
            if !include_deprecated && m.is_deprecated() {
                return false;
            }
            if req_tools && !m.tool_call {
                return false;
            }
            if req_vision && !m.supports_vision() {
                return false;
            }
            if req_reasoning && !m.reasoning {
                return false;
            }
            if let Some(q) = &needle {
                let hay = format!(
                    "{} {} {} {}",
                    m.id,
                    m.name,
                    m.family.as_deref().unwrap_or(""),
                    m.description.as_deref().unwrap_or("")
                )
                .to_ascii_lowercase();
                if !hay.contains(q) {
                    return false;
                }
            }
            true
        })
        .collect();

    models.sort_by(|a, b| {
        model_sort_key(b)
            .cmp(&model_sort_key(a))
            .then_with(|| a.id.cmp(&b.id))
    });

    models
}

pub(super) fn canonical(
    req: &PluginHttpRequest,
    catalog: &ModelsDevCatalog,
) -> Vec<CanonicalModelEntry> {
    let query = req.query_param("q");
    let req_tools = req.query_param("tool_call") == Some("true");
    let req_vision = req.query_param("vision") == Some("true");
    let req_reasoning = req.query_param("reasoning") == Some("true");
    let limit = req
        .query_param("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(60)
        .clamp(1, 200);

    catalog.search_canonical_models(query, req_tools, req_vision, req_reasoning, limit)
}
