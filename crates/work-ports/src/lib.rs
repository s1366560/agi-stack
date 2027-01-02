//! Scoped resources for durable work queues and tool execution. No task,
//! conversation, inference or approval state is interpreted by the scheduler.
pub mod bot_ports;
mod deferred;
mod journal;
mod legacy;
mod tools;

use agistack_runtime::{HostKernel, PrincipalContext, RuntimeError, RuntimeResult, ScopedHostApi};
use serde_json::{json, Value};
use std::sync::Arc;

const PACKAGE: &str = "agistack.bot";
const USE: &str = "agistack.bot:use";
const STORE: &str = "storage:journal:self";
const WORKER: &str = "host.journal_worker";
const TICK: &str = "bot.worker.tick.v1";
const PROTECTED: &[&str] = &[STORE, "storage:kv:self", "event:request:bot.worker.tick.v1"];

fn denied() -> RuntimeError {
    RuntimeError::Other("work resource unavailable".into())
}
fn verify(host: &ScopedHostApi, p: &PrincipalContext) -> RuntimeResult<()> {
    host.verify_identity(p)?;
    host.require_capability(&p.tenant_id, STORE)?;
    // The guest must register the handler itself. Only the protected native
    // scheduler gets to request it for a due journal owner.
    host.require_capability(&p.tenant_id, "event:handle:bot.worker.tick.v1")?;
    host.check_principal_permission(p, USE)
}

pub fn register(kernel: &HostKernel) -> RuntimeResult<()> {
    let history = Arc::new(journal::History::default());
    kernel.register_resource_port(
        PACKAGE,
        WORKER,
        "host_port:journal_worker:v1",
        PROTECTED,
        move |host| {
            let history = history.clone();
            async move { journal::mount(host, history) }
        },
    )?;
    kernel.register_resource_port(
        PACKAGE,
        "host.tool_access",
        "host_port:tool_access:v1",
        &[STORE],
        |host| async move {
            let handler: agistack_runtime::host_api::ResourceHandler =
                Arc::new(move |p, v, origin| {
                    let host = host.clone();
                    Box::pin(async move {
                        verify(&host, &p)?;
                        let result =
                            if matches!(v["op"].as_str(), Some("worker_start" | "worker_poll")) {
                                deferred::request(host.clone(), &p, v, &origin).await?
                            } else {
                                tools::call(&host, &p, v).await?
                            };
                        verify(&host, &p)?;
                        Ok(result)
                    })
                });
            Ok(handler)
        },
    )
}
