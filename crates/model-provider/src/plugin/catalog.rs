//! Project public metadata for a bounded, import-free call to the admitted
//! generation. Preserve the original rows; policy cannot synthesize a binding.
use agistack_llm::{
    wire::catalog::{Key, Page, Row, Selection},
    CanonicalModelEntry, ModelsDevCatalog, ModelsDevModel, ModelsDevProvider,
};
use agistack_llm_router_contracts::ModelsDevProviderSummaryDto;
use agistack_runtime::{PluginHttpRequest, ScopedHostApi};

pub(super) async fn providers(
    host: &ScopedHostApi,
    req: &PluginHttpRequest,
    catalog: &ModelsDevCatalog,
    rows: Vec<ModelsDevProviderSummaryDto>,
) -> Option<Vec<ModelsDevProviderSummaryDto>> {
    #[cfg(any(feature = "legacy", test))]
    if host.manifest().delivery.is_none() {
        let mut rows = super::legacy_catalog::providers(req, catalog, rows);
        apply_defaults(host, catalog, &mut rows).await?;
        return Some(rows);
    }
    let mut rows = select(host, req, rows, |p| Row::Provider {
        id: p.id.clone(),
        name: p.name.clone(),
        env: p.env.clone(),
        configured: p.configured,
        supported: p.supported,
        active: p.active,
        models: catalog
            .provider(&p.id)
            .into_iter()
            .flat_map(|source| source.models.values())
            .map(|m| (m.id.clone(), m.name.clone()))
            .collect(),
    })
    .await?;
    apply_defaults(host, catalog, &mut rows).await?;
    Some(rows)
}

async fn apply_defaults(
    host: &ScopedHostApi,
    catalog: &ModelsDevCatalog,
    rows: &mut [ModelsDevProviderSummaryDto],
) -> Option<()> {
    let ids: Vec<_> = rows.iter().map(|r| r.id.as_str()).collect();
    let defaults = super::routing::defaults(host, catalog, &ids, false)
        .await
        .ok()?;
    for (row, mut choices) in rows.iter_mut().zip(defaults) {
        row.default_model_id = choices.pop();
    }
    Some(())
}

pub(super) async fn models<'a>(
    host: &ScopedHostApi,
    req: &PluginHttpRequest,
    provider: &'a ModelsDevProvider,
) -> Option<Vec<&'a ModelsDevModel>> {
    #[cfg(any(feature = "legacy", test))]
    if host.manifest().delivery.is_none() {
        return Some(super::legacy_catalog::models(req, provider));
    }
    select(host, req, provider.models.values().collect(), |m| {
        Row::Model {
            id: m.id.clone(),
            name: m.name.clone(),
            family: m.family.clone(),
            description: m.description.clone(),
            vision: m.supports_vision(),
            tool_call: m.tool_call,
            reasoning: m.reasoning,
            status: m.status.clone(),
            last_updated: m.last_updated.clone(),
            release_date: m.release_date.clone(),
            context: m.context_limit(),
            chat: m.is_chat_eligible(),
        }
    })
    .await
}

pub(super) async fn canonical(
    host: &ScopedHostApi,
    req: &PluginHttpRequest,
    catalog: &ModelsDevCatalog,
) -> Option<Vec<CanonicalModelEntry>> {
    #[cfg(any(feature = "legacy", test))]
    if host.manifest().delivery.is_none() {
        return Some(super::legacy_catalog::canonical(req, catalog));
    }
    select(host, req, catalog.canonical_entries(), |m| Row::Canonical {
        id: m.id.clone(),
        name: m.name.clone(),
        family: m.family.clone(),
        description: m.description.clone(),
        vision: m.vision,
        tool_call: m.tool_call,
        reasoning: m.reasoning,
        providers: m
            .offerings
            .iter()
            .map(|o| (o.provider_id.clone(), o.provider_name.clone()))
            .collect(),
    })
    .await
}

async fn select<T>(
    host: &ScopedHostApi,
    req: &PluginHttpRequest,
    rows: Vec<T>,
    project: impl Fn(&T) -> Row,
) -> Option<Vec<T>> {
    rank(host, &req.principal, &req.query, rows, project).await
}

pub(super) async fn rank<T>(
    host: &ScopedHostApi,
    principal: &agistack_runtime::PrincipalContext,
    query: &std::collections::BTreeMap<String, String>,
    rows: Vec<T>,
    project: impl Fn(&T) -> Row,
) -> Option<Vec<T>> {
    let mut ranked = Ranked::new();
    let mut input = rows.into_iter().map(Some).collect::<Vec<_>>();
    let mut remaining = input.as_mut_slice();
    while !remaining.is_empty() {
        // Leave room for the envelope and query in the 4 MiB process frame.
        let mut bytes = 0;
        let mut rows = Vec::new();
        for item in remaining.iter().take(256) {
            let row = project(item.as_ref()?);
            bytes += serde_json::to_vec(&row).ok()?.len();
            if !rows.is_empty() && bytes > 1024 * 1024 {
                break;
            }
            rows.push(row);
        }
        let (batch, tail) = remaining.split_at_mut(rows.len());
        let page = Page {
            query: query.clone(),
            rows,
        };
        let response = host
            .resource_policy(principal, "model.catalog", serde_json::to_value(page).ok()?)
            .await
            .ok()?;
        ranked.merge(batch, serde_json::from_value(response).ok()?)?;
        remaining = tail;
    }
    Some(ranked.finish())
}

struct Ranked<T> {
    selected: Vec<(Vec<Key>, T)>,
    limit: Option<usize>,
}

impl<T> Ranked<T> {
    fn new() -> Self {
        Self {
            selected: Vec::new(),
            limit: None,
        }
    }

    fn merge(&mut self, batch: &mut [Option<T>], page: Selection) -> Option<()> {
        let limit = page.limit.unwrap_or(usize::MAX);
        if *self.limit.get_or_insert(limit) != limit || page.rows.len() > batch.len() {
            return None;
        }
        for (index, keys) in page.rows {
            if keys.len() > 16 {
                return None;
            }
            self.selected.push((keys, batch.get_mut(index)?.take()?));
        }
        Some(())
    }

    fn finish(mut self) -> Vec<T> {
        self.selected.sort_by(|a, b| a.0.cmp(&b.0));
        self.selected
            .into_iter()
            .take(self.limit.unwrap_or(usize::MAX))
            .map(|(_, row)| row)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn selection(items: &[(usize, u64)]) -> Selection {
        Selection {
            limit: Some(2),
            rows: items
                .iter()
                .map(|(i, n)| (*i, vec![Key::Number(*n)]))
                .collect(),
        }
    }
    #[test]
    fn merge_uses_a_single_global_limit_including_later_pages() {
        let mut ranked = Ranked::new();
        ranked
            .merge(&mut [Some("a"), Some("b")], selection(&[(0, 3), (1, 2)]))
            .unwrap();
        ranked
            .merge(&mut [Some("c")], selection(&[(0, 1)]))
            .unwrap();
        assert_eq!(ranked.finish(), vec!["c", "b"]);
    }
    #[test]
    fn policy_cannot_duplicate_or_invent_rows_or_change_the_global_limit() {
        let mut ranked = Ranked::new();
        assert!(ranked
            .merge(&mut [Some("a"), Some("b")], selection(&[(0, 1), (0, 1)]))
            .is_none());
        assert!(ranked
            .merge(&mut [Some("a")], selection(&[(1, 1)]))
            .is_none());
        let mut page = selection(&[(0, 1)]);
        page.limit = Some(3);
        assert!(ranked.merge(&mut [Some("a")], page).is_none());
    }
}
