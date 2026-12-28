//! Workflow run listing, cancellation, and tracked background run execution
//! isolated from `plugin.rs` to stay well under the 800 LoC file cap.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use super::*;
use crate::WorkflowRunResult;

#[derive(Clone, Default)]
pub(crate) struct ActiveRunTracker {
    handles: Arc<Mutex<BTreeMap<String, tokio::task::AbortHandle>>>,
}

impl ActiveRunTracker {
    pub(crate) fn register(&self, run_id: String, handle: tokio::task::AbortHandle) {
        if let Ok(mut guard) = self.handles.lock() {
            guard.retain(|_, h| !h.is_finished());
            guard.insert(run_id, handle);
        }
    }

    pub(super) async fn start(
        &self,
        execute: impl std::future::Future<Output = PluginHttpResponse> + Send + 'static,
        started: tokio::sync::oneshot::Receiver<WorkflowRunResult>,
    ) -> PluginHttpResponse {
        let mut task = tokio::spawn(execute);
        tokio::select! {
            biased;
            settled = &mut task => settled.unwrap_or_else(|_| PluginHttpResponse::error(409,"run interrupted")),
            Ok(first) = started => {
                self.register(first.run_id.clone(),task.abort_handle());
                PluginHttpResponse::ok_json(&first)
            }
        }
    }

    pub(crate) fn abort(&self, run_id: &str) -> bool {
        if let Ok(mut guard) = self.handles.lock() {
            if let Some(handle) = guard.remove(run_id) {
                handle.abort();
                return true;
            }
        }
        false
    }

    pub(crate) fn abort_all(&self) {
        if let Ok(mut guard) = self.handles.lock() {
            for (_, handle) in std::mem::take(&mut *guard) {
                handle.abort();
            }
        }
    }
}

pub(super) fn register_run_routes(
    host: &ScopedHostApi,
    plugin: &WorkflowsPlugin,
    tracker: ActiveRunTracker,
) -> RuntimeResult<()> {
    let cleanup = tracker.clone();
    host.on_dispose_sync(move || cleanup.abort_all());
    for (method, path, permission) in [
        ("GET", "/runs", "agistack.workflows:read"),
        ("POST", "/runs/{id}/cancel", "agistack.workflows:write"),
    ] {
        let svc = plugin.service.clone();
        let access = plugin.access.clone();
        let documents = plugin.documents.clone();
        let tracker = tracker.clone();
        let api = host.clone();
        let shared = host
            .journal(permission)
            .is_ok_and(|j| j.shared_scheduling());
        host.routes_register_with_journal(method, path, move |req, journal| {
            let svc = svc.clone();
            let access = access.clone();
            let documents = documents.clone();
            let tracker = tracker.clone();
            let h = api.clone();
            async move {
                let id = req.param("id");
                let limit = req
                    .query_param("limit")
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(50usize)
                    .clamp(1, 200);
                let unavailable = || PluginHttpResponse::error(404, "workflow run unavailable");
                let single = req
                    .query_param("session_id")
                    .map(str::to_string)
                    .or_else(|| {
                        id.filter(|_| !shared)
                            .and_then(|id| svc.read_run(id, None).ok().map(|r| r.session_id))
                    });
                // Keep old local clients working. Only discovery is paginated.
                // Cancellation always reads the exact persisted ID.
                let sessions = match single {
                    Some(sid) => vec![sid],
                    None if id.is_some() => return unavailable(),
                    None if shared => return PluginHttpResponse::error(400, "session_id required"),
                    None => {
                        let mut seen = std::collections::BTreeSet::new();
                        svc.list_runs(200)
                            .into_iter()
                            .map(|r| r.session_id)
                            .filter(|sid| seen.insert(sid.clone()))
                            .collect()
                    }
                };
                let mut visible = Vec::new();
                let mut journal = Some(journal);
                for sid in sessions {
                    let roots = match access
                        .session_roots(&h, svc.workspace_roots(), &req.principal, &sid, false)
                        .await
                    {
                        Ok(roots) => roots,
                        Err(_) if id.is_none() && req.query_param("session_id").is_none() => {
                            continue
                        }
                        Err(response) => return response,
                    };
                    let session = match &documents {
                        Some(docs) => match docs.clone().bind(&h, &req.principal, &sid).await {
                            Ok(bound) => Some(bound),
                            Err(response) => return response,
                        },
                        None => None,
                    };
                    let exec = EventBusWorkflowExecutor {
                        intervention: None,
                        session_identity: None,
                        session,
                        host: h.clone(),
                        principal: req.principal.clone(),
                    };
                    let service = if shared {
                        let Some(journal) = journal.take() else {
                            return unavailable();
                        };
                        match exec
                            .scoped_service(svc.clone(), journal, true, &sid, id, None)
                            .await
                        {
                            Ok(scoped) => scoped,
                            Err(resp) => return resp,
                        }
                    } else {
                        svc.clone()
                    };
                    if let Some(id) = id {
                        let Ok(current) = service.inspect(&sid, &roots, exec.identity(), id) else {
                            return unavailable();
                        };
                        if exec.verify_session(&sid).await.is_err() {
                            return unavailable();
                        }
                        return match service.stop_verified(&current).await {
                            Ok(stopped) => {
                                tracker.abort(id);
                                PluginHttpResponse::ok_json(&stopped)
                            }
                            Err(CoreError::Storage(_)) => {
                                PluginHttpResponse::error(503, "workflow storage unavailable")
                            }
                            Err(_) => PluginHttpResponse::error(409, "workflow run changed"),
                        };
                    }
                    let Ok(mut rows) = service
                        .visible_runs(&sid, &roots, exec.identity(), limit - visible.len())
                        .await
                    else {
                        return PluginHttpResponse::error(503, "workflow storage unavailable");
                    };
                    if exec.verify_session(&sid).await.is_err() {
                        return unavailable();
                    }
                    visible.append(&mut rows);
                    if visible.len() >= limit {
                        break;
                    }
                }
                PluginHttpResponse::ok_json(&visible).with_header("Cache-Control", "no-store")
            }
        })?;
    }
    Ok(())
}
