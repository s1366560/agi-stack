//! Narrow extensions of a parallel service's existing client module.
//! The caller has already checked the retained artifact digest for rollback.
use agistack_runtime::scoped_api::service::{service_name, stream_service};
use agistack_runtime::{
    session_module, PluginManifestV2, PluginRuntimeKind, PluginUiRenderer, PluginUiViewChrome,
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
        || !declares_ui_grants(before)
        || !declares_ui_grants(next)
    {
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
