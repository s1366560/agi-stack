//! Pure manifest-compatibility and transition checks for parallel plugin upgrades.
use std::collections::BTreeSet;

use agistack_runtime::scoped_api::service::{service_name, stream_service};
use agistack_runtime::{
    permission_matches, PluginEventsSpec, PluginManifestV2, PluginRouteSpec, PluginRuntimeKind,
    PluginUiRenderer,
};

use super::session_approval;
use crate::lifecycle::ui_contract::{compatible_ui_upgrade, same_ui_contract};
use crate::market_packs::provides;

pub(super) const CONTRACT_CHANGED: &str =
    "cannot change session binding contract or stream interface during replacement";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReplacementMode {
    Normal,
    /// Forward upgrade from a `host.service.*` stream adapter to a standalone
    /// `WasmModule` backed by generic Host ports.
    StreamToStandalone,
    /// Symmetric rollback from a standalone `WasmModule` back to a retained
    /// `host.service.*` stream adapter.
    StandaloneToStreamRollback,
    /// Rollback that removes additive UI, route, or event entries introduced in
    /// the current release; requires full drain of active leases and executions.
    ShrinkingRollback,
}

fn all_new_required_approved(
    before: &PluginManifestV2,
    next: &PluginManifestV2,
    approved: &[&str],
) -> bool {
    let mut added_any = false;
    for cap in &next.permissions.required {
        let already_had = before
            .permissions
            .required
            .iter()
            .any(|old| permission_matches(old, cap));
        if !already_had {
            added_any = true;
            if !approved.contains(&cap.as_str()) {
                return false;
            }
        }
    }
    added_any
}

pub(crate) fn all_added_permissions_approved(
    before: &PluginManifestV2,
    next: &PluginManifestV2,
    approved: &[&str],
) -> bool {
    next.permissions.required.iter().all(|cap| {
        before
            .permissions
            .required
            .iter()
            .any(|old| permission_matches(old, cap))
            || approved.contains(&cap.as_str())
    })
}

pub(crate) fn additive_routes(before: &[PluginRouteSpec], after: &[PluginRouteSpec]) -> bool {
    before
        .iter()
        .all(|old| after.iter().any(|candidate| candidate == old))
}

pub(crate) fn additive_events(before: &PluginEventsSpec, after: &PluginEventsSpec) -> bool {
    before
        .publishes
        .iter()
        .all(|e| after.publishes.iter().any(|c| c == e))
        && before
            .subscribes
            .iter()
            .all(|e| after.subscribes.iter().any(|c| c == e))
        && before
            .handles
            .iter()
            .all(|e| after.handles.iter().any(|c| c == e))
        && before
            .intercepts
            .iter()
            .all(|e| after.intercepts.iter().any(|c| c == e))
        && before
            .metadata_only_topics
            .iter()
            .all(|t| after.metadata_only_topics.iter().any(|c| c == t))
}

fn requests_generic_host_port(manifest: &PluginManifestV2) -> bool {
    manifest.permissions.required.iter().any(|cap| {
        cap.starts_with("event:request:host.") && !cap.starts_with("event:request:host.service.")
    })
}

/// Allow upgrading a `stream_service` Wasm plugin into a standalone `WasmModule`
/// backed by generic Host ports when routes/UI/events are preserved (or additively
/// extended) and all newly required permissions were explicitly approved.
pub(super) fn stream_to_standalone_transition(
    before: &PluginManifestV2,
    next: &PluginManifestV2,
    approved: &[&str],
) -> bool {
    before.id == next.id
        && before.runtime.kind == PluginRuntimeKind::WasmModule
        && next.runtime.kind == PluginRuntimeKind::WasmModule
        && stream_service(before)
        && !stream_service(next)
        && !agistack_runtime::session_module(before)
        && !agistack_runtime::session_module(next)
        && compatible_ui_upgrade(&before.ui, &next.ui, approved)
        && additive_routes(&before.routes, &next.routes)
        && additive_events(&before.events, &next.events)
        && requests_generic_host_port(next)
        && all_new_required_approved(before, next, approved)
}

/// Allow symmetric rollback from a standalone `WasmModule` back to its retained
/// `stream_service` predecessor when routes/UI match (or shrink cleanly) and the
/// restored service permissions were explicitly approved.
pub(super) fn standalone_to_stream_rollback(
    before: &PluginManifestV2,
    next: &PluginManifestV2,
    approved: &[&str],
    restoring: bool,
) -> bool {
    restoring
        && before.id == next.id
        && before.runtime.kind == PluginRuntimeKind::WasmModule
        && next.runtime.kind == PluginRuntimeKind::WasmModule
        && !stream_service(before)
        && stream_service(next)
        && service_name(next).is_ok()
        && !agistack_runtime::session_module(before)
        && !agistack_runtime::session_module(next)
        && compatible_ui_upgrade(&next.ui, &before.ui, &["ui:view"])
        && additive_routes(&next.routes, &before.routes)
        && additive_events(&next.events, &before.events)
        && all_new_required_approved(before, next, approved)
}

pub(super) fn is_shrinking_surface(before: &PluginManifestV2, next: &PluginManifestV2) -> bool {
    !same_ui_contract(&before.ui, &next.ui)
        || before.routes != next.routes
        || before.events != next.events
}

fn is_valid_shrinking_rollback(
    before: &PluginManifestV2,
    next: &PluginManifestV2,
    approved: &[&str],
) -> bool {
    before.runtime.kind == next.runtime.kind
        && (compatible_ui_upgrade(&next.ui, &before.ui, &["ui:view"])
            || settings_transition(before, next, approved, true))
        && additive_routes(&next.routes, &before.routes)
        && additive_events(&next.events, &before.events)
        && all_added_permissions_approved(before, next, approved)
}

pub(super) fn classify_replacement(
    before: &PluginManifestV2,
    next: &PluginManifestV2,
    approved: &[&str],
    restoring: bool,
) -> Result<ReplacementMode, &'static str> {
    if restoring && restores_panel(before, next) {
        return Ok(ReplacementMode::Normal);
    }
    if agistack_runtime::session_module(before) != agistack_runtime::session_module(next) {
        return Err(CONTRACT_CHANGED);
    }
    if stream_service(before) && !stream_service(next) {
        return if stream_to_standalone_transition(before, next, approved) {
            Ok(ReplacementMode::StreamToStandalone)
        } else {
            Err(CONTRACT_CHANGED)
        };
    }
    if !stream_service(before) && stream_service(next) {
        return if standalone_to_stream_rollback(before, next, approved, restoring) {
            Ok(ReplacementMode::StandaloneToStreamRollback)
        } else {
            Err(CONTRACT_CHANGED)
        };
    }
    if stream_service(before) && stream_service(next) {
        if service_name(before).ok() != service_name(next).ok() {
            return Err(CONTRACT_CHANGED);
        }
        if same_ui_contract(&before.ui, &next.ui)
            && before.routes == next.routes
            && before.events == next.events
        {
            return Ok(ReplacementMode::Normal);
        }
        if restoring && is_valid_shrinking_rollback(before, next, approved) {
            return Ok(ReplacementMode::ShrinkingRollback);
        }
        let forward_ok = (compatible_ui_upgrade(&before.ui, &next.ui, approved)
            || settings_transition(before, next, approved, restoring))
            && additive_routes(&before.routes, &next.routes)
            && additive_events(&before.events, &next.events)
            && all_added_permissions_approved(before, next, approved);
        return if forward_ok {
            Ok(ReplacementMode::Normal)
        } else {
            Err(CONTRACT_CHANGED)
        };
    }
    if restoring && is_shrinking_surface(before, next) {
        return if is_valid_shrinking_rollback(before, next, approved) {
            Ok(ReplacementMode::ShrinkingRollback)
        } else {
            Err(CONTRACT_CHANGED)
        };
    }
    if before.runtime.kind == PluginRuntimeKind::WasmModule
        && !agistack_runtime::session_module(before)
    {
        let forward_ok = before.runtime.kind == next.runtime.kind
            && compatible_ui_upgrade(&before.ui, &next.ui, approved)
            && additive_routes(&before.routes, &next.routes)
            && additive_events(&before.events, &next.events)
            && all_added_permissions_approved(before, next, approved);
        return if forward_ok {
            Ok(ReplacementMode::Normal)
        } else {
            Err(CONTRACT_CHANGED)
        };
    }
    Ok(ReplacementMode::Normal)
}

// A provider may keep its callers running only when every existing
// required edge still resolves to that provider under the new version.
pub(super) fn validate_consumers(
    old: &PluginManifestV2,
    next: &PluginManifestV2,
    active: &[PluginManifestV2],
) -> Result<(), String> {
    for consumer in active.iter().filter(|m| m.id != old.id) {
        for dep in consumer
            .dependencies
            .iter()
            .filter(|dep| !dep.optional && provides(old, &dep.target))
        {
            if !provides(next, &dep.target)
                || dep.version_range.as_ref().is_some_and(|range| {
                    !crate::semver_matches_range(&next.version, range).unwrap_or(false)
                })
            {
                return Err(format!(
                    "{} requires compatible provider for {}",
                    consumer.id, dep.target
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn check_dependencies<'a>(
    m: &'a PluginManifestV2,
    all: &'a [PluginManifestV2],
    visiting: &mut BTreeSet<&'a str>,
    done: &mut BTreeSet<&'a str>,
    missing: &mut BTreeSet<String>,
) -> Result<(), String> {
    if done.contains(m.id.as_str()) {
        return Ok(());
    }
    if !visiting.insert(&m.id) {
        return Err(format!("circular dependency on {}", m.id));
    }
    for dep in &m.dependencies {
        let mut found = all.iter().filter(|p| provides(p, &dep.target));
        let first = found.next();
        if found.next().is_some() {
            return Err(format!("conflicting providers for {}", dep.target));
        }
        let selected = first.filter(|p| {
            dep.version_range
                .as_ref()
                .is_none_or(|v| crate::semver_matches_range(&p.version, v).unwrap_or(false))
        });
        if let Some(provider) = selected {
            check_dependencies(provider, all, visiting, done, missing)?;
        } else if dep.optional {
            missing.insert(dep.target.clone());
        } else {
            return Err(format!(
                "required dependency unavailable or incompatible: {}",
                dep.target
            ));
        }
    }
    visiting.remove(m.id.as_str());
    done.insert(&m.id);
    Ok(())
}

// A parallel service can expose its existing client module in Settings
// after explicit consent. Only rollback to the retained build can remove it.
// All prior entry points stay identical for pages with outstanding leases.
pub(super) fn settings_transition(
    before: &PluginManifestV2,
    next: &PluginManifestV2,
    approved: &[&str],
    restoring: bool,
) -> bool {
    let (base, extended) = match (&before.ui.settings_view, &next.ui.settings_view) {
        (None, Some(_)) if approved.contains(&"ui:view") => (before, next),
        (Some(_), None) if restoring => (next, before),
        _ => return false,
    };
    if base.id != extended.id
        || !stream_service(base)
        || !stream_service(extended)
        || service_name(base).ok() != service_name(extended).ok()
        || base.runtime.kind != PluginRuntimeKind::WasmModule
        || base.runtime.kind != extended.runtime.kind
        || base.assets.ui_dir.is_none()
        || base.assets.ui_dir != extended.assets.ui_dir
        || !base.ui.views.is_empty()
    {
        return false;
    }
    let mut ui = extended.ui.clone();
    let Some(settings) = ui.settings_view.take() else {
        return false;
    };
    let [slot] = base.ui.slots.as_slice() else {
        return false;
    };
    let declared = |m: &PluginManifestV2| {
        session_approval::ui_grants(m).is_some_and(|required| {
            required
                .iter()
                .all(|cap| m.permissions.required.iter().any(|p| p == cap))
        })
    };
    ui.same_entries(&base.ui)
        && slot.renderer == PluginUiRenderer::ClientModule
        && slot.entry.as_deref().is_some_and(|entry| !entry.is_empty())
        && settings.id == slot.id
        && settings.nav_group == "settings"
        && settings.declarative_spec.is_none()
        && declared(base)
        && declared(extended)
}

// A panel may add a read-only layout helper to an otherwise declarative UI.
// Only a revision-checked rollback to its retained artifact can remove that
// helper. Existing leases keep their signed UI and cannot call another handler.
pub(super) fn restores_panel(current: &PluginManifestV2, previous: &PluginManifestV2) -> bool {
    if current.runtime.kind != PluginRuntimeKind::WasmModule
        || previous.runtime.kind != PluginRuntimeKind::Declarative
        || previous.runtime.entry.is_some()
        || previous.ui.slots.is_empty()
        || !previous.routes.is_empty()
        || current.routes.is_empty()
        || current.routes.iter().any(|r| r.method != "GET")
        || !previous
            .permissions
            .required
            .iter()
            .all(|grant| grant.starts_with("ui:"))
        || !previous.permissions.optional.is_empty()
    {
        return false;
    }
    let mut panel = current.clone();
    panel.version.clone_from(&previous.version);
    panel.description.clone_from(&previous.description);
    if panel.runtime.is_process() && previous.supports_portable_runtime() {
        panel.schema_version.clone_from(&previous.schema_version);
        panel.runtime.execution = None;
        panel.runtime.activation = None;
    }
    panel.runtime.kind = PluginRuntimeKind::Declarative;
    panel.runtime.entry = None;
    for route in panel.routes.drain(..) {
        let grant = format!("route:register:{}", route.path);
        panel.permissions.required.retain(|cap| cap != &grant);
    }
    &panel == previous
}

// A validated service can keep its existing consumers and drain old calls
// when the only change to its authority is an explicitly approved extension.
// The retiring generation retains its original grants.
pub(super) fn can_drain_legacy(
    old: &PluginManifestV2,
    next: &PluginManifestV2,
    approved: &[&str],
) -> bool {
    if !old.runtime.parallel && stream_to_standalone_transition(old, next, approved) {
        return true;
    }
    if !stream_service(next)
        || service_name(old).ok() != service_name(next).ok()
        || old.routes != next.routes
        || old.events != next.events
    {
        return false;
    }
    if old.permissions.same_backend_permissions(&next.permissions)
        || agistack_runtime::scoped_api::service::first_ui_transition(old, next)
    {
        return true;
    }
    let mut before = next.permissions.clone();
    before.required.retain(|p| !approved.contains(&p.as_str()));
    !approved.is_empty()
        && !old.runtime.parallel
        && before.same_backend_permissions(&old.permissions)
}
