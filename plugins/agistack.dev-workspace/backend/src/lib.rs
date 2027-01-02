//! Workspace UI and API policy run in the signed package.
#[cfg(all(target_arch = "wasm32", not(feature = "in-host")))]
mod guest;
#[cfg(feature = "in-host")]
mod legacy;
#[cfg(any(target_arch = "wasm32", feature = "in-host", test))]
mod plan;
#[cfg(any(target_arch = "wasm32", feature = "in-host", test))]
mod policy;
#[cfg(feature = "in-host")]
pub use agistack_workspace_mounts::*;
#[cfg(feature = "in-host")]
pub use legacy::{legacy_service_manifest, DevWorkspaceFactory, DevWorkspacePlugin};

#[cfg(feature = "in-host")]
pub fn build_manifest() -> agistack_plugin_sdk::native::PluginManifestV2 {
    agistack_plugin_sdk::decode_manifest(include_str!("legacy_v04.json"))
}
