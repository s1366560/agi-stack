//! Centralized registration of zero-privilege Host ports (`host.session.document`,
//! `host.ptc.eval`, `host.memory`, `host.graph`, `host.task`, `ScopedTimerPort`).
use std::sync::Arc;

use agistack_core::agent::ptc::PtcRuntimePort;
use agistack_core::ports::session_document::SessionDocumentStore;
use agistack_core::ports::{EmbeddingPort, GraphStore};
use agistack_memory_graph_contracts::storage::TenantMemoryResolver;
use agistack_plugins::PluginManager;
use agistack_runtime::{RuntimeResult, ScopedIdentityPort, ScopedJournalPort};

pub(crate) struct HostPortInputs {
    pub plugin_documents: Arc<dyn SessionDocumentStore>,
    pub ptc_runtime: Arc<dyn PtcRuntimePort>,
    pub memory_resolver: Arc<dyn TenantMemoryResolver>,
    pub graph: Arc<dyn GraphStore>,
    pub embedder: Option<Arc<dyn EmbeddingPort>>,
    pub journal: Arc<dyn ScopedJournalPort>,
    pub identity: Option<Arc<dyn ScopedIdentityPort>>,
    pub start_timer_dispatcher: bool,
}

pub(crate) fn register_all(
    plugin_manager: &Arc<PluginManager>,
    inputs: HostPortInputs,
) -> RuntimeResult<()> {
    let kernel = plugin_manager.kernel();
    crate::session_document::register(
        plugin_manager,
        inputs.plugin_documents,
        inputs.identity.clone(),
    )?;
    crate::ptc_port::register(kernel, inputs.ptc_runtime, inputs.identity.clone())?;
    crate::memory_graph_port::register(
        kernel,
        inputs.memory_resolver,
        inputs.graph,
        inputs.embedder,
        inputs.identity.clone(),
    )?;
    crate::timer_service::register(
        kernel,
        inputs.journal,
        inputs.identity.clone(),
        inputs.start_timer_dispatcher,
    );
    crate::task_port::register(kernel, inputs.identity)?;
    Ok(())
}
