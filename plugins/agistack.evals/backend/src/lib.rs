//! Signed evaluation guest. The host continuation retains the principal,
//! secrets and transport. Only the requested capability reaches the guest.
pub fn manifest() -> agistack_plugin_sdk::PluginManifestV2 {
    agistack_plugin_sdk::plugin_manifest!()
}

#[cfg(all(target_arch = "wasm32", not(feature = "in-host")))]
mod guest {
    agistack_plugin_sdk::service_adapter!(EvalsGuest, EvalsGuestFactory, "evals");
    agistack_plugin_sdk::stream_service!(EvalsGuest, "evals");
}

#[cfg(feature = "in-host")]
mod native;
#[cfg(feature = "in-host")]
pub use native::EvalsFactory;
