//! Only an exact direct child is controllable. A label, generic board status
//! or a persisted lineage entry does not prove an execution is still live.
use super::*;
use crate::runtime::subagent_storage::ParentSpawnContext;
use agistack_contracts::automation::{TeamAction, TeamActionReceipt, TeamActionRequest};
use agistack_contracts::recovery::OperationStatus as Status;
use agistack_core::agent::session::{SessionEventPayload, SessionWorkspaceBinding, TeamTaskStatus};
use agistack_core::agent::team_task_board::TeamTaskBoard;

fn stale() -> CoreError {
    CoreError::Plan("team execution unavailable or changed".into())
}

fn binding(board: &TeamTaskBoard, req: &TeamActionRequest) -> CoreResult<()> {
    let task = board.task(&req.task_id).ok_or_else(stale)?;
    if task.revision != req.revision
        || task.owner_id.as_deref() != Some(&req.owner_id)
        || !(matches!(task.status, TeamTaskStatus::InProgress) || board.is_ready(&task.id))
        || board.visible().any(|other| {
            other.id != task.id
                && other.owner_id == task.owner_id
                && matches!(
                    other.status,
                    TeamTaskStatus::Pending | TeamTaskStatus::InProgress
                )
        })
    {
        return Err(stale());
    }
    Ok(())
}

/// The original execution profile never travels through the UI or team guest.
/// Replaying an external backend or a fork with changed history is unsupported.
pub(super) struct Attempt {
    original: Option<SubagentSpawnRequest>,
    workspace: Option<String>,
    binding: Option<SessionWorkspaceBinding>,
    successor: Option<String>,
}

impl Attempt {
    pub(super) fn from_spawn(req: &SubagentSpawnRequest, ctx: &ParentSpawnContext) -> Self {
        let original = (req.mode == SubagentMode::Spawn).then(|| {
            let mut retry = req.clone();
            retry.wait = false;
            retry.parent_cancel = None;
            retry.preset_id = Some(ctx.resolved_preset.clone());
            retry
        });
        Self {
            original,
            workspace: ctx.inherited_workspace.clone(),
            binding: ctx.workspace_binding.clone(),
            successor: None,
        }
    }
}

impl ManagedTree {
    pub(super) fn matches_child(&self, tree_gen: u64, path: &str, child_session_id: &str) -> bool {
        self.tree_gen == tree_gen
            && self
                .tree
                .resolve(path)
                .is_some_and(|rec| rec.child_session_id == child_session_id)
    }
}

impl ManagedTree {
    // Called inside the coordinator lock, immediately before child allocation.
    pub(super) fn check_retry(
        &self,
        req: &TeamActionRequest,
        ctx: &ParentSpawnContext,
    ) -> CoreResult<()> {
        let previous = req.expected_attempt.as_deref().ok_or_else(stale)?;
        let prior = self.attempts.get(previous).ok_or_else(stale)?;
        let child = self.tree.lookup_by_session_id(previous).ok_or_else(stale)?;
        if prior.successor.is_some()
            || child.status != SubagentStatus::Failed
            || child.parent_session_id != req.session_id
            || child.preset_id.as_deref() != Some(&ctx.resolved_preset)
            || prior.workspace != ctx.inherited_workspace
            || prior.binding != ctx.workspace_binding
        {
            return Err(stale());
        }
        Ok(())
    }

    pub(super) fn record_attempt(
        &mut self,
        id: &str,
        retry: Option<&TeamActionRequest>,
        attempt: Attempt,
    ) {
        if let Some(previous) = retry
            .and_then(|r| r.expected_attempt.as_ref())
            .and_then(|id| self.attempts.get_mut(id))
        {
            previous.successor = Some(id.to_owned());
        }
        self.attempts.insert(id.to_owned(), attempt);
    }

    pub(super) fn forget_attempt(&mut self, id: &str) {
        self.attempts.remove(id);
        for attempt in self
            .attempts
            .values_mut()
            .filter(|a| a.successor.as_deref() == Some(id))
        {
            attempt.successor = None;
        }
    }

    pub(in crate::runtime) fn confirm_cancellation(
        &self,
        command: &TeamActionRequest,
    ) -> CoreResult<()> {
        let (current, _) = self.attempt(command)?;
        if !current.can_cancel
            || Some(&current.attempt_id) != command.expected_attempt.as_ref()
            || Some(current.descendants) != command.expected_descendants
        {
            return Err(stale());
        }
        Ok(())
    }

    fn attempt(
        &self,
        req: &TeamActionRequest,
    ) -> CoreResult<(TeamActionReceipt, Option<SubagentSpawnRequest>)> {
        let mut id = &req.owner_id;
        while let Some(next) = self.attempts.get(id).and_then(|a| a.successor.as_ref()) {
            id = next;
        }
        let child = self.tree.lookup_by_session_id(id).ok_or_else(stale)?;
        if child.parent_session_id != req.session_id || child.mode == SubagentMode::External {
            return Err(stale());
        }
        let descendants = self
            .tree
            .summaries()
            .iter()
            .filter(|r| {
                r.status == SubagentStatus::Active
                    && SubagentTree::is_ancestor_of(&child.path, &r.path)
            })
            .count() as u32;
        let status = match child.status {
            SubagentStatus::Active if child.cancellation.is_cancelled() => Status::Cancelling,
            SubagentStatus::Active => Status::Running,
            SubagentStatus::AwaitingHuman => Status::AwaitingUser,
            SubagentStatus::Failed if child.stop_reason.as_deref() == Some("aborted") => {
                Status::Cancelled
            }
            SubagentStatus::Failed => Status::Failed,
            SubagentStatus::Settled => Status::Completed,
            SubagentStatus::Idle => Status::Unknown,
        };
        let retry = self
            .attempts
            .get(id)
            .and_then(|attempt| attempt.original.clone())
            .filter(|_| {
                status == Status::Failed
                    && descendants == 0
                    && child.stop_reason.as_deref() == Some("error")
            });
        Ok((
            TeamActionReceipt {
                session_id: req.session_id.clone(),
                owner_id: req.owner_id.clone(),
                task_id: req.task_id.clone(),
                revision: req.revision,
                attempt_id: id.clone(),
                status,
                can_cancel: status == Status::Running,
                can_retry: retry.is_some(),
                descendants,
            },
            retry,
        ))
    }
}

impl HarnessRuntime {
    fn current_attempt(
        &self,
        tenant: &str,
        req: &TeamActionRequest,
    ) -> CoreResult<(TeamActionReceipt, Option<SubagentSpawnRequest>)> {
        let guard = self.subagents.state.lock().map_err(|_| stale())?;
        let root = guard.root_for_tenant(&req.session_id, Some(tenant));
        guard
            .trees
            .get(root)
            .filter(|m| m.tenant_id == tenant)
            .ok_or_else(stale)?
            .attempt(req)
    }

    pub async fn control_team_task(
        self: &Arc<Self>,
        tenant: &str,
        req: &TeamActionRequest,
        authorized: impl Fn() -> bool + Send,
    ) -> CoreResult<TeamActionReceipt> {
        let sid = &req.session_id;
        let original = self.verify_session_tenant(sid, tenant).await?;
        let log = self.load_session(sid).await?;
        binding(&TeamTaskBoard::from_authorized_session(&log)?, req)?;
        let (mut receipt, retry) = self.current_attempt(tenant, req)?;
        let target = &receipt.attempt_id;
        if retry.is_some() {
            // Unknown or side-effecting attempts must be reviewed manually.
            let child = self.verify_session_tenant(target, tenant).await?;
            let history = self.load_session(target).await?;
            receipt.can_retry = child.parent_session_id.as_ref() == Some(sid)
                && child.inherited_event_count == 0
                && !history.iter_events().any(|e| {
                    matches!(
                        e.payload,
                        SessionEventPayload::ToolCall { .. }
                            | SessionEventPayload::ToolResult { .. }
                            | SessionEventPayload::SubagentCatalogAdded { .. }
                    )
                });
        }
        if !authorized()
            || self.verify_session_tenant(sid, tenant).await?.created_at_ms
                != original.created_at_ms
        {
            return Err(stale());
        }
        match req.action {
            TeamAction::Inspect => return Ok(receipt),
            _ if req.expected_attempt.as_ref() != Some(target) => return Err(stale()),
            TeamAction::Cancel if receipt.can_cancel => {
                let cancelled = self
                    .subagents
                    .cancel_subagent_for_tenant(self, sid, target, Some(tenant), Some(req))
                    .await?;
                if !cancelled.contains(target) {
                    return Err(stale());
                }
            }
            TeamAction::Retry if receipt.can_retry => {
                let previous = retry.ok_or_else(stale)?;
                self.subagents
                    .spawn_until(self, previous, Some(tenant), None, Some(req))
                    .await?;
            }
            _ => return Err(stale()),
        }
        let (mut current, _) = self.current_attempt(tenant, req)?;
        current.can_retry = false;
        Ok(current)
    }
}

pub(super) fn validate_binding(
    ctx: &ParentSpawnContext,
    req: &TeamActionRequest,
) -> CoreResult<()> {
    binding(
        &TeamTaskBoard::from_authorized_session(&ctx.parent_log)?,
        req,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use agistack_core::agent::session::TeamTaskSnapshot;

    #[test]
    fn only_the_confirmed_attempt_can_be_cancelled_or_retried() {
        let mut managed = ManagedTree {
            attempts: BTreeMap::new(),
            tree_gen: 1,
            mutation_gen: 0,
            tenant_id: "tenant".into(),
            tree: SubagentTree::new("root"),
        };
        let spec = |name: &str| SubagentActivationSpec {
            name: name.into(),
            label: name.into(),
            mode: SubagentMode::Spawn,
            parent_path: None,
            preset_id: None,
            boundary_seq: None,
            external_backend: None,
            capabilities: Default::default(),
        };
        let attempt = || Attempt {
            original: Some(SubagentSpawnRequest {
                mode: SubagentMode::Spawn,
                ..SubagentSpawnRequest::simple("root", "original task", None, 1)
            }),
            workspace: None,
            binding: None,
            successor: None,
        };
        let mut req = TeamActionRequest {
            session_id: "root".into(),
            task_id: "a".into(),
            owner_id: "child".into(),
            revision: 1,
            action: TeamAction::Cancel,
            expected_attempt: Some("child".into()),
            expected_descendants: Some(0),
        };
        let (path, _, _) = managed
            .tree
            .activate_managed("root", "child", spec("alpha"), 0, None)
            .unwrap();
        managed.record_attempt("child", None, attempt());
        assert!(managed.confirm_cancellation(&req).is_ok());
        req.expected_descendants = Some(1);
        assert!(managed.confirm_cancellation(&req).is_err());
        req.expected_descendants = Some(0);
        managed
            .tree
            .settle_detached(&path, "", "error", true)
            .unwrap();
        assert!(managed.confirm_cancellation(&req).is_err());
        let (failed, retry) = managed.attempt(&req).unwrap();
        assert!(failed.can_retry);
        assert_eq!(retry.unwrap().prompt, "original task");
        let (new_path, _, _) = managed
            .tree
            .activate_managed("root", "second", spec("beta"), 0, None)
            .unwrap();
        managed.record_attempt("second", Some(&req), attempt());
        assert!(managed.confirm_cancellation(&req).is_err());
        assert!(!managed.attempt(&req).unwrap().0.can_retry);
        req.expected_attempt = Some("second".into());
        assert!(managed.confirm_cancellation(&req).is_ok());
        managed.tree.cancel_subtree("lead", &new_path).unwrap();
        assert_eq!(managed.attempt(&req).unwrap().0.status, Status::Cancelling);
        managed
            .tree
            .settle_detached(&new_path, "", "aborted", true)
            .unwrap();
        let (cancelled, retry) = managed.attempt(&req).unwrap();
        assert_eq!(cancelled.status, Status::Cancelled);
        assert!(retry.is_none());
    }

    #[test]
    fn checks_real_prerequisites_exact_owner_and_revision() {
        let mut board = TeamTaskBoard::default();
        let task = TeamTaskSnapshot {
            id: "a".into(),
            revision: 1,
            owner_id: Some("child".into()),
            owner_name: None,
            status: TeamTaskStatus::Pending,
            subject: "task".into(),
            description: String::new(),
            blocked_by: vec!["dep".into()],
            write_scopes: vec![],
        };
        let mut dep = TeamTaskSnapshot {
            id: "dep".into(),
            owner_id: None,
            blocked_by: vec![],
            ..task.clone()
        };
        board.compare_and_set(None, dep.clone()).unwrap();
        board.compare_and_set(None, task).unwrap();
        let mut req = TeamActionRequest {
            session_id: "s".into(),
            task_id: "a".into(),
            owner_id: "child".into(),
            revision: 1,
            action: TeamAction::Inspect,
            expected_attempt: None,
            expected_descendants: None,
        };
        assert!(binding(&board, &req).is_err());
        for status in [TeamTaskStatus::InProgress, TeamTaskStatus::Completed] {
            dep.status = status;
            dep.revision += 1;
            board
                .compare_and_set(Some(dep.revision - 1), dep.clone())
                .unwrap();
        }
        assert!(binding(&board, &req).is_ok());
        req.revision = 2;
        assert!(binding(&board, &req).is_err());
        req.revision = 1;
        req.owner_id = "sibling".into();
        assert!(binding(&board, &req).is_err());
    }
}

#[cfg(test)]
#[path = "team_tests.rs"]
mod integration;
