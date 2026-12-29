use agistack_runtime::PluginUiSpec;

/// Sidebar placement, sandbox policy and notification grants are host concerns.
/// Keep settings, bindings and all entry points identical for existing UI leases.
pub(super) fn same_ui_contract(before: &PluginUiSpec, after: &PluginUiSpec) -> bool {
    if before.same_entries(after) {
        return true;
    }
    let mut normalized = after.clone();
    for (view, old) in normalized.views.iter_mut().zip(&before.views) {
        view.nav_group.clone_from(&old.nav_group);
    }
    normalized.same_entries(before)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn chat() -> PluginUiSpec {
        serde_json::from_value(json!({
            "views": [{
                "id": "chat", "title": "Chat", "nav_group": "workspace",
                "renderer": "client_module", "entry": "ui/client.mjs"
            }],
            "settings_view": {"id": "configuration", "title": "Settings", "nav_group": "settings"}
        }))
        .unwrap()
    }

    #[test]
    fn regrouping_a_view_is_compatible_for_update_and_rollback() {
        let before = chat();
        let mut after = before.clone();
        after.views[0].nav_group = "work".into();
        assert!(same_ui_contract(&before, &after));
        assert!(same_ui_contract(&after, &before));
    }

    #[test]
    fn regrouping_and_notification_migration_preserve_the_pinned_contract() {
        let before = chat();
        let mut after = before.clone();
        after.views[0].nav_group = "work".into();
        after.isolation = Some("sandbox".into());
        after.notifications = Some(serde_json::from_value(json!({"types":["notice"]})).unwrap());
        assert!(same_ui_contract(&before, &after));
        assert!(same_ui_contract(&after, &before));
        after.views[0].entry = Some("ui/different.mjs".into());
        assert!(!same_ui_contract(&before, &after));
        assert!(!same_ui_contract(&after, &before));
    }

    #[test]
    fn regrouping_does_not_mask_changes_to_entry_points_or_settings() {
        let before = chat();
        let mut after = before.clone();
        after.views[0].nav_group = "work".into();
        let reject = |change: fn(&mut PluginUiSpec)| {
            let mut changed = after.clone();
            change(&mut changed);
            assert!(!same_ui_contract(&before, &changed));
            assert!(!same_ui_contract(&changed, &before));
        };
        reject(|ui| ui.views[0].entry = Some("ui/other.mjs".into()));
        reject(|ui| ui.views[0].id = "other".into());
        reject(|ui| ui.views[0].renderer = agistack_runtime::PluginUiRenderer::SandboxIframe);
        reject(|ui| ui.views.clear());
        reject(|ui| ui.settings_view.as_mut().unwrap().nav_group = "work".into());
        reject(|ui| ui.external_imports.push("other".into()));
    }

    #[test]
    fn native_companion_digest_bump_preserves_parallel_ui_contract() {
        let mut before = chat();
        before.native_companion = Some(agistack_runtime::PluginNativeCompanionSpec {
            program: "agistack-opensky-ui".into(),
            program_variants: std::collections::BTreeMap::from([(
                "linux-x86_64".into(),
                agistack_runtime::ProgramVariantSpec {
                    sha256: "a".repeat(64),
                    size: 4096,
                    chunks: 1,
                },
            )]),
        });

        // V1 -> V2 with same program name and updated digest stays compatible for parallel swap.
        let mut after = before.clone();
        after
            .native_companion
            .as_mut()
            .unwrap()
            .program_variants
            .get_mut("linux-x86_64")
            .unwrap()
            .sha256 = "b".repeat(64);
        assert!(same_ui_contract(&before, &after));
        assert!(same_ui_contract(&after, &before));

        // Changing program name breaks parallel UI contract.
        let mut renamed = before.clone();
        renamed.native_companion.as_mut().unwrap().program = "agistack-other-ui".into();
        assert!(!same_ui_contract(&before, &renamed));
        assert!(!same_ui_contract(&renamed, &before));

        // Adding or removing native_companion breaks parallel UI contract.
        let mut removed = before.clone();
        removed.native_companion = None;
        assert!(!same_ui_contract(&before, &removed));
        assert!(!same_ui_contract(&removed, &before));
    }
}
