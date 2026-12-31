use super::*;
use crate::lifecycle::ui_contract::same_ui_contract;
use agistack_runtime::{PluginRuntimeKind, PluginUiRenderer};

fn releases() -> (PluginManifestV2, PluginManifestV2) {
    let mut base = PluginManifestV2::new(
        "test.notes",
        "Notes",
        "1.0.0",
        PluginRuntimeKind::WasmModule,
    );
    base.runtime.parallel = true;
    base.assets.ui_dir = Some("ui".into());
    base.permissions.required = vec![
        "event:request:host.service.notes".into(),
        "ui:client_module".into(),
        "ui:slot:workspace.resources".into(),
    ];
    base.ui.slots = serde_json::from_value(json!([{
        "slot":"workspace.resources", "id":"notes", "title":"Notes", "renderer":"client_module",
        "entry":"ui/client.mjs", "export_name":"NotesPanel"
    }]))
    .unwrap();
    let mut next = base.clone();
    next.version = "1.0.1".into();
    next.permissions.required.push("ui:view".into());
    next.ui.settings_view = serde_json::from_value(json!({
        "id":"notes", "title":"Notes", "nav_group":"settings",
        "renderer":"client_module", "entry":"ui/client.mjs"
    }))
    .unwrap();
    (base, next)
}

#[test]
fn adding_settings_requires_approval_and_removal_requires_the_saved_release() {
    let (base, next) = releases();
    assert!(parallel_ui::compatible(&base, &next, &["ui:view"], false));
    assert!(!parallel_ui::compatible(&base, &next, &[], false));
    assert!(!parallel_ui::compatible(&base, &next, &["other"], true));
    assert!(!parallel_ui::compatible(&next, &base, &["ui:view"], false));
    assert!(parallel_ui::compatible(&next, &base, &[], true));
    // A second rollback may restore the newer release, with fresh consent.
    assert!(parallel_ui::compatible(&base, &next, &["ui:view"], true));
}

#[test]
fn both_directions_preserve_the_existing_service_and_slot() {
    let (base, next) = releases();
    let denied = |other: PluginManifestV2| {
        assert!(!parallel_ui::compatible(&base, &other, &["ui:view"], false));
        assert!(!parallel_ui::compatible(&other, &base, &[], true));
    };
    let mut changed = next.clone();
    changed.permissions.required[0] = "event:request:host.service.other".into();
    denied(changed);
    let mut changed = next.clone();
    changed.runtime.parallel = false;
    denied(changed);
    let mut changed = next.clone();
    changed.permissions.required.retain(|p| p != "ui:view");
    denied(changed);
    let mut changed = next.clone();
    changed.ui.settings_view.as_mut().unwrap().entry = Some("ui/other.mjs".into());
    denied(changed);
    let mut changed = next.clone();
    changed.ui.settings_view.as_mut().unwrap().renderer = PluginUiRenderer::SandboxIframe;
    denied(changed);
    let mut changed = next.clone();
    changed.ui.slots[0].export_name = Some("Changed".into());
    denied(changed);
    let mut changed = next.clone();
    changed.ui.slots.clear();
    denied(changed);
    let mut changed = next.clone();
    changed.ui.external_imports.push("other".into());
    denied(changed);
    let mut changed = next;
    changed
        .ui
        .views
        .push(changed.ui.settings_view.clone().unwrap());
    denied(changed);
}

fn navigation() -> (PluginManifestV2, PluginManifestV2) {
    let (_, mut base) = releases();
    base.ui.isolation = Some("sandbox".into());
    let mut next = base.clone();
    next.version = "1.1.0".into();
    next.ui.views = serde_json::from_value(json!([{
        "id":"notes", "title":"Notes", "nav_group":"environment",
        "renderer":"client_module", "entry":"ui/client.mjs"
    }]))
    .unwrap();
    next.ui.commands = serde_json::from_value(json!([{
        "id":"open-notes", "title":"Open Notes", "view_id":"test.notes:notes"
    }]))
    .unwrap();
    (base, next)
}

#[test]
fn navigation_reuses_existing_grants_and_only_a_saved_rollback_can_remove_it() {
    let (base, next) = navigation();
    assert!(parallel_ui::compatible(&base, &next, &[], false));
    assert!(!parallel_ui::compatible(&next, &base, &["ui:view"], false));
    assert!(parallel_ui::compatible(&next, &base, &[], true));
    assert!(parallel_ui::compatible(&base, &next, &[], true));
    assert!(!same_ui_contract(&base.ui, &next.ui));
}

#[test]
fn navigation_preserves_the_existing_sandbox_service_and_all_other_entries() {
    let (base, next) = navigation();
    let deny = |edit: fn(&mut PluginManifestV2)| {
        let mut changed = next.clone();
        edit(&mut changed);
        assert!(!parallel_ui::compatible(
            &base,
            &changed,
            &["ui:view"],
            false
        ));
        assert!(!parallel_ui::compatible(&changed, &base, &[], true));
    };
    deny(|m| m.ui.commands[0].view_id = Some("other:notes".into()));
    deny(|m| m.ui.commands[0].view_id = None);
    deny(|m| m.ui.commands[0].event_topic = Some("notes.edit".into()));
    deny(|m| m.ui.commands.push(m.ui.commands[0].clone()));
    deny(|m| m.ui.views.push(m.ui.views[0].clone()));
    deny(|m| m.ui.views[0].entry = Some("ui/new.mjs".into()));
    deny(|m| m.ui.views[0].renderer = PluginUiRenderer::SandboxIframe);
    deny(|m| m.ui.views[0].chrome = agistack_runtime::PluginUiViewChrome::Fullscreen);
    deny(|m| m.ui.views[0].declarative_spec = Some(json!({})));
    deny(|m| m.ui.settings_view = None);
    deny(|m| m.ui.slots[0].export_name = None);
    deny(|m| m.ui.external_imports.push("other".into()));
    deny(|m| m.ui.isolation = None);
    deny(|m| m.assets.ui_dir = Some("other".into()));
    deny(|m| m.runtime.parallel = false);
    deny(|m| m.permissions.required.push("storage:kv:self".into()));
    deny(|m| m.permissions.required.retain(|g| g != "ui:view"));
    deny(|m| m.permissions.required[0] = "event:request:host.service.other".into());
    deny(|m| m.settings.secret_fields.push("secret".into()));
    deny(|m| {
        m.routes = serde_json::from_value(json!([{"method":"GET","path":"/other"}])).unwrap();
    });
}

#[test]
fn navigation_cannot_bypass_session_pinning_or_infer_missing_grants() {
    for (remove, add) in [
        ("", "event:request:host.session.document"),
        ("ui:view", ""),
        ("ui:client_module", ""),
        ("event:request:host.service.notes", ""),
    ] {
        let (mut base, mut next) = navigation();
        for manifest in [&mut base, &mut next] {
            manifest.permissions.required.retain(|p| p != remove);
            if !add.is_empty() {
                manifest.permissions.required.push(add.into());
            }
        }
        assert!(!parallel_ui::compatible(&base, &next, &["ui:view"], false));
        assert!(!parallel_ui::compatible(&next, &base, &[], true));
    }
}

fn view_only() -> (PluginManifestV2, PluginManifestV2) {
    let (_, mut next) = navigation();
    next.ui.slots.clear();
    next.ui.settings_view = None;
    next.permissions
        .required
        .retain(|p| !p.starts_with("ui:slot:"));
    let mut base = next.clone();
    base.version = "1.0.0".into();
    base.ui.commands.clear();
    (base, next)
}

#[test]
fn an_existing_view_can_gain_a_navigation_command_and_rollback_removes_it() {
    let (base, next) = view_only();
    assert!(parallel_ui::compatible(&base, &next, &[], false));
    assert!(!parallel_ui::compatible(&next, &base, &[], false));
    assert!(parallel_ui::compatible(&next, &base, &[], true));

    let deny = |edit: fn(&mut PluginManifestV2)| {
        let mut candidate = next.clone();
        edit(&mut candidate);
        assert!(!parallel_ui::compatible(&base, &candidate, &[], false));
        assert!(!parallel_ui::compatible(&candidate, &base, &[], true));
    };
    deny(|m| m.ui.commands[0].event_topic = Some("notes.write".into()));
    deny(|m| m.ui.commands[0].view_id = Some("other:notes".into()));
    deny(|m| m.ui.commands.clear());
    deny(|m| m.ui.commands.push(m.ui.commands[0].clone()));
    deny(|m| m.ui.views[0].entry = Some("ui/new.mjs".into()));
    deny(|m| m.permissions.required.push("storage:kv:self".into()));
    for grant in ["ui:view", "ui:client_module"] {
        let (mut base, mut next) = view_only();
        for manifest in [&mut base, &mut next] {
            manifest.permissions.required.retain(|p| p != grant);
        }
        assert!(!parallel_ui::compatible(&base, &next, &[grant], false));
    }
}

#[test]
fn a_fullscreen_view_can_rejoin_the_host_without_rebinding_its_command() {
    let (_, mut next) = view_only();
    next.permissions
        .required
        .push("ui:slot:header.actions".into());
    next.ui.slots = serde_json::from_value(json!([{
        "slot":"header.actions", "id":"open-notes", "title":"Notes",
        "renderer":"client_module", "entry":"ui/client.mjs", "export_name":"OpenNotes",
        "action_view":"test.notes:notes"
    }]))
    .unwrap();
    next.ui.views[0].nav_group = "work".into();
    let mut base = next.clone();
    base.version = "1.0.0".into();
    base.ui.views[0].chrome = agistack_runtime::PluginUiViewChrome::Fullscreen;
    base.ui.views[0].nav_group = "standalone".into();
    assert!(parallel_ui::compatible(&base, &next, &[], false));
    assert!(parallel_ui::compatible(&next, &base, &[], true));
    let mut changed = next.clone();
    changed.ui.slots[0].action_view = Some("other:notes".into());
    assert!(!parallel_ui::compatible(&base, &changed, &[], false));
    next.ui.commands[0].event_topic = Some("notes.write".into());
    assert!(!parallel_ui::compatible(&base, &next, &[], false));
}

#[test]
fn a_panel_can_change_its_copy_without_changing_its_lease_or_behavior() {
    let (mut base, _) = view_only();
    base.permissions
        .required
        .push("ui:slot:rightbar.tab.body".into());
    base.ui.slots = serde_json::from_value(json!([{
        "slot":"rightbar.tab.body", "id":"live", "title":"Live", "description":"Live status",
        "scope":"session_maybe", "renderer":"client_module", "entry":"ui/client.mjs",
        "export_name":"LiveTab"
    }]))
    .unwrap();
    let mut next = base.clone();
    next.version = "1.1.0".into();
    next.ui.slots[0].title = "Activity".into();
    next.ui.slots[0].description = "Inspect or pause activity".into();
    // Backend service and grant changes are reviewed outside the UI check.
    next.permissions
        .required
        .push("route:register:/activity".into());
    assert!(parallel_ui::compatible(&base, &next, &[], false));
    assert!(parallel_ui::compatible(&next, &base, &[], true));

    let deny = |edit: fn(&mut PluginManifestV2)| {
        let mut candidate = next.clone();
        edit(&mut candidate);
        assert!(!parallel_ui::compatible(&base, &candidate, &[], false));
        assert!(!parallel_ui::compatible(&candidate, &base, &[], true));
    };
    deny(|m| m.ui.slots[0].entry = Some("ui/new.mjs".into()));
    deny(|m| m.ui.slots[0].action_event = Some("activity.start".into()));
    deny(|m| m.ui.slots[0].export_name = Some("OtherTab".into()));
    deny(|m| m.ui.views[0].id = "other".into());
    deny(|m| m.ui.isolation = None);
    deny(|m| {
        m.permissions
            .required
            .retain(|p| !p.starts_with("ui:slot:"))
    });
    deny(|m| m.permissions.required.push("ui:slot:header.actions".into()));
    deny(|m| {
        m.permissions
            .required
            .push("event:request:host.session.document".into())
    });
    deny(|m| m.runtime.parallel = false);
}

fn cloud_edge_releases() -> (PluginManifestV2, PluginManifestV2) {
    // The published manifests differ only in version and the selector export.
    let mut named: PluginManifestV2 = toml::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../plugins/agistack.cloud-edge/agistack-plugin.toml"
    )))
    .unwrap();
    named.version = "0.3.1".into();
    let mut original = named.clone();
    original.version = "0.3.0".into();
    original.ui.slots[0].export_name = None;
    original.validate().unwrap();
    named.validate().unwrap();
    (original, named)
}

#[test]
fn cloud_edge_selector_accepts_upgrade_and_retained_rollback_only() {
    let (original, named) = cloud_edge_releases();
    assert!(!same_ui_contract(&original.ui, &named.ui));
    assert_eq!(
        classify_replacement(&original, &named, &[], false),
        Ok(ReplacementMode::Normal)
    );
    assert_eq!(
        classify_replacement(&named, &original, &[], true),
        Ok(ReplacementMode::Normal)
    );
    // A second rollback may restore the retained newer package.
    assert_eq!(
        classify_replacement(&original, &named, &[], true),
        Ok(ReplacementMode::Normal)
    );
    assert!(classify_replacement(&named, &original, &[], false).is_err());
}

#[test]
fn cloud_edge_selector_rejects_other_surfaces_and_authority_changes() {
    let (original, named) = cloud_edge_releases();
    let deny = |old: &PluginManifestV2, new: &PluginManifestV2| {
        let approved = &["ui:slot:header.actions"];
        assert!(classify_replacement(old, new, approved, false).is_err());
        assert!(classify_replacement(new, old, approved, true).is_err());
    };
    let change = |edit: fn(&mut PluginManifestV2)| {
        let mut candidate = named.clone();
        edit(&mut candidate);
        deny(&original, &candidate);
    };
    change(|m| m.ui.slots[0].export_name = Some("OtherSelector".into()));
    change(|m| m.ui.slots[0].entry = Some("ui/other.mjs".into()));
    change(|m| m.ui.slots[0].action_event = Some("unrelated.event".into()));
    change(|m| m.ui.settings_view = None);
    change(|m| m.permissions.required.push("ui:slot:header.actions".into()));
    change(|m| m.routes.clear());
    change(|m| m.events.handles.clear());
    change(|m| m.version = "0.3.2".into());
    let mut already_named = original.clone();
    already_named.ui.slots[0].export_name = Some("OtherSelector".into());
    deny(&already_named, &named);
    let both = |edit: fn(&mut PluginManifestV2)| {
        let (mut old, mut new) = (original.clone(), named.clone());
        edit(&mut old);
        edit(&mut new);
        deny(&old, &new);
    };
    both(|m| m.id = "test.other".into());
    both(|m| m.permissions.required[0] = "event:request:host.service.other".into());
    both(|m| m.ui.isolation = None);
    both(|m| m.ui.slots[0].id = "another-selector".into());
    both(|m| m.ui.slots[0].slot = "header.actions".into());
    both(|m| m.ui.slots[0].scope = agistack_runtime::manifest::PluginUiSlotScope::Root);
    both(|m| m.ui.slots[0].renderer = PluginUiRenderer::SandboxIframe);
    both(|m| m.ui.slots[0].entry = Some("ui/other.mjs".into()));
    both(|m| {
        m.permissions
            .required
            .retain(|p| !p.starts_with("ui:slot:"))
    });
}
