use super::super::delivery::validate_data_transition;
use super::*;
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
