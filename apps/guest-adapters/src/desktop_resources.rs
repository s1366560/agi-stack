//! Lazily acquire device state. Exporting host contracts must not touch
//! operator latches or launch a companion.
use super::{Arc, HostKernel, Resources, RuntimeResult};
use agistack_desktop_assistant_resources::OpenskyImageStore;
use agistack_desktop_input::{CuaFactory, CuaImageStore};

pub(super) fn input(
    kernel: &HostKernel,
    resources: &Resources,
    device: impl Fn() -> Arc<agistack_automation_control::Device> + Send + Sync + 'static,
) -> RuntimeResult<()> {
    let mut factory = CuaFactory::new(
        resources.data_dir.join("cua_permissions.json"),
        resources.ptc_runtime.clone(),
    )
    .with_hardware_arbiter(resources.desktop_arbiter.clone());
    if resources.runtime_profile == "desktop" {
        if let Some(attachments) = resources.harness.attachments().cloned() {
            let save: CuaImageStore = Arc::new(move |session, mime, bytes| {
                let filename = if mime == "image/jpeg" {
                    "screenshot.jpg"
                } else {
                    "screenshot.png"
                };
                attachments
                    .save_bytes(session, filename, mime, bytes)
                    .map(|meta| meta.id)
            });
            factory = factory.with_image_store(Some(save));
        }
    }
    factory.register(kernel, device)
}

pub(super) fn assistant(kernel: &HostKernel, resources: &Resources) -> RuntimeResult<()> {
    let store = if resources.runtime_profile == "desktop" {
        resources.harness.attachments().cloned().map(|attachments| {
            let save: OpenskyImageStore = Arc::new(move |session, mime, bytes, epoch| {
                let filename = agistack_harness::runtime::capture_filename(epoch, mime);
                attachments
                    .save_bytes(session, &filename, mime, bytes)
                    .map(|meta| meta.id)
            });
            save
        })
    } else {
        None
    };
    agistack_desktop_assistant_resources::register(kernel, store)
}
