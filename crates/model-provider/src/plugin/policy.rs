#[cfg(feature = "legacy")]
use agistack_llm::ModelsDevCatalog;

#[cfg(feature = "legacy")]
pub const PRIORITY_PROVIDERS: &[&str] = &[
    "anthropic",
    "openai",
    "deepseek",
    "google",
    "openrouter",
    "moonshotai",
    "zhipuai",
    "alibaba",
    "minimax",
    "groq",
    "xai",
    "mistral",
    "togetherai",
    "fireworks-ai",
    "siliconflow",
    "cerebras",
    "deepinfra",
    "perplexity",
    "cohere",
    "volcengine",
];

/// Return whether outbound LLM provider / embedding HTTP adapters may connect to loopback
/// endpoints (`127.0.0.1`, `::1`, `localhost`) for local Ollama/vLLM/LM Studio inference.
///
/// Strictly `true` ONLY for `desktop` and `headless` profiles; fail-closed `false` for
/// `cloud`, `acp`, and any unrecognized profile.
pub fn llm_allow_loopback_for_profile(profile: &str) -> bool {
    matches!(
        profile.trim().to_ascii_lowercase().as_str(),
        "desktop" | "headless"
    )
}

#[cfg(feature = "legacy")]
pub fn ordered_catalog_provider_ids(catalog: &ModelsDevCatalog) -> Vec<String> {
    let mut out = Vec::with_capacity(catalog.providers.len());
    for &pid in PRIORITY_PROVIDERS {
        if catalog.providers.contains_key(pid) {
            out.push(pid.to_string());
        }
    }
    for pid in catalog.providers.keys() {
        if !PRIORITY_PROVIDERS.contains(&pid.as_str()) {
            out.push(pid.clone());
        }
    }
    out
}

// Frozen behavior for bootstrapping v2 service bindings only.
#[cfg(any(feature = "legacy", test))]
pub(super) fn legacy_default(
    id: &str,
    provider: Option<&agistack_llm::ModelsDevProvider>,
) -> Option<String> {
    use super::llm_catalog_dto::model_sort_key;
    // The archived catalog stores model IDs in lexical order. Equal ranks
    // select the last key, matching the original ID tie breaker.
    provider
        .and_then(|p| {
            p.models
                .iter()
                .max_by(|(_, a), (_, b)| model_sort_key(a).cmp(&model_sort_key(b)))
        })
        .map(|(id, _)| id.clone())
        .or_else(|| match id {
            "ollama" => Some("llama3.2".into()),
            "openai_compatible" => Some("default".into()),
            "openai_responses" => Some("gpt-4.1".into()),
            _ => None,
        })
}

#[cfg(feature = "legacy")]
pub(super) fn legacy_plan(count: usize) -> agistack_llm::wire::routing::RouterPlan {
    use agistack_llm::wire::routing::{RouterPlan, RoutingPrompt};
    RouterPlan {
        router: 0,
        fallback: 0,
        targets: (0..count).collect(),
        max_tokens: 256,
        prompt: RoutingPrompt {
            system: "You are a model routing agent. Call `route_request` once with the best target_id and a brief rationale.".into(),
            tool_description: "Select the most appropriate model target from the eligible set and explain why.".into(),
            targets_label: "Eligible targets:".into(),
            message_label: "Latest user message:".into(),
            snippet_chars: 500,
        },
    }
}

// Preserved only for v2 installations without a signed discovery callback.
#[cfg(any(feature = "legacy", test))]
pub(super) fn legacy_probe(models: Vec<(&str, bool)>, status: Option<u16>) -> (Vec<String>, bool) {
    let mut ids: Vec<String> = models
        .into_iter()
        .filter(|(_, chat)| *chat)
        .map(|(id, _)| id.to_owned())
        .collect();
    ids.sort();
    ids.dedup();
    let fallback = !ids.is_empty() && matches!(status, Some(404 | 405));
    (ids, fallback)
}
