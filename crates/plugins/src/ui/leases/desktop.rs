//! Reclaim renderer references before opening the exclusive desktop window.
use super::{Lease, PluginManager, PrincipalContext, UiLeaseOwner, UNAVAILABLE};

impl PluginManager {
    /// Only the exclusive Electron host may call this, once before serving IPC.
    /// A previous renderer can no longer release its references after host exit.
    pub async fn reclaim_desktop_renderer_leases(&self, project_id: &str) -> Result<usize, String> {
        if self.profile_name() != "desktop" {
            return Ok(0);
        }
        let owner = UiLeaseOwner::new(project_id, &PrincipalContext::local_desktop(), "");
        let _guard = self.lock_lease_profile().await?;
        self.ui_leases.mutate_synced(
            || UNAVAILABLE.to_string(),
            |rows, _| {
                let before = rows.len();
                rows.retain(|_, row| {
                    row.owner != owner || !(row.renderer_scoped() || self.superseded_layout(row))
                });
                let removed = before - rows.len();
                Ok((removed > 0, removed))
            },
        )
    }

    // A root layout arranges independently pinned tabs. Its persisted layout
    // state lives in Electron. Holding its old shell through every restart
    // permanently occupies the rollback slot and prevents the next update.
    fn superseded_layout(&self, row: &Lease) -> bool {
        if row.session.is_some()
            || !row.configs.is_empty()
            || row.pins.len() != 1
            || !row.scope.strip_prefix("tab-").is_some_and(|hash| {
                hash.len() == 64
                    && hash
                        .bytes()
                        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            })
        {
            return false;
        }
        let id = &row.plugin_id;
        let (Some(pin), Some(current)) = (row.pins.get(id), self.current_ui_pin(id)) else {
            return false;
        };
        if !pin.parallel
            || !current.parallel
            || pin.installation != current.installation
            || pin.artifact == current.artifact
        {
            return false;
        }
        // Require both signed artifacts and an identical, layout-only module.
        // Keep mixed providers, imported graphs and unknown scopes pinned.
        let (Some(previous), Some(active)) = (
            self.pinned_package(id, pin),
            self.pinned_package(id, &current),
        ) else {
            return false;
        };
        let ui = &active.manifest.ui;
        ui == &previous.manifest.ui
            && ui.views.is_empty()
            && ui.settings_view.is_none()
            && ui.external_imports.is_empty()
            && ui
                .slots
                .iter()
                .any(|slot| slot.slot == "workspace.rightbar")
            && ui.slots.iter().all(|slot| {
                matches!(
                    slot.slot.as_str(),
                    "workspace.rightbar" | "workspace.bottom"
                ) && slot.entry.as_deref() == Some(row.entry.as_str())
                    && self.has_slot_grant(id, &slot.slot)
            })
    }
}
