mod files;

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use crate::terminals::TerminalPool;
use crate::DesktopPort;
use agistack_dev_workspace_contracts::mounts::Operation;
use agistack_dev_workspace_contracts::{CreateDirectoryRequest, CreateWorktreeRequest};
use agistack_plugin_sdk::native::{
    PluginHttpRequest, PluginHttpResponse, RuntimeError, RuntimeResult, ScopedHostApi,
};
use serde_json::json;

use crate::filesystem::{
    create_directory, list_directory, read_workspace_file_content_in_roots, workspace_folder_labels,
};
use crate::{checked_roots, WorkspaceRegistryState};

pub use agistack_dev_workspace_contracts::DEV_WORKSPACE_PLUGIN_ID;

#[derive(Clone)]
pub struct Mounts<P: DesktopPort> {
    initial: Arc<WorkspaceRegistryState<P>>,
    mutations: Arc<tokio::sync::RwLock<()>>,
    state: Arc<RwLock<WorkspaceRegistryState<P>>>,
    terminals: TerminalPool<P>,
}

impl<P: DesktopPort> Mounts<P> {
    pub fn new(workspace_root: PathBuf) -> Self {
        let registry = WorkspaceRegistryState::new(workspace_root, Vec::new(), Default::default());
        let mutations = Arc::new(tokio::sync::RwLock::new(()));
        let terminals = TerminalPool::new(registry.active_roots(), mutations.clone());
        Self {
            initial: Arc::new(registry.clone()),
            mutations,
            state: Arc::new(RwLock::new(registry)),
            terminals,
        }
    }

    fn registry(&self) -> crate::WorkspaceRoutes<P> {
        let terminals = self.terminals.clone();
        crate::WorkspaceRoutes::new(self.state.clone(), self.mutations.clone(), move |roots| {
            terminals.set_workspace_roots(roots)
        })
    }
    pub async fn mount(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        if !crate::workspace_sync::dynamic(host) {
            return Err(RuntimeError::PermissionDenied {
                plugin: DEV_WORKSPACE_PLUGIN_ID.into(),
                capability: format!("profile:{}:dev-workspace", host.runtime_profile()),
                reason: "agistack.dev-workspace is disabled outside desktop to protect host filesystem and PTY shells".into(),
            });
        }
        let cold_start = (!self.terminals.published()).then(|| self.initial.as_ref().clone());
        self.registry().restore(host, cold_start).await?;
        self.terminals.register(host)
    }
    pub async fn event(
        &self,
        host: &ScopedHostApi,
        env: agistack_runtime::EventEnvelope,
        op: Operation,
    ) -> RuntimeResult<serde_json::Value> {
        match (op, env.topic.as_str()) {
            (Operation::Snapshot, "workspace.snapshot") => {
                self.registry().snapshot(host, env).await
            }
            (Operation::Revert, "workspace.revert") | (Operation::Changes, "workspace.changes") => {
                self.registry().review(host, env).await
            }
            (Operation::CloseSession, "agent.session.deleted") => {
                self.terminals.deleted(env);
                Ok(serde_json::Value::Null)
            }
            _ => Err(RuntimeError::Other("invalid mount event".into())),
        }
    }
    pub async fn execute(
        &self,
        host: &ScopedHostApi,
        req: PluginHttpRequest,
        op: Operation,
    ) -> PluginHttpResponse {
        // Require the original verb and the effect's own permission even when
        // the guest routes a request to a different operation.
        let (method, permission) = match op {
            Operation::Inspect => ("GET", "agistack.dev-workspace:read"),
            Operation::Switch { .. } => ("POST", "agistack.dev-workspace:write"),
            Operation::Attach => ("POST", "agistack.dev-workspace:write"),
            Operation::Detach => ("DELETE", "agistack.dev-workspace:write"),
            Operation::Edit { .. } => ("PUT", "agistack.dev-workspace:write"),
            Operation::Forget => ("DELETE", "agistack.dev-workspace:write"),
            Operation::Reload => ("POST", "agistack.dev-workspace:write"),
            Operation::Search { .. } => ("GET", "agistack.dev-workspace:read"),
            Operation::Read => ("GET", "agistack.dev-workspace:read"),
            Operation::List { .. } => ("GET", "agistack.dev-workspace:read"),
            Operation::Mkdir => ("POST", "agistack.dev-workspace:write"),
            Operation::Worktrees { .. } => ("GET", "agistack.dev-workspace:read"),
            Operation::Checkout => ("POST", "agistack.dev-workspace:write"),
            Operation::Remove => ("DELETE", "agistack.dev-workspace:write"),
            Operation::Terminals => ("GET", "agistack.dev-workspace:read"),
            Operation::Spawn { .. } => ("POST", "agistack.dev-workspace:exec"),
            Operation::Close => ("DELETE", "agistack.dev-workspace:exec"),
            _ => return PluginHttpResponse::error(400, "invalid mount operation"),
        };
        if req.method != method
            || host
                .check_principal_permission(&req.principal, permission)
                .is_err()
        {
            return PluginHttpResponse::error(403, "operation not permitted");
        }
        match op {
            Operation::Terminals | Operation::Close => self
                .terminals
                .handle(host, req, None)
                .await
                .unwrap_or_else(|e| e),
            Operation::Spawn { cols, rows } => {
                if !(20..=400).contains(&cols) || !(5..=160).contains(&rows) {
                    return PluginHttpResponse::error(400, "invalid terminal dimensions");
                }
                self.terminals
                    .handle(host, req, Some((cols, rows)))
                    .await
                    .unwrap_or_else(|e| e)
            }
            Operation::Inspect
            | Operation::Switch { .. }
            | Operation::Attach
            | Operation::Detach
            | Operation::Edit { .. }
            | Operation::Forget
            | Operation::Reload => self.registry().change(host, req, op).await,
            _ => self.files(host, req, op).await,
        }
    }
}
async fn scoped_roots<P: DesktopPort>(
    state: &Arc<RwLock<WorkspaceRegistryState<P>>>,
    api: &ScopedHostApi,
    req: &agistack_plugin_sdk::native::PluginHttpRequest,
) -> Result<Vec<PathBuf>, PluginHttpResponse> {
    if let Some(sid) = req.query_param("session_id") {
        let roots = state
            .read()
            .map_err(|_| PluginHttpResponse::error(503, "workspace unavailable"))?
            .active_roots();
        return crate::workspace_sync::session_roots::<P>(api, roots, &req.principal, sid, false)
            .await;
    }
    if let Some(selection) = req.query_param("selection") {
        return crate::routes::selection_roots::<P>(state, &req.principal, selection).await;
    }
    checked_roots(state)
}
