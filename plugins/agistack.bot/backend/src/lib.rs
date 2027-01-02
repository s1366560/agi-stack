//! Package metadata is available without loading the native service dependencies.
pub fn manifest() -> agistack_plugin_sdk::PluginManifestV2 {
    agistack_plugin_sdk::plugin_manifest!()
}

#[cfg(any(test, feature = "in-host"))]
pub fn legacy_manifest() -> agistack_plugin_sdk::PluginManifestV2 {
    agistack_plugin_sdk::decode_manifest(include_str!("legacy_v06.json"))
}

#[cfg(feature = "in-host")]
mod plugin;
#[cfg(feature = "in-host")]
pub use plugin::*;

#[cfg(all(target_arch = "wasm32", not(feature = "in-host")))]
mod guest;

#[cfg(any(test, all(target_arch = "wasm32", not(feature = "in-host"))))]
mod policy;

#[test]
fn manifest_matches_package_directory() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    assert_eq!(
        dir.parent().unwrap().file_name().unwrap(),
        manifest().id.as_str()
    );
}

#[test]
fn a_standalone_guest_owns_the_worker_protocol_without_a_native_service() {
    let current = manifest();
    current.validate().unwrap();
    assert_eq!(current.schema_version, "3.0");
    assert!(current.runtime.parallel && !current.runtime.is_process());
    assert!(current
        .permissions
        .required
        .iter()
        .all(|g| !g.starts_with("event:request:host.service.")));
    for grant in [
        "event:request:host.journal_worker",
        "event:request:host.tool_access",
        "event:request:host.task",
        "storage:journal:self",
        "event:handle:bot.worker.tick.v1",
    ] {
        assert!(
            current.permissions.required.iter().any(|g| g == grant),
            "{grant}"
        );
    }
    let old = legacy_manifest();
    old.validate().unwrap();
    assert_eq!(old.schema_version, "2.1");
    assert!(old
        .permissions
        .required
        .iter()
        .any(|g| g == "event:request:host.service.bot"));
    assert_eq!(old.routes, current.routes);
    assert_eq!(old.permissions.declares, current.permissions.declares);
    assert_eq!(old.events.publishes, current.events.publishes);
}
