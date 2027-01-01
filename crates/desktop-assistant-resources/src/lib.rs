//! Host resources for permission-gated desktop automation.
pub use agistack_opensky_contracts::driver_policy as policy;
mod agent_turn;
mod browser;
mod commands;
pub mod guard;
mod hud;
mod learning;
mod permission_wait;
mod plugin;
mod policies;
mod recordings;
mod routes;
mod sharing;
mod voice;
mod voice_loop;
mod workflows;

#[cfg(feature = "legacy")]
pub use plugin::attach_legacy;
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
    kernel.register_policy_resource_port(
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
                let input = host
                    .resource_policy(
                        &agistack_runtime::PrincipalContext::system(),
                        "opensky.presentation",
                        serde_json::Value::Null,
                    )
                    .await?;
                let presentation = policies::Presentation::parse(input)?;
                host.resource_operations(
                    |private| plugin::attach(private, images, presentation),
                    operation,
                )
            }
        },
    )
}
