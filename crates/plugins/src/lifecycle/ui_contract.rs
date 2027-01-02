use std::collections::{BTreeMap, BTreeSet};

use agistack_runtime::PluginUiSpec;

/// Sidebar placement, sandbox policy and notification grants are host concerns.
/// Keep settings, bindings and all entry points identical for existing UI leases.
pub(super) fn same_ui_contract(before: &PluginUiSpec, after: &PluginUiSpec) -> bool {
    if before.same_entries(after) {
        return true;
    }
    let mut normalized = after.clone();
    for (view, old) in normalized.views.iter_mut().zip(&before.views) {
        if (view.nav_group == "standalone") != (old.nav_group == "standalone") {
            return false;
        }
        view.nav_group.clone_from(&old.nav_group);
        view.title.clone_from(&old.title);
        view.icon.clone_from(&old.icon);
        view.description.clone_from(&old.description);
        view.order = old.order;
    }
    normalized.same_entries(before)
}

/// Directional additive UI compatibility check (`before` -> `after`):
/// - Every prior view (matched by `id`), slot (matched by `(slot, id)`), and
///   command (matched by `id`) is preserved identically (modulo `nav_group` regrouping on views).
/// - `before.external_imports` is a subset of `after.external_imports`.
/// - `settings_view` is preserved if `Some`, or may transition `None -> Some` with `ui:view`.
/// - `native_companion.program` is preserved.
/// - New views, slots, and commands with distinct IDs are allowed.
pub(super) fn compatible_ui_upgrade(
    before: &PluginUiSpec,
    after: &PluginUiSpec,
    approved: &[&str],
) -> bool {
    if same_ui_contract(before, after) {
        return true;
    }
    if before.native_companion.as_ref().map(|c| &c.program)
        != after.native_companion.as_ref().map(|c| &c.program)
    {
        return false;
    }
    let after_imports: BTreeSet<&str> = after.external_imports.iter().map(String::as_str).collect();
    if before
        .external_imports
        .iter()
        .any(|imp| !after_imports.contains(imp.as_str()))
    {
        return false;
    }
    match (&before.settings_view, &after.settings_view) {
        (None, None) => {}
        (Some(old), Some(new)) if old == new => {}
        (None, Some(_)) if approved.contains(&"ui:view") || !before.views.is_empty() => {}
        _ => return false,
    }

    let mut after_views = BTreeMap::new();
    for view in &after.views {
        if after_views.insert(view.id.as_str(), view).is_some() {
            return false;
        }
    }
    for old in &before.views {
        let Some(candidate) = after_views.get(old.id.as_str()) else {
            return false;
        };
        let mut normalized = (*candidate).clone();
        normalized.nav_group.clone_from(&old.nav_group);
        if &normalized != old {
            return false;
        }
    }

    let mut after_slots = BTreeMap::new();
    for slot in &after.slots {
        if after_slots
            .insert((slot.slot.as_str(), slot.id.as_str()), slot)
            .is_some()
        {
            return false;
        }
    }
    for old in &before.slots {
        if after_slots.get(&(old.slot.as_str(), old.id.as_str())) != Some(&old) {
            return false;
        }
    }

    let mut after_cmds = BTreeMap::new();
    for cmd in &after.commands {
        if after_cmds.insert(cmd.id.as_str(), cmd).is_some() {
            return false;
        }
    }
    for old in &before.commands {
        if after_cmds.get(old.id.as_str()) != Some(&old) {
            return false;
        }
    }

    true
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
        after.views[0].title = "New title".into();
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
        after.views[0].title = "New title".into();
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
        reject(|ui| ui.views[0].nav_group = "standalone".into());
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

    #[test]
    fn compatible_ui_upgrade_allows_additive_entries_matched_by_id_and_blocks_shrinking() {
        let mut before = chat();
        before.external_imports = vec!["react".into()];
        before.slots = serde_json::from_value(json!([{
            "slot": "header.actions", "id": "a", "title": "A", "renderer": "client_module",
            "entry": "ui/a.mjs"
        }]))
        .unwrap();
        before.commands = serde_json::from_value(json!([{
            "id": "open-chat", "title": "Open Chat", "view_id": "demo:chat"
        }]))
        .unwrap();

        let mut after = before.clone();
        // Prepend a new view (reordering existing view by index!) + new slot + new command + extra import.
        after.views.insert(
            0,
            serde_json::from_value(json!({
                "id": "analytics", "title": "Analytics", "nav_group": "insights",
                "renderer": "client_module", "entry": "ui/analytics.mjs"
            }))
            .unwrap(),
        );
        after.slots.push(
            serde_json::from_value(json!({
                "slot": "workspace.rightbar", "id": "b", "title": "B", "renderer": "client_module",
                "entry": "ui/b.mjs"
            }))
            .unwrap(),
        );
        after.commands.push(
            serde_json::from_value(json!({
                "id": "open-analytics", "title": "Open Analytics", "view_id": "demo:analytics"
            }))
            .unwrap(),
        );
        after.external_imports.push("zustand".into());

        // Forward additive upgrade succeeds; reverse shrinking fails compatible_ui_upgrade.
        assert!(compatible_ui_upgrade(&before, &after, &[]));
        assert!(!compatible_ui_upgrade(&after, &before, &[]));

        // Mutating an existing view entry fails even when matched by ID.
        let mut mutated = after.clone();
        mutated.views[1].entry = Some("ui/changed.mjs".into());
        assert!(!compatible_ui_upgrade(&before, &mutated, &[]));

        // Removing an existing external import fails.
        let mut dropped_import = after.clone();
        dropped_import.external_imports.retain(|i| i != "react");
        assert!(!compatible_ui_upgrade(&before, &dropped_import, &[]));

        // Removing settings_view fails forward upgrade.
        let mut dropped_settings = after.clone();
        dropped_settings.settings_view = None;
        assert!(!compatible_ui_upgrade(
            &before,
            &dropped_settings,
            &["ui:view"]
        ));
    }
}
