//! `agistack.opensky` plugin compiled to `wasm32-unknown-unknown` (`wasm_module`) or `in-host`.

pub fn manifest() -> agistack_plugin_sdk::PluginManifestV2 {
    agistack_plugin_sdk::plugin_manifest!()
}

pub mod policy;

#[cfg(feature = "in-host")]
pub use agistack_desktop_assistant_resources::{
    guard, manifest as legacy_manifest, OpenskyImageStore, OpenskyState, PLUGIN_ID,
};

#[cfg(feature = "in-host")]
mod legacy;
#[cfg(feature = "in-host")]
pub use legacy::{OpenskyFactory, OpenskyPlugin};

#[cfg(any(test, target_arch = "wasm32"))]
mod guest;
