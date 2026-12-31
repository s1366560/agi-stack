//! Package metadata is available without loading the native service dependencies.
pub fn manifest() -> agistack_plugin_sdk::PluginManifestV2 {
    agistack_plugin_sdk::plugin_manifest!()
}

#[cfg(any(test, feature = "in-host"))]
pub fn legacy_tools_manifest() -> agistack_plugin_sdk::PluginManifestV2 {
    agistack_plugin_sdk::decode_manifest(include_str!("legacy_tools.json"))
}

#[cfg(feature = "in-host")]
mod plugin;
#[cfg(feature = "in-host")]
pub use plugin::*;

#[cfg(all(target_arch = "wasm32", not(feature = "in-host")))]
mod guest;

#[test]
fn manifest_matches_package_directory() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    assert_eq!(
        dir.parent().unwrap().file_name().unwrap(),
        manifest().id.as_str()
    );
}

#[cfg(any(feature = "in-host", target_arch = "wasm32", test))]
mod policy;

#[test]
fn unrestricted_process_access_requires_explicit_confirmation() {
    let settings = manifest().settings;
    let mode = &settings.ui_schema["sandbox_mode"];
    assert_eq!(mode["confirm_value"], "danger_full_access");
    assert_ne!(settings.defaults["sandbox_mode"], mode["confirm_value"]);
}

#[test]
fn the_workspace_form_localizes_every_field_and_hides_the_image_by_default() {
    let settings = manifest().settings;
    let fields = settings.schema.as_ref().unwrap()["properties"]
        .as_object()
        .unwrap();
    let ui = &settings.ui_schema;
    for (field, property) in fields {
        for labels in [&ui[field], &ui[field]["translations"]["zh-CN"]] {
            for key in ["label", "help"] {
                assert!(
                    labels[key]
                        .as_str()
                        .is_some_and(|text| !text.trim().is_empty()),
                    "{field} needs {key}"
                );
            }
            if let Some(options) = property["enum"].as_array() {
                for key in options {
                    assert!(labels["option_labels"][key.as_str().unwrap()].is_string());
                }
            }
        }
    }
    let gate = &ui["docker_image"]["visible_when"];
    assert_eq!(gate["field"], "backend");
    assert_eq!(gate["equals"], "docker");
    assert_ne!(gate["equals"], settings.defaults["backend"]);
}

#[test]
fn workspace_tools_declare_an_independent_guest_and_a_frozen_legacy_contract() {
    let package = manifest();
    package.validate().unwrap();
    assert_eq!(package.schema_version, "3.0");
    assert_eq!(
        package.delivery.unwrap().provides["capability:workspace-tools"],
        1
    );
    assert!(package
        .permissions
        .required
        .iter()
        .any(|cap| cap == "event:request:host.tool_runtime"));
    assert!(package
        .permissions
        .required
        .iter()
        .all(|grant| !grant.starts_with("event:request:host.service.")));
    let legacy = legacy_tools_manifest();
    legacy.validate().unwrap();
    assert_eq!(legacy.schema_version, "2.1");
    assert!(legacy
        .permissions
        .required
        .iter()
        .any(|cap| cap == "event:request:host.service.tools-workspace"));
}
