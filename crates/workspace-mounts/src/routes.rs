//! The seven desktop workspace routes share the registry and mutation lock
//! used by file operations, deliverable review and terminal creation.
mod review;
pub(crate) mod selection;
mod snapshot;
pub(crate) use selection::selection_roots;

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use agistack_dev_workspace_contracts::{
    AddWorkspaceFolderRequest, SwitchWorkspaceRequest, UpdateWorkspaceFoldersRequest,
    WorkspaceReloadNotificationDto, TOPIC_WORKSPACE_RELOAD,
};
use agistack_plugin_sdk::native::{PluginHttpResponse, ScopedHostApi};

use crate::{WorkspaceFolderPort, WorkspaceRegistryState};
use agistack_dev_workspace_contracts::mounts::Operation;

fn registry_error(message: String) -> (u16, String) {
    let status = match message.as_str() {
        "workspace primary conflict" => 409,
        "workspace folder target changed" => 403,
        _ => 400,
    };
    (status, message)
}

/// Workspace state can redirect a terminal's roots, but has no access to
/// terminal creation, process handles, command execution or a network client.
#[derive(Clone)]
pub struct WorkspaceRoutes<P: WorkspaceFolderPort> {
    state: Arc<RwLock<WorkspaceRegistryState<P>>>,
    mutations: Arc<tokio::sync::RwLock<()>>,
    set_terminal_roots: Arc<dyn Fn(Vec<PathBuf>) + Send + Sync>,
}

impl<P: WorkspaceFolderPort> WorkspaceRoutes<P> {
    pub fn new(
        state: Arc<RwLock<WorkspaceRegistryState<P>>>,
        mutations: Arc<tokio::sync::RwLock<()>>,
        set_terminal_roots: impl Fn(Vec<PathBuf>) + Send + Sync + 'static,
    ) -> Self {
        Self {
            state,
            mutations,
            set_terminal_roots: Arc::new(set_terminal_roots),
        }
    }

    pub(crate) async fn change(
        &self,
        host: &ScopedHostApi,
        req: agistack_runtime::PluginHttpRequest,
        op: Operation,
    ) -> PluginHttpResponse {
        let s = &self.state;
        let plugin = self;
        let host_c = host.clone();
        match op {
            Operation::Inspect => {
                let dto = match s.read() {
                    Ok(g) => g.snapshot_dto(),
                    Err(_) => return PluginHttpResponse::error(500, "workspace lock poisoned"),
                };
                PluginHttpResponse::ok_json(&dto)
            }
            Operation::Switch { order } => {
                let body: SwitchWorkspaceRequest = match req.json_body() {
                    Ok(v) => v,
                    Err(e) => return PluginHttpResponse::error(400, e),
                };
                let folders = if let Some(input) = &body.folders {
                    match select(input, order) {
                        Ok(folders) => Some(folders),
                        Err(error) => return error,
                    }
                } else {
                    None
                };
                plugin
                    .update_workspace(&host_c, &req.principal, body.revision, |g| {
                        let canon = g.resolve_folder(&body.path)?;
                        let explicit_folders = folders
                            .as_deref()
                            .map(|folders| g.resolve_folders(folders))
                            .transpose()?;
                        g.switch_workspace(canon, explicit_folders);
                        Ok(true)
                    })
                    .await
            }
            Operation::Attach => {
                let body: AddWorkspaceFolderRequest = match req.json_body() {
                    Ok(v) => v,
                    Err(e) => return PluginHttpResponse::error(400, e),
                };
                let target_ws = body.workspace_root.as_deref();
                let make_primary = body.make_primary.unwrap_or(false);
                plugin
                    .update_workspace(&host_c, &req.principal, body.revision, |g| {
                        let canon = g.resolve_folder(&body.path)?;
                        g.add_folder(target_ws, canon, make_primary)
                            .map_err(registry_error)
                    })
                    .await
            }
            Operation::Detach => {
                let target_folder = req.query_param("path").unwrap_or("").trim();
                if target_folder.is_empty() {
                    return PluginHttpResponse::error(400, "missing path query param");
                }
                let target_ws = req.query_param("workspace_root");
                plugin
                    .update_workspace(
                        &host_c,
                        &req.principal,
                        req.query_param("revision").map(|s| s.parse().unwrap_or(0)),
                        |g| {
                            g.remove_folder(target_ws, target_folder)
                                .map_err(registry_error)
                        },
                    )
                    .await
            }
            Operation::Edit { order } => {
                let body: UpdateWorkspaceFoldersRequest = match req.json_body() {
                    Ok(v) => v,
                    Err(e) => return PluginHttpResponse::error(400, e),
                };
                let folders = match select(&body.folders, order) {
                    Ok(folders) => folders,
                    Err(error) => return error,
                };
                let target_ws = body.workspace_root.as_deref();
                plugin
                    .update_workspace(&host_c, &req.principal, body.revision, |g| {
                        let validated = g.resolve_folders(&folders)?;
                        g.edit_folders(target_ws, validated, body.name.as_deref())
                            .map_err(registry_error)
                    })
                    .await
            }
            Operation::Forget => {
                let target = req.query_param("path").unwrap_or("").trim();
                if target.is_empty() {
                    return PluginHttpResponse::error(400, "missing path query param");
                }
                plugin
                    .update_workspace(
                        &host_c,
                        &req.principal,
                        req.query_param("revision").map(|s| s.parse().unwrap_or(0)),
                        |g| {
                            g.remove_recent(target);
                            Ok(false)
                        },
                    )
                    .await
            }
            Operation::Reload => {
                // Build both the response and notification from one revision.
                // No registry read guard spans event dispatch.
                let state = match s.read() {
                    Ok(state) => state.clone(),
                    Err(_) => return PluginHttpResponse::error(500, "workspace lock poisoned"),
                };
                if let Err(resp) = validated_mounts::<P>(state.active_roots()) {
                    return resp;
                }
                let payload = state.event_payload();
                let delivered = host_c
                    .events_publish(&req.principal, TOPIC_WORKSPACE_RELOAD, payload)
                    .await
                    .unwrap_or(0);
                PluginHttpResponse::ok_json(&WorkspaceReloadNotificationDto {
                    root: state.current_key(),
                    roots: state.active_root_strings(),
                    notified: delivered,
                })
            }
            _ => PluginHttpResponse::error(400, "unsupported mount change"),
        }
    }
}
fn select(folders: &[String], order: Vec<usize>) -> Result<Vec<String>, PluginHttpResponse> {
    let unavailable = || PluginHttpResponse::error(400, "invalid folder order");
    if folders.is_empty() && order.is_empty() {
        return Ok(Vec::new());
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut unique: Vec<_> = folders
        .iter()
        .filter(|p| seen.insert(*p))
        .map(Some)
        .collect();
    // A package may reorder secondary mounts, never substitute a primary,
    // drop an explicit mount, or introduce an unrequested directory.
    if order.len() != unique.len() || order.first() != Some(&0) {
        return Err(unavailable());
    }
    order
        .into_iter()
        .map(|i| {
            unique
                .get_mut(i)
                .and_then(Option::take)
                .cloned()
                .ok_or_else(unavailable)
        })
        .collect()
}

pub fn checked_roots<P: WorkspaceFolderPort>(
    state: &RwLock<WorkspaceRegistryState<P>>,
) -> Result<Vec<PathBuf>, PluginHttpResponse> {
    let roots = state
        .read()
        .map_err(|_| PluginHttpResponse::error(500, "workspace lock poisoned"))?
        .active_roots();
    validated_mounts::<P>(roots)
}

fn validated_mounts<P: WorkspaceFolderPort>(
    roots: Vec<PathBuf>,
) -> Result<Vec<PathBuf>, PluginHttpResponse> {
    for root in &roots {
        P::mounted(root).map_err(|msg| PluginHttpResponse::error(403, msg))?;
    }
    Ok(roots)
}
