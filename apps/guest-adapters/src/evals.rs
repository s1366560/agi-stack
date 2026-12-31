//! The Cloud control origin and service token are never guest configuration.
use agistack_runtime::{HostKernel, RuntimeResult};

pub(super) fn register(kernel: &HostKernel, profile: &str, project: String) -> RuntimeResult<()> {
    let setting = |name: &str| {
        (profile == "cloud")
            .then(|| std::env::var(name).ok())
            .flatten()
    };
    agistack_eval_transport::register(
        kernel,
        project,
        setting("AGISTACK_EVALS_CONTROL_URL"),
        setting("AGISTACK_EVALS_CONTROL_TOKEN"),
    )
}
