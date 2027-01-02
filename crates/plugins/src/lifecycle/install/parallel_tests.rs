use super::parallel_checks::{
    restores_panel, standalone_to_stream_rollback, stream_to_standalone_transition,
};
use super::*;

#[test]
fn stream_service_to_standalone_and_rollback_require_explicit_grants_and_matching_surface() {
    let mut stream = PluginManifestV2::new(
        "agistack.ptc-wasm",
        "PTC",
        "0.3.8",
        agistack_runtime::PluginRuntimeKind::WasmModule,
    );
    stream.runtime.parallel = true;
    stream.routes = serde_json::from_value(json!([{"method":"GET","path":"/status"}])).unwrap();
    stream.permissions.required = vec![
        "route:register:/status".into(),
        "event:request:host.service.ptc-wasm".into(),
        "event:request:ptc.callback.*".into(),
    ];

    let mut standalone = stream.clone();
    standalone.version = "0.4.0".into();
    standalone.permissions.required = vec![
        "route:register:/status".into(),
        "event:request:host.ptc.eval".into(),
        "event:request:ptc.callback.*".into(),
    ];

    // Forward upgrade requires explicit approval of new host.ptc.eval grant.
    assert!(!stream_to_standalone_transition(&stream, &standalone, &[]));
    assert!(stream_to_standalone_transition(
        &stream,
        &standalone,
        &["event:request:host.ptc.eval"]
    ));
    assert_eq!(
        classify_replacement(
            &stream,
            &standalone,
            &["event:request:host.ptc.eval"],
            false
        ),
        Ok(ReplacementMode::StreamToStandalone)
    );

    // Changing routes blocks stream -> standalone transition.
    let mut route_changed = standalone.clone();
    route_changed.routes.clear();
    assert!(!stream_to_standalone_transition(
        &stream,
        &route_changed,
        &["event:request:host.ptc.eval"]
    ));

    // Symmetric reverse rollback requires restoring=true and approved service grant.
    assert!(!standalone_to_stream_rollback(
        &standalone,
        &stream,
        &["event:request:host.service.ptc-wasm"],
        false
    ));
    assert!(!standalone_to_stream_rollback(
        &standalone,
        &stream,
        &[],
        true
    ));
    assert!(standalone_to_stream_rollback(
        &standalone,
        &stream,
        &["event:request:host.service.ptc-wasm"],
        true
    ));
    assert_eq!(
        classify_replacement(
            &standalone,
            &stream,
            &["event:request:host.service.ptc-wasm"],
            true
        ),
        Ok(ReplacementMode::StandaloneToStreamRollback)
    );
}

#[test]
fn additive_upgrade_and_shrinking_rollback_enforce_approval_and_restoring() {
    let mut v1 = PluginManifestV2::new(
        "demo.notes",
        "Notes",
        "1.0.0",
        agistack_runtime::PluginRuntimeKind::WasmModule,
    );
    v1.runtime.parallel = true;
    v1.routes = serde_json::from_value(json!([{"method":"GET","path":"/notes"}])).unwrap();
    v1.permissions.required = vec!["route:register:/notes".into()];

    let mut v2 = v1.clone();
    v2.version = "1.1.0".into();
    v2.routes
        .push(serde_json::from_value(json!({"method":"POST","path":"/notes/export"})).unwrap());
    v2.events
        .publishes
        .push(serde_json::from_value(json!({"topic":"notes.exported"})).unwrap());
    v2.permissions
        .required
        .push("route:register:/notes/export".into());
    v2.permissions
        .required
        .push("event:publish:notes.exported".into());

    // Both a new version and the exact same artifact republished after
    // rollback are additive. The retained slot grants no authority.
    for restoring in [false, true] {
        let approved = [
            "route:register:/notes/export",
            "event:publish:notes.exported",
        ];
        for n in 0..approved.len() {
            assert!(classify_replacement(&v1, &v2, &approved[..n], restoring).is_err());
        }
        assert_eq!(
            classify_replacement(&v1, &v2, &approved, restoring),
            Ok(ReplacementMode::Normal)
        );
    }

    // Non-rollback downgrade shrinking routes/events is rejected.
    assert!(classify_replacement(&v2, &v1, &[], false).is_err());
    // Rollback to retained V1 classifies as ShrinkingRollback (triggering strict drain guard).
    assert_eq!(
        classify_replacement(&v2, &v1, &[], true),
        Ok(ReplacementMode::ShrinkingRollback)
    );
}

#[test]
fn draining_a_legacy_provider_requires_an_exact_authorized_extension() {
    let mut old = PluginManifestV2::new(
        "test.notes",
        "Notes",
        "1.0.0",
        agistack_runtime::PluginRuntimeKind::WasmModule,
    );
    old.permissions.required = vec![
        "event:request:host.service.notes".into(),
        "storage:kv:self".into(),
    ];
    let mut new = old.clone();
    new.runtime.parallel = true;
    let added = "event:request:notes.edit";
    new.permissions.required.push(added.into());
    assert!(!can_drain_legacy(&old, &new, &[]));
    assert!(!can_drain_legacy(&old, &new, &["other"]));
    assert!(can_drain_legacy(&old, &new, &[added]));
    assert!(classify_replacement(&old, &new, &[], false).is_err());
    assert_eq!(
        classify_replacement(&old, &new, &[added], false),
        Ok(ReplacementMode::Normal)
    );
    // A replica sees the final grant set, including unchanged permissions.
    let grants: Vec<_> = new
        .permissions
        .required
        .iter()
        .map(String::as_str)
        .collect();
    assert_eq!(
        classify_replacement(&old, &new, &grants, true),
        Ok(ReplacementMode::Normal)
    );
    let mut routes = old.clone();
    routes.routes = serde_json::from_value(json!([{"method":"GET","path":"/notes"}])).unwrap();
    assert!(classify_replacement(&routes, &new, &grants, true).is_err());
    let mut renamed = old.clone();
    renamed.permissions.required[0] = "event:request:host.service.other".into();
    assert!(classify_replacement(&renamed, &new, &grants, true).is_err());
    new.permissions.required.remove(1);
    assert!(!can_drain_legacy(&old, &new, &[added]));
}

#[test]
fn only_an_unchanged_declarative_panel_can_retire_a_read_only_helper() {
    use agistack_runtime::PluginRuntimeKind;
    let mut panel = PluginManifestV2::new(
        "test.panel",
        "Panel",
        "1.0.0",
        PluginRuntimeKind::Declarative,
    );
    panel.schema_version = "2.1".into();
    panel.runtime.parallel = true;
    panel.permissions.required = vec!["ui:client_module".into(), "ui:slot:header.actions".into()];
    panel.ui.slots = serde_json::from_value(json!([{
        "slot":"header.actions", "id":"panel", "title":"Panel", "renderer":"client_module",
        "scope":"root", "entry":"ui/main.mjs", "export_name":"Panel"
    }]))
    .unwrap();
    let mut helper = panel.clone();
    helper.version = "2.0.0".into();
    helper.description = "With automatic sizing".into();
    helper.runtime.kind = PluginRuntimeKind::WasmModule;
    helper.runtime.entry = Some("backend/plugin.wasm".into());
    helper
        .permissions
        .required
        .insert(0, "route:register:/size".into());
    helper.routes = serde_json::from_value(json!([{"method":"GET","path":"/size"}])).unwrap();
    assert!(restores_panel(&helper, &panel));
    assert!(!restores_panel(&panel, &helper));
    helper.schema_version = "2.2".into();
    helper.runtime.execution = Some(agistack_runtime::PluginExecution::Process);
    helper.runtime.activation = Some(agistack_runtime::PluginActivation::OnRequest);
    helper.validate().unwrap();
    assert!(restores_panel(&helper, &panel));
    let mut changed = panel.clone();
    changed.ui.slots.clear();
    assert!(!restores_panel(&helper, &changed));
    let mut changed = helper.clone();
    changed.permissions.required.push("storage:kv:self".into());
    assert!(!restores_panel(&changed, &panel));
    helper.routes[0].method = "POST".into();
    assert!(!restores_panel(&helper, &panel));
}

#[test]
fn replacement_must_still_satisfy_enabled_consumers() {
    let mut provider = PluginManifestV2::new(
        "test.provider",
        "Service",
        "1.0.0",
        agistack_runtime::PluginRuntimeKind::Declarative,
    );
    provider.provides = vec!["capability:tools".into()];
    let mut consumer = PluginManifestV2::new(
        "test.consumer",
        "Client",
        "1.0.0",
        agistack_runtime::PluginRuntimeKind::Declarative,
    );
    consumer.dependencies =
        serde_json::from_value(json!([{"target":"capability:tools","version_range":"^1.0.0"}]))
            .unwrap();
    let active = [consumer];
    let mut next = provider.clone();
    next.version = "1.2.0".into();
    validate_consumers(&provider, &next, &active).unwrap();
    next.version = "2.0.0".into();
    assert!(validate_consumers(&provider, &next, &active).is_err());
    next.version = "1.2.0".into();
    next.provides.clear();
    assert!(validate_consumers(&provider, &next, &active).is_err());
}

#[test]
fn passive_subscribe_removal_stays_parallel_compatible() {
    let before: agistack_runtime::PluginEventsSpec = serde_json::from_value(json!({
        "subscribes": [{ "topic": "host.plugin.activated", "description": "legacy" }],
        "handles": [{ "topic": "tools.invoke.demo", "description": "tool" }]
    }))
    .unwrap();
    let mut after = before.clone();
    after.subscribes.clear();
    assert!(super::parallel_checks::additive_events(&before, &after));

    let mut broken = after.clone();
    broken.handles.clear();
    assert!(!super::parallel_checks::additive_events(&before, &broken));
}
