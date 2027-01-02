//! Narrow extensions of a parallel service's existing client module.
//! The caller has already checked the retained artifact digest for rollback.
use agistack_runtime::scoped_api::service::{service_name, stream_service};
use agistack_runtime::{
    manifest::PluginUiSlotScope, session_module, PluginManifestV2, PluginRuntimeKind,
    PluginUiRenderer, PluginUiViewChrome,
};

use super::session_approval::ui_grants;

pub(super) fn compatible(
    before: &PluginManifestV2,
    next: &PluginManifestV2,
    approved: &[&str],
    restoring: bool,
) -> bool {
    if before.id != next.id
        || !stream_service(before)
        || !stream_service(next)
        || service_name(before).ok() != service_name(next).ok()
        || before.runtime.kind != PluginRuntimeKind::WasmModule
        || before.runtime.kind != next.runtime.kind
        || before.assets.ui_dir.is_none()
        || before.assets.ui_dir != next.assets.ui_dir
    {
        return false;
    }

    if before.ui.settings_view.is_none() && next.ui.settings_view.is_none() {
        return existing_view_change(before, next, restoring);
    }
    if selector_export_alias(before, next) || (restoring && selector_export_alias(next, before)) {
        return true;
    }
    if !declares_ui_grants(before) || !declares_ui_grants(next) {
        return false;
    }

    match (&before.ui.settings_view, &next.ui.settings_view) {
        // A first settings page still needs explicit consent to use ui:view.
        (None, Some(_)) if approved.contains(&"ui:view") => adds_settings(before, next),
        (Some(_), None) if restoring => adds_settings(next, before),
        (Some(_), Some(_)) => {
            adds_navigation(before, next) || (restoring && adds_navigation(next, before))
        }
        _ => false,
    }
}

// Both published modules export the same selector as default and by name.
// Keep the old lease intact and accept only the declaration of that alias.
fn selector_export_alias(original: &PluginManifestV2, named: &PluginManifestV2) -> bool {
    named.version == "0.3.1" && named_selector(original).as_ref() == Some(named)
}

// Only this published adapter exposed the same selector both ways. Its
// standalone successor may take the same alias when draining the adapter.
pub(super) fn named_selector(original: &PluginManifestV2) -> Option<PluginManifestV2> {
    if original.id != "agistack.cloud-edge"
        || original.version != "0.3.0"
        || !matches!(service_name(original), Ok(Some("cloud-edge")))
        || !granted_view(original)
    {
        return None;
    }
    let [slot] = original.ui.slots.as_slice() else {
        return None;
    };
    if slot.id != "execution-target-selector"
        || slot.slot != "composer.toolbar"
        || slot.scope != PluginUiSlotScope::SessionMaybe
        || slot.entry.as_deref() != Some("ui/client.mjs")
        || slot.export_name.is_some()
    {
        return None;
    }
    let mut expected = original.clone();
    expected.version = "0.3.1".into();
    expected.ui.slots[0].export_name = Some("ExecutionTargetSelector".into());
    Some(expected)
}

// A view-only service already has a client entry, even without a settings
// section. Its slots and navigation must resolve to that one authorized view.
fn granted_view(m: &PluginManifestV2) -> bool {
    let [view] = m.ui.views.as_slice() else {
        return false;
    };
    let granted = |grant: &str| m.permissions.required.iter().any(|p| p == grant);
    !session_module(m)
        && m.ui.sandboxed()
        && granted("ui:client_module")
        && granted("ui:view")
        && view.renderer == PluginUiRenderer::ClientModule
        && view.entry.as_deref().is_some_and(|s| !s.is_empty())
        && view.declarative_spec.is_none()
        && m.ui.slots.iter().all(|s| {
            s.renderer == PluginUiRenderer::ClientModule
                && s.entry == view.entry
                && granted(&format!("ui:slot:{}", s.slot))
        })
        && m.ui.commands.iter().all(|c| {
            c.event_topic.is_none()
                && c.view_id.as_ref().is_some_and(|target| {
                    target == &view.id || target == &format!("{}:{}", m.id, view.id)
                })
        })
}

fn existing_view_change(
    before: &PluginManifestV2,
    next: &PluginManifestV2,
    restoring: bool,
) -> bool {
    if !granted_view(before) || !granted_view(next) {
        return false;
    }
    if slot_copy_only(before, next) {
        return true;
    }
    let mut normalized = next.clone();
    normalized.version.clone_from(&before.version);
    match (before.ui.commands.as_slice(), next.ui.commands.as_slice()) {
        ([], [_]) if before.ui.slots.is_empty() => normalized.ui.commands.clear(),
        ([_], []) if restoring && before.ui.slots.is_empty() => {
            normalized.ui.commands.clone_from(&before.ui.commands);
        }
        _ => {
            let old = &before.ui.views[0];
            let view = &mut normalized.ui.views[0];
            // A full-screen page can rejoin the shell without acquiring a
            // new entry. Only the retained build may restore full screen.
            if old.chrome == view.chrome
                || (!restoring && view.chrome != PluginUiViewChrome::Standard)
            {
                return false;
            }
            view.chrome = old.chrome;
            view.nav_group.clone_from(&old.nav_group);
        }
    }
    normalized == *before
}

fn slot_copy_only(before: &PluginManifestV2, next: &PluginManifestV2) -> bool {
    let ([old], [new]) = (before.ui.slots.as_slice(), next.ui.slots.as_slice()) else {
        return false;
    };
    if old.title == new.title && old.description == new.description {
        return false;
    }
    // Only the label and explanation are cosmetic. Backend changes still go
    // through service preflight and permission review before replacement.
    let mut ui = next.ui.clone();
    ui.slots[0].title.clone_from(&old.title);
    ui.slots[0].description.clone_from(&old.description);
    let same_grants = |old: &[String], new: &[String]| {
        old.iter()
            .filter(|p| p.starts_with("ui:"))
            .eq(new.iter().filter(|p| p.starts_with("ui:")))
    };
    ui == before.ui
        && same_grants(&before.permissions.required, &next.permissions.required)
        && same_grants(&before.permissions.optional, &next.permissions.optional)
}

// Also checks that all client entries use the same slot module and that
// commands only open a declared view of this plugin, without sending events.
fn declares_ui_grants(m: &PluginManifestV2) -> bool {
    ui_grants(m).is_some_and(|required| {
        required
            .iter()
            .all(|cap| m.permissions.required.iter().any(|p| p == cap))
    })
}

fn adds_settings(base: &PluginManifestV2, extended: &PluginManifestV2) -> bool {
    let mut ui = extended.ui.clone();
    let (Some(settings), [slot]) = (ui.settings_view.take(), base.ui.slots.as_slice()) else {
        return false;
    };
    base.ui.views.is_empty()
        && ui.same_entries(&base.ui)
        && slot.renderer == PluginUiRenderer::ClientModule
        && slot.entry.as_deref().is_some_and(|entry| !entry.is_empty())
        && settings.id == slot.id
        && settings.nav_group == "settings"
        && settings.declarative_spec.is_none()
}

fn adds_navigation(base: &PluginManifestV2, extended: &PluginManifestV2) -> bool {
    let ([slot], Some(settings), [view], [_]) = (
        base.ui.slots.as_slice(),
        &base.ui.settings_view,
        extended.ui.views.as_slice(),
        extended.ui.commands.as_slice(),
    ) else {
        return false;
    };
    if session_module(base)
        || !base.ui.sandboxed()
        || !base.ui.views.is_empty()
        || !base.ui.commands.is_empty()
        || slot.renderer != PluginUiRenderer::ClientModule
        || slot.entry.as_deref().is_none_or(str::is_empty)
        || settings.id != slot.id
        || settings.nav_group != "settings"
        || settings.declarative_spec.is_some()
        || view.id != slot.id
        || view.chrome != PluginUiViewChrome::Standard
        || view.declarative_spec.is_some()
    {
        return false;
    }

    // Keep every previously reachable endpoint, permission, setting and UI
    // entry unchanged for pinned panels. No extra grant or migration is needed.
    let mut without_navigation = extended.clone();
    without_navigation.version.clone_from(&base.version);
    without_navigation.ui.views.clear();
    without_navigation.ui.commands.clear();
    without_navigation == *base
}
