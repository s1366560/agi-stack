//! Host resources for permission-gated desktop automation.
pub use agistack_opensky_contracts::driver_policy as policy;
mod agent_turn;
mod browser;
mod commands;
pub mod guard;
mod hud;
mod learning;
#[cfg(any(feature = "legacy", test))]
mod legacy_voice;
mod permission_wait;
mod plugin;
mod policies;
mod recordings;
mod routes;
mod sharing;
mod voice;
mod voice_loop;
mod workflows;

#[cfg(any(feature = "legacy", test))]
pub use plugin::{OpenskyFactory, OpenskyPlugin};
pub use plugin::{OpenskyImageStore, OpenskyState, PLUGIN_ID};
#[cfg(any(feature = "legacy", test))]
pub fn manifest() -> agistack_plugin_sdk::PluginManifestV2 {
    serde_json::from_str(include_str!("legacy-v02.json"))
        .expect("frozen desktop assistant v2 contract")
}
mod stream;

pub fn register(
    kernel: &agistack_runtime::HostKernel,
    images: Option<OpenskyImageStore>,
) -> agistack_runtime::RuntimeResult<()> {
    use agistack_opensky_contracts::resource::{operation, CAPABILITY, TOPIC};
    kernel.register_resource_port(
        PLUGIN_ID,
        TOPIC,
        CAPABILITY,
        &[
            "desktop:surface",
            "desktop:consent",
            "desktop:input",
            "desktop:inspect",
            "desktop:audio",
            "desktop:browser_isolated",
            "storage:kv:self",
            "storage:journal:self",
        ],
        move |host| {
            let images = images.clone();
            async move {
                if host.runtime_profile() != "desktop" {
                    return Err(agistack_runtime::RuntimeError::Other(
                        "desktop profile required".into(),
                    ));
                }
                host.resource_operations(|private| plugin::attach(private, images), operation)
            }
        },
    )
}
