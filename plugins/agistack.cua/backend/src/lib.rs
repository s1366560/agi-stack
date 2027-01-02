//! `agistack.cua` plugin compiled to `wasm32-unknown-unknown` (`wasm_module`) or `in-host`.

pub fn manifest() -> agistack_plugin_sdk::PluginManifestV2 {
    agistack_plugin_sdk::plugin_manifest!()
}

#[cfg(feature = "in-host")]
pub use agistack_desktop_input::{manifest as legacy_manifest, *};
#[cfg(any(test, all(target_arch = "wasm32", not(feature = "in-host"))))]
mod skill;

#[cfg(all(target_arch = "wasm32", not(feature = "in-host")))]
mod guest;
#[cfg(any(test, all(target_arch = "wasm32", not(feature = "in-host"))))]
mod policy;
