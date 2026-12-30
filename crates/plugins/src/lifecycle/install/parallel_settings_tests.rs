use super::*;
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
