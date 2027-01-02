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
fn request_handlers_are_exclusive_but_subscribers_may_share_a_topic() {
    let mut a = PluginManifestV2::new(
        "test.alpha",
        "Alpha",
        "1.0.0",
        agistack_runtime::PluginRuntimeKind::WasmModule,
    );
    a.events = serde_json::from_value(json!({
        "handles":[{"topic":"notes.read"}],"subscribes":[{"topic":"notes.change"}]
    }))
    .unwrap();
    let mut b = a.clone();
    b.id = "test.beta".into();
    b.dependencies = serde_json::from_value(json!([{"target":"test.alpha"}])).unwrap();
    let check = |candidate: &PluginManifestV2| {
        check_dependencies(
            candidate,
            std::slice::from_ref(&a),
            &mut BTreeSet::new(),
            &mut BTreeSet::new(),
            &mut BTreeSet::new(),
        )
    };
    assert_eq!(
        check(&b).unwrap_err(),
        "conflicting provider for event:notes.read"
    );
    b.events.handles.clear();
    check(&b).unwrap();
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

#[test]
fn signed_serial_services_take_the_drain_path_on_first_v3_release() {
    use super::parallel_checks::adapter_cutover;
    let mut old = PluginManifestV2::new(
        "test.notes",
        "Notes",
        "1.0.0",
        agistack_runtime::PluginRuntimeKind::WasmModule,
    );
    old.permissions.required = vec!["event:request:host.service.notes".into()];
    let mut new = old.clone();
    new.runtime.parallel = true;
    new.schema_version = "3.0".into();
    new.delivery = Some(
        serde_json::from_value(json!({
            "abi_major":3, "data_read_min":1, "data_read_max":1, "data_write":1
        }))
        .unwrap(),
    );
    let grant = "event:request:host.task";
    new.permissions.required = vec![grant.into()];
    assert!(adapter_cutover(&old, &new));
    assert!(!can_drain_legacy(&old, &new, &[]));
    assert!(can_drain_legacy(&old, &new, &[grant]));
    assert_eq!(
        classify_replacement(&old, &new, &[grant], false),
        Ok(ReplacementMode::StreamToStandalone)
    );
    assert!(!adapter_cutover(&new, &new));
    for field in ["routes", "settings", "projections"] {
        let mut incompatible = old.clone();
        match field {
            "routes" => {
                incompatible.routes =
                    serde_json::from_value(json!([{"method":"GET","path":"/notes"}])).unwrap()
            }
            "settings" => incompatible.settings.defaults = json!({"enabled":true}),
            _ => {
                incompatible.projections =
                    serde_json::from_value(json!([{"id":"notes","event_types":["notes.added"]}]))
                        .unwrap()
            }
        }
        assert!(
            classify_replacement(&incompatible, &new, &[grant], false).is_err(),
            "{field}"
        );
    }
}

#[test]
fn every_migrated_package_preserves_the_frozen_service_surface_and_can_restore_it() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for relative in [
        "crates/harness-resources/src/legacy_agent.json",
        "crates/eval-transport/src/legacy.json",
        "crates/desktop-input/src/legacy.json",
        "crates/model-provider/src/legacy.json",
        "crates/mcp-connections/src/legacy.json",
        "crates/device-transport/src/legacy/manifest-v03.json",
        "crates/desktop-assistant-resources/src/legacy-v02.json",
        "plugins/agistack.cloud-sandbox/backend/src/legacy/manifest-v04.json",
        "plugins/agistack.tools-workspace/backend/src/legacy_tools.json",
        "plugins/agistack.dev-workspace/backend/src/legacy_v04.json",
        "plugins/agistack.bot/backend/src/legacy_v06.json",
        "plugins/agistack.bot-acp/backend/src/legacy_service_v03.json",
        "plugins/agistack.bot-agent-bridge/backend/src/legacy_service_v03.json",
        "plugins/agistack.ptc-wasm/backend/src/legacy_service_v03.json",
    ] {
        let old: PluginManifestV2 =
            serde_json::from_slice(&std::fs::read(root.join(relative)).unwrap()).unwrap();
        let path = root
            .join("plugins")
            .join(&old.id)
            .join("agistack-plugin.toml");
        let current: PluginManifestV2 =
            toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        current
            .validate()
            .unwrap_or_else(|e| panic!("{}: {e}", current.id));
        assert!(current.delivery.is_some());
        for (a, b, expected, rollback) in [
            (&old, &current, ReplacementMode::StreamToStandalone, false),
            (
                &current,
                &old,
                ReplacementMode::StandaloneToStreamRollback,
                true,
            ),
        ] {
            validate_data_transition(a, b).unwrap();
            assert!(parallel_checks::adapter_cutover(a, b));
            let grants: Vec<_> = b
                .permissions
                .required
                .iter()
                .filter(|p| !a.permissions.required.contains(p))
                .map(String::as_str)
                .collect();
            assert!(
                classify_replacement(a, b, &[], rollback).is_err(),
                "{}",
                old.id
            );
            assert_eq!(
                classify_replacement(a, b, &grants, rollback),
                Ok(expected),
                "{} {grants:?}",
                old.id
            );
        }
    }
}

#[test]
fn a_drained_adapter_can_name_an_existing_slot_but_not_retarget_it() {
    let mut old: PluginManifestV2 = serde_json::from_str(include_str!(
        "../../../../../device-transport/src/legacy/manifest-v03.json"
    ))
    .unwrap();
    let mut next: PluginManifestV2 = toml::from_str(include_str!(
        "../../../../../../plugins/agistack.cloud-edge/agistack-plugin.toml"
    ))
    .unwrap();
    let allowed = ["event:request:host.device_transport", "device:transport"];
    assert!(parallel_checks::stream_to_standalone_transition(
        &old, &next, &allowed
    ));
    let slot = next.ui.slots[0].clone();
    next.ui.slots[0].entry = Some("ui/other.mjs".into());
    assert!(!parallel_checks::stream_to_standalone_transition(
        &old, &next, &allowed
    ));
    next.ui.slots[0] = slot.clone();
    next.ui.slots[0].export_name = Some("OtherSelector".into());
    assert!(!parallel_checks::stream_to_standalone_transition(
        &old, &next, &allowed
    ));
    next.ui.slots[0] = slot;
    old.ui.slots[0].export_name = Some("AnotherExport".into());
    assert!(!parallel_checks::stream_to_standalone_transition(
        &old, &next, &allowed
    ));
    old.ui.slots[0].export_name = None;
    old.permissions
        .required
        .retain(|p| p != "ui:slot:composer.toolbar");
    assert!(!parallel_checks::stream_to_standalone_transition(
        &old, &next, &allowed
    ));
}

#[test]
fn each_catalog_module_can_take_a_compatible_patch_and_revert_with_its_peers_unchanged() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
    let catalog: Vec<PluginManifestV2> = std::fs::read_dir(root)
        .unwrap()
        .map(|dir| dir.unwrap().path().join("agistack-plugin.toml"))
        .filter(|path| path.is_file())
        .map(|path| toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap())
        .collect();
    assert!(!catalog.is_empty());
    for base in &catalog {
        assert!(base.runtime.parallel, "{}", base.id);
        let version = crate::SemVer::parse(&base.version).unwrap();
        let mut patch = base.clone();
        patch.version = format!("{}.{}.{}", version.major, version.minor, version.patch + 1);
        for (from, to, rollback) in [(base, &patch, false), (&patch, base, true)] {
            assert_eq!(
                classify_replacement(from, to, &[], rollback),
                Ok(ReplacementMode::Normal),
                "{} -> {}",
                from.id,
                to.version
            );
            validate_data_transition(from, to).unwrap();
            validate_consumers(from, to, &catalog).unwrap();
            check_dependencies(
                to,
                &catalog,
                &mut BTreeSet::new(),
                &mut BTreeSet::new(),
                &mut BTreeSet::new(),
            )
            .unwrap_or_else(|e| panic!("{}: {e}", to.id));
        }
    }
}
