#[cfg(any(feature = "legacy", test))]
pub fn manifest() -> agistack_plugin_sdk::PluginManifestV2 {
    agistack_plugin_sdk::decode_manifest(include_str!("legacy.json"))
}
mod plugin;
pub use plugin::*;
