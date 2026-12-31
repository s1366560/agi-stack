//! Stable product ownership. Member IDs remain the authority for grants,
//! routes, effects and storage. Unlisted plugins always own themselves.
pub const PLUGIN_FAMILIES: &[&[&str]] = &[
    &[
        "agistack.agent-runtime",
        "agistack.deliverables",
        "agistack.bot-agent-bridge",
    ],
    &["agistack.plan-todo", "agistack.subagent-team"],
    &[
        "agistack.automations",
        "agistack.orchestration",
        "agistack.workflows",
    ],
];

pub fn plugin_owner(id: &str) -> &str {
    PLUGIN_FAMILIES
        .iter()
        .find(|members| members.contains(&id))
        .map_or(id, |members| members[0])
}

use std::collections::BTreeMap;

/// A registry contains one row per owner. Grants, activations and manifests
/// are always addressed by the exact member ID inside that row.
#[derive(Clone, Debug)]
pub struct OwnerTable<T, S = ()> {
    pub(crate) roots: BTreeMap<String, Owner<T, S>>,
}

#[derive(Clone, Debug)]
pub(crate) struct Owner<T, S> {
    pub(crate) scope: S,
    pub(crate) members: BTreeMap<String, T>,
}

impl<T, S> Default for OwnerTable<T, S> {
    fn default() -> Self {
        Self {
            roots: BTreeMap::new(),
        }
    }
}

impl<T, S> OwnerTable<T, S> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of registered products. Member iteration can yield more rows.
    pub fn len(&self) -> usize {
        self.roots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.roots.is_empty()
    }

    pub fn owner_ids(&self) -> impl Iterator<Item = &String> {
        self.roots.keys()
    }

    /// Insert or replace one component without replacing its product scope.
    pub fn insert(&mut self, id: String, item: T) -> &S
    where
        S: Default,
    {
        let group = self
            .roots
            .entry(plugin_owner(&id).to_owned())
            .or_insert_with(|| Owner {
                scope: S::default(),
                members: BTreeMap::new(),
            });
        group.members.insert(id, item);
        &group.scope
    }

    pub fn get(&self, id: &str) -> Option<&T> {
        self.roots.get(plugin_owner(id))?.members.get(id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut T> {
        self.roots.get_mut(plugin_owner(id))?.members.get_mut(id)
    }

    pub fn contains_key(&self, id: &str) -> bool {
        self.get(id).is_some()
    }

    pub fn remove(&mut self, id: &str) {
        let owner = plugin_owner(id);
        if let Some(group) = self.roots.get_mut(owner) {
            group.members.remove(id);
            if group.members.is_empty() {
                self.roots.remove(owner);
            }
        }
    }

    /// Iterate exact component IDs and values, grouped by owner.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &T)> {
        self.roots.values().flat_map(|owner| &owner.members)
    }

    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.iter().map(|(id, _)| id)
    }

    pub fn values(&self) -> impl Iterator<Item = &T> {
        self.iter().map(|(_, component)| component)
    }
}

impl<T, S: Default> Extend<(String, T)> for OwnerTable<T, S> {
    fn extend<I: IntoIterator<Item = (String, T)>>(&mut self, items: I) {
        for (id, item) in items {
            self.insert(id, item);
        }
    }
}

impl<T, S: Default> FromIterator<(String, T)> for OwnerTable<T, S> {
    fn from_iter<I: IntoIterator<Item = (String, T)>>(items: I) -> Self {
        let mut table = Self::new();
        table.extend(items);
        table
    }
}
