use super::{BTreeSet, PermissionGrantTable};

impl PermissionGrantTable {
    /// A failed direct activation can leave an inspectable failed component,
    /// but cannot keep a provisional grant. Preserve concurrent revocations.
    pub(crate) fn stage_plugin_grants(&self, id: &str, grants: &[String]) -> impl FnOnce() + '_ {
        let previous = self
            .inner
            .read()
            .ok()
            .and_then(|g| g.plugin_grants.get(id).cloned());
        let proposed: BTreeSet<_> = grants.iter().cloned().collect();
        self.set_plugin_grants(id, proposed.iter().cloned());
        let id = id.to_owned();
        move || {
            self.inner.edit(|table| {
                if table.plugin_grants.get(&id) == Some(&proposed) {
                    if let Some(saved) = &previous {
                        table.plugin_grants.insert(id.to_owned(), saved.clone());
                    } else {
                        table.plugin_grants.remove(&id);
                    }
                }
            })
        }
    }
}
