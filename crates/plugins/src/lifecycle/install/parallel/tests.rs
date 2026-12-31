use super::*;
#[test]
fn exiting_an_adapter_preserves_consumers_and_only_rollback_can_reverse_it() {
    let mut old = PluginManifestV2::new(
        "test.notes",
        "Notes",
        "1.0.0",
        agistack_runtime::PluginRuntimeKind::WasmModule,
    );
    old.runtime.parallel = true;
    let mut new = old.clone();
    old.permissions
        .required
        .push("event:request:host.service.notes".into());
    assert!(!adapter_transition(&old, &new, false));
    new.schema_version = agistack_runtime::PLUGIN_SCHEMA_VERSION_V3.into();
    new.delivery = Some(
        serde_json::from_value(json!({
            "abi_major":3, "data_read_min":1, "data_read_max":1, "data_write":1
        }))
        .unwrap(),
    );
    assert!(adapter_transition(&old, &new, false));
    assert!(!adapter_transition(&new, &old, false));
    assert!(adapter_transition(&new, &old, true));
    new.provides.push("capability:unexpected".into());
    assert!(!adapter_transition(&old, &new, false));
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
fn legacy_and_v3_must_agree_on_persisted_data_in_both_directions() {
    let old = PluginManifestV2::new(
        "test.notes",
        "Notes",
        "1.0.0",
        agistack_runtime::PluginRuntimeKind::Declarative,
    );
    let mut new = old.clone();
    new.delivery = Some(
        serde_json::from_value(
            json!({"abi_major":3,"data_read_min":1,"data_read_max":2,"data_write":1}),
        )
        .unwrap(),
    );
    validate_data_transition(&old, &new).unwrap();
    new.delivery.as_mut().unwrap().data_write = 2;
    assert!(validate_data_transition(&old, &new).is_err());
    assert!(validate_data_transition(&new, &old).is_err());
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
    let mut protocol_consumer = consumer.clone();
    protocol_consumer.delivery = Some(serde_json::from_value(json!({"abi_major":3,"data_read_min":1,"data_read_max":1,"data_write":1,"requires":{"capability:tools":1}})).unwrap());
    assert!(validate_consumers(&provider, &provider, &[protocol_consumer]).is_err());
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
