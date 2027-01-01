//! Search, filtering, presentation order and result counts are package policy.
//! The host receives only row indexes and sort keys, never a new binding.
use agistack_llm::wire::catalog::{Key, Page, Row, Selection};
use std::cmp::Reverse;

fn preferred(flag: bool) -> Key {
    Key::Number(u64::from(!flag))
}

pub(super) fn select(page: Page) -> Selection {
    let enabled = |name: &str| page.query.get(name).is_some_and(|v| v == "true");
    let needle = page
        .query
        .get("q")
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let matches = |s: &str| needle.is_empty() || s.to_ascii_lowercase().contains(&needle);
    let features = |tools: bool, vision: bool, reasoning: bool| {
        (!enabled("tool_call") || tools)
            && (!enabled("vision") || vision)
            && (!enabled("reasoning") || reasoning)
    };
    let limit = matches!(page.rows.first(), Some(Row::Canonical { .. })).then(|| {
        page.query
            .get("limit")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(60)
            .clamp(1, 200)
    });
    let mut rows = Vec::new();
    for (index, row) in page.rows.into_iter().enumerate() {
        let key = match row {
            Row::Binding {
                provider,
                model,
                active,
                chat,
                tool_call,
            } => {
                if provider == "local" || !(active || chat && tool_call) {
                    continue;
                }
                vec![
                    preferred(active),
                    Key::Number(super::routing::priority(&provider) as u64),
                    Key::Text(provider),
                    Key::Text(model),
                ]
            }
            Row::Provider {
                id,
                name,
                env,
                models,
                configured,
                supported,
                active,
            } => {
                if (enabled("configured_only") && !configured)
                    || (enabled("supported_only") && !supported)
                    || !(matches(&id)
                        || matches(&name)
                        || env.iter().any(|e| matches(e))
                        || models.iter().any(|(id, name)| matches(id) || matches(name)))
                {
                    continue;
                }
                let priority = super::routing::priority(&id);
                vec![
                    preferred(active),
                    preferred(configured),
                    preferred(supported),
                    Key::Number(priority as u64),
                    Key::Text(id),
                ]
            }
            Row::Model {
                id,
                name,
                family,
                description,
                status,
                tool_call,
                vision,
                reasoning,
                chat,
                last_updated,
                release_date,
                context,
            } => {
                if !features(tool_call, vision, reasoning)
                    || (!enabled("include_deprecated")
                        && status
                            .as_deref()
                            .is_some_and(|s| s.eq_ignore_ascii_case("deprecated")))
                    || (!needle.is_empty()
                        && !matches(&format!(
                            "{} {} {} {}",
                            id,
                            name,
                            family.unwrap_or_default(),
                            description.unwrap_or_default()
                        )))
                {
                    continue;
                }
                vec![
                    preferred(chat),
                    preferred(tool_call),
                    preferred(status.is_none()),
                    Key::Descending(Reverse(last_updated.or(release_date).unwrap_or_default())),
                    Key::Number(u64::MAX - context),
                    Key::Text(id),
                ]
            }
            Row::Canonical {
                id,
                name,
                family,
                description,
                providers,
                tool_call,
                vision,
                reasoning,
            } => {
                if !features(tool_call, vision, reasoning) {
                    continue;
                }
                if !needle.is_empty() {
                    let sources = providers
                        .iter()
                        .map(|(id, name)| format!("{id} {name}"))
                        .collect::<Vec<_>>()
                        .join(" ");
                    if !matches(&format!(
                        "{} {} {} {} {}",
                        id,
                        name,
                        family.unwrap_or_default(),
                        description.unwrap_or_default(),
                        sources
                    )) {
                        continue;
                    }
                }
                vec![
                    Key::Number(u64::MAX - providers.len() as u64),
                    preferred(tool_call),
                    Key::Text(name),
                ]
            }
        };
        rows.push((index, key));
    }
    Selection { rows, limit }
}

pub(super) const PRIORITY: &[&str] = &[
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    #[test]
    fn picker_prioritizes_active_then_configured_chat_tools() {
        let row = |provider, active, chat, tool_call| {
            json!({
                "kind":"binding", "provider":provider, "model":"m",
                "active":active,"chat":chat,"tool_call":tool_call
            })
        };
        let rows = json!([
            row("local", true, true, true),
            row("deepseek", false, true, true),
            row("custom", true, false, false),
            row("anthropic", false, true, true),
            row("other", false, true, false),
            row("embed", false, false, true)
        ]);
        assert_eq!(rank(json!({}), rows).0, vec![2, 3, 1]);
    }

    fn rank(query: Value, rows: Value) -> (Vec<usize>, Option<usize>) {
        let result =
            super::super::protocol::process("model.catalog", json!({"query":query,"rows":rows}))
                .unwrap();
        let mut selection: Selection = serde_json::from_value(result).unwrap();
        selection.rows.sort_by(|a, b| a.1.cmp(&b.1));
        (
            selection.rows.into_iter().map(|r| r.0).collect(),
            selection.limit,
        )
    }

    #[test]
    fn active_provider_stays_first_within_the_requested_catalog() {
        let provider = |id: &str, active, configured| json!({"kind":"provider","id":id,"name":id,"env":[],"models":[["mid","SAMPLE"]],"configured":configured,"supported":true,"active":active});
        let rows = json!([
            provider("openai", false, true),
            provider("other", true, true),
            provider("anthropic", true, false)
        ]);
        assert_eq!(
            rank(json!({"configured_only":"true","q":" sample "}), rows),
            (vec![1, 0], None)
        );
    }

    #[test]
    fn package_controls_visibility_and_the_date_tie_breaker() {
        let model = |id: &str, date: &str, status: Option<&str>| json!({"kind":"model","id":id,"name":id,"status":status,"chat":true,"reasoning":true,"vision":true,"tool_call":true,"context":8192,"last_updated":date});
        let rows = json!([
            model("A", "2024", None),
            model("B", "2025", None),
            model("C", "2026", Some("Deprecated"))
        ]);
        assert_eq!(rank(json!({}), rows.clone()).0, vec![1, 0]);
        assert_eq!(
            rank(json!({"include_deprecated":"true"}), rows).0,
            vec![1, 0, 2]
        );
    }

    #[test]
    fn canonical_candidates_are_ranked_before_the_global_limit() {
        let candidate = |vision: bool, providers: Value| json!({"kind":"canonical","id":"x","name":"x","reasoning":false,"tool_call":true,"vision":vision,"providers":providers});
        let rows = json!([
            candidate(true, json!([["a", "Vendor"]])),
            candidate(false, json!([["b", "Vendor"]])),
            candidate(true, json!([["a", "test"], ["b", "Vendor"]]))
        ]);
        assert_eq!(
            rank(
                json!({"vision":"true","q":"vendor","limit":"1"}),
                rows.clone()
            ),
            (vec![2, 0], Some(1))
        );
        assert_eq!(rank(json!({}), rows.clone()).1, Some(60));
        assert_eq!(rank(json!({"limit":"1000"}), rows).1, Some(200));
    }
}
