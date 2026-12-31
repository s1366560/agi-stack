//! Frozen v2 service continuation, only compiled by the explicit legacy host feature.
mod config;
mod plugin;
mod routes;

pub use plugin::{CloudSandboxFactory, CloudSandboxPlugin};

pub fn legacy_service_manifest() -> agistack_plugin_sdk::PluginManifestV2 {
    serde_json::from_str(include_str!("manifest-v04.json")).expect("frozen v2 sandbox contract")
}
