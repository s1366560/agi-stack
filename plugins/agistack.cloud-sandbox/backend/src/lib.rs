//! Zero-privilege `agistack.cloud-sandbox` plugin.

pub const CLOUD_SANDBOX_PLUGIN_ID: &str = "agistack.cloud-sandbox";

pub fn manifest() -> agistack_plugin_sdk::PluginManifestV2 {
    agistack_plugin_sdk::plugin_manifest!()
}

#[cfg(feature = "in-host")]
mod legacy;
#[cfg(feature = "in-host")]
pub use legacy::{legacy_service_manifest, CloudSandboxFactory, CloudSandboxPlugin};

#[cfg(any(test, target_arch = "wasm32"))]
mod guest;

#[test]
fn v3_does_not_depend_on_the_native_service() {
    let m = manifest();
    assert_eq!(m.schema_version, "3.0");
    assert!(m.runtime.parallel);
    assert_eq!(m.routes.len(), 16);
    assert!(m
        .permissions
        .required
        .iter()
        .any(|g| g == "event:request:host.sandbox"));
    assert!(!m
        .permissions
        .required
        .iter()
        .any(|g| g.starts_with("event:request:host.service.")));
    #[cfg(feature = "in-host")]
    {
        let legacy = legacy_service_manifest();
        assert_eq!(legacy.schema_version, "2.1");
        assert_eq!(legacy.routes, m.routes);
    }
}

#[test]
fn manifest_matches_package_directory() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    assert_eq!(
        dir.parent().unwrap().file_name().unwrap(),
        manifest().id.as_str()
    );
}
