//! Keep the ordered grant off the event bus. Only the digest and legacy
//! primary path travel through mutable middleware. A task-local scope lasts
//! exactly as long as the request future, including cancellation and errors.
use super::{Arc, EventEnvelope, SessionWorkspaceBinding};
use agistack_runtime::{RuntimeError, RuntimeResult};
use std::future::Future;
use std::path::PathBuf;

/// Host-attested workspace context scoped strictly to the active turn or tool
/// invocation. Never populated from guest payloads.
#[derive(Clone)]
pub struct TurnWorkspaceContext {
    pub session_id: String,
    pub workspace_root: Option<PathBuf>,
    pub workspace_snapshot: Option<String>,
    pub binding: Option<Arc<SessionWorkspaceBinding>>,
    pub origin_topic: String,
}

tokio::task_local! {
    static WORKSPACE: Option<TurnWorkspaceContext>;
}

pub fn current_turn_workspace() -> Option<TurnWorkspaceContext> {
    WORKSPACE.try_with(Clone::clone).ok().flatten()
}

pub async fn with_turn_context<T>(
    ctx: TurnWorkspaceContext,
    request: impl Future<Output = T>,
) -> T {
    WORKSPACE.scope(Some(ctx), request).await
}

pub(crate) async fn with_binding<T>(
    session_id: &str,
    binding: Option<&Arc<SessionWorkspaceBinding>>,
    workspace_root: Option<&str>,
    workspace_snapshot: Option<&str>,
    origin_topic: &str,
    request: impl Future<Output = T>,
) -> T {
    let ctx = TurnWorkspaceContext {
        session_id: session_id.into(),
        workspace_root: workspace_root.map(PathBuf::from),
        workspace_snapshot: workspace_snapshot.map(ToOwned::to_owned),
        binding: binding.cloned(),
        origin_topic: origin_topic.into(),
    };
    WORKSPACE.scope(Some(ctx), request).await
}

pub fn resolve_call_roots(
    env: &EventEnvelope,
    available: Vec<PathBuf>,
    is_cloud: bool,
) -> RuntimeResult<Vec<PathBuf>> {
    let grant = WORKSPACE.try_with(Clone::clone).ok().flatten();
    agistack_workspace_policy::resolve_scoped_call_roots(
        env,
        available,
        is_cloud,
        grant.as_ref().and_then(|g| {
            g.binding
                .as_ref()
                .map(|b| (g.session_id.as_str(), b.as_ref()))
        }),
    )
}

/// Tokio blocking workers do not inherit task locals. Capture only this
/// invocation's immutable grant, never a process-wide fallback.
pub(super) async fn blocking<T: Send + 'static>(
    inspect: impl FnOnce() -> RuntimeResult<T> + Send + 'static,
) -> RuntimeResult<T> {
    let grant = WORKSPACE.try_with(Clone::clone).ok().flatten();
    tokio::task::spawn_blocking(move || WORKSPACE.sync_scope(grant, inspect))
        .await
        .map_err(|err| RuntimeError::Other(err.to_string()))?
}

pub async fn resolve_tool_roots(
    env: EventEnvelope,
    available: Vec<PathBuf>,
    is_cloud: bool,
) -> RuntimeResult<(EventEnvelope, Vec<PathBuf>)> {
    blocking(move || {
        let roots = resolve_call_roots(&env, available, is_cloud)?;
        Ok((env, roots))
    })
    .await
}

/// Query static prompt sections from all active plugins intercepting `prompt.assemble`.
pub async fn collect_event_bus_prompt_sections(
    bus: &super::HostEventBus,
    session_id: &str,
    principal: &super::PrincipalContext,
    phase: &str,
    turn: u32,
    step: u32,
) -> Vec<String> {
    collect_scoped_prompt_sections(bus, session_id, principal, phase, turn, step, (None, None))
        .await
}

pub async fn collect_scoped_prompt_sections(
    bus: &super::HostEventBus,
    session_id: &str,
    principal: &super::PrincipalContext,
    phase: &str,
    turn: u32,
    step: u32,
    (root, digest): (Option<&str>, Option<&str>),
) -> Vec<String> {
    collect_bound_prompt_sections(
        bus,
        session_id,
        principal,
        phase,
        turn,
        step,
        (root, digest, None),
    )
    .await
}

pub(crate) async fn collect_bound_prompt_sections(
    bus: &super::HostEventBus,
    session_id: &str,
    principal: &super::PrincipalContext,
    phase: &str,
    turn: u32,
    step: u32,
    (root, digest, binding): (
        Option<&str>,
        Option<&str>,
        Option<&Arc<SessionWorkspaceBinding>>,
    ),
) -> Vec<String> {
    let mut payload = serde_json::json!({
        "session_id": session_id,
        "phase": phase,
        "turn": turn,
        "step": step,
        "sections": [],
    });
    if let Some(path) = root {
        payload["workspace_root"] = serde_json::json!(path);
    }
    if let Some(digest) = digest {
        payload["workspace_snapshot"] = serde_json::json!(digest);
    }
    let scope = agistack_runtime::ScopePath::for_session(&principal.tenant_id, session_id);
    let sections = bus.run_intercept_resilient_in(
        &scope,
        EventEnvelope::new(
            super::TOPIC_PROMPT_ASSEMBLE,
            agistack_agent_runtime_contracts::AGENT_RUNTIME_PLUGIN_ID,
            principal,
            payload,
        ),
        Arc::new(|env| Box::pin(async move { Ok(env.payload) })),
    );
    let res = with_binding(
        session_id,
        binding,
        root,
        digest,
        super::TOPIC_PROMPT_ASSEMBLE,
        sections,
    )
    .await
    .unwrap_or_else(|_| serde_json::json!({ "sections": [] }));
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    if let Some(arr) = res.get("sections").and_then(serde_json::Value::as_array) {
        for s in arr
            .iter()
            .filter_map(|v| v.as_str().map(str::trim))
            .filter(|s| !s.is_empty())
        {
            if seen.insert(s.to_string()) {
                out.push(s.to_string());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use agistack_core::agent::session::SessionWorkspaceFolder;
    use agistack_runtime::PrincipalContext;
    use serde_json::json;

    #[tokio::test]
    async fn workspace_grants_remain_local_to_each_request_and_expire_after_dispatch() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let run = |id: &'static str, path: PathBuf| async move {
            let binding = Arc::new(SessionWorkspaceBinding {
                workspace_id: id.to_owned(),
                revision: 2,
                folders: vec![SessionWorkspaceFolder {
                    source_root: path.display().to_string(),
                    path: path.display().to_string(),
                    branch: None,
                    head: None,
                }],
            });
            let live = vec![path];
            let digest = agistack_workspace_policy::workspace_snapshot_digest(&live).unwrap();
            let env = EventEnvelope::new(
                "tools.invoke.read",
                "agistack.agent-runtime",
                &PrincipalContext {
                    user_id: format!("session:{id}"),
                    auth_method: "session_tool".into(),
                    ..PrincipalContext::anonymous("default")
                },
                json!({"session_id": id, "workspace_root": live[0], "workspace_snapshot": format!("bound:{digest}")}),
            );
            let root_str = live[0].display().to_string();
            let snap_str = format!("bound:{digest}");
            with_binding(
                id,
                Some(&binding),
                Some(&root_str),
                Some(&snap_str),
                "tools.invoke.read",
                async {
                    tokio::task::yield_now().await;
                    let (_, roots) = resolve_tool_roots(env.clone(), live.clone(), false)
                        .await
                        .unwrap();
                    assert_eq!(roots, live);
                    with_binding("unbound", None, None, None, "tools.invoke.read", async {
                        assert!(resolve_call_roots(&env, live.clone(), false).is_err());
                    })
                    .await;
                    assert_eq!(resolve_call_roots(&env, live.clone(), false).unwrap(), live);
                },
            )
            .await;
            assert!(resolve_call_roots(&env, live, false).is_err());
        };
        tokio::join!(
            run("one", first.path().canonicalize().unwrap()),
            run("two", second.path().canonicalize().unwrap()),
        );
    }
}
