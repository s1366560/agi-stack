//! Bridge response ingestion extracted from worker.rs to keep modules compact.
use super::*;

impl Account {
    pub(super) fn apply_bridge(&mut self, j: &mut Job, reply: &Value) {
        if self.acp_not_started(j, reply) {
            return;
        }
        if let Some(baseline) = reply.get("baseline") {
            j.baseline = Some(baseline.clone());
        }
        let text = reply["text"].as_str().unwrap_or_default();
        let approval = reply["approval_id"].as_str();
        let status = reply["status"].as_str();
        j.observe_steer(reply);
        let changes = reply["changes"].as_array().is_some_and(|c| !c.is_empty());
        if status == Some("completed")
            && (reply["accepted"] == false || !changes && text.trim().is_empty())
        {
            self.fail_interrupted(j, "Missing delegated completion evidence.");
            return;
        }
        if !j.peer_accepted
            && !j.stopping()
            && reply["accepted"] != false
            && matches!(status, Some("running" | "waiting_approval" | "completed"))
        {
            j.peer_accepted = true;
            self.emit(j, BotKind::Accepted, "");
        }
        match status {
            Some("running" | "waiting_approval") if j.stopping() => {
                j.set(BotState::Cancelling, Phase::Bridge("poll".into()));
                j.due += 150;
            }
            Some("completed") if changes => {
                if let Err(reason) = self.propose_changes(j, reply) {
                    self.fail_interrupted(j, &reason);
                }
            }
            Some("completed") => self.finish(j, BotState::Completed, text),
            Some("cancelled") => self.finish(j, BotState::Cancelled, text),
            Some("failed") => {
                if j.task.target.starts_with("agent:") {
                    j.task.source_failure = BotSourceFailure::from_receipt(reply);
                }
                // A terminal error alone does not prove that the peer did no work.
                j.task.side_effects_possible = Some(reply["side_effects_possible"] != false);
                j.auto_retry_blocked |= reply["retryable"] == false;
                self.finish(j, BotState::Failed, text);
            }
            Some("waiting_approval") if approval.is_some_and(|id| !id.is_empty()) => {
                let repeated = j.awaiting_peer() && j.task.approval_id.as_deref() == approval;
                let details = reply.get("approval_kind").map(|value| BotApproval {
                    target: j.task.target.clone(),
                    kind: match value.as_str() {
                        Some("question") => BotApprovalKind::Question,
                        Some("peer") => BotApprovalKind::Peer,
                        _ => BotApprovalKind::Unknown,
                    },
                    ..Default::default()
                });
                if repeated && (j.task.approval_text != text || j.task.approval != details) {
                    self.fail_interrupted(j, "Agent changed an outstanding approval.");
                    return;
                }
                j.task.approval_id = approval.map(String::from);
                j.task.approval = details;
                j.task.approval_text = text.into();
                j.set(BotState::WaitingApproval, Phase::Bridge("poll".into()));
                j.due += 2000;
                if !repeated {
                    self.emit(j, BotKind::Approval, text);
                    self.wake_owner(j, text);
                }
            }
            Some("running") => {
                j.task.approval_id = None;
                j.task.approval_text.clear();
                let new_error = reply["progress_code"] == PROGRESS_PEER_TOOL_FAILED
                    && !text.trim().is_empty()
                    && text != j.task.progress;
                self.progress(j, text, false);
                if let Some(parent) = j.task.parent_task_id.as_deref().filter(|_| new_error) {
                    self.request_observe(parent, true);
                }
                let next = if j.prepare_steer() { "steer" } else { "poll" };
                j.set(BotState::Running, Phase::Bridge(next.into()));
                j.due += if next == "poll" && j.has_recent_heartbeat(now()) {
                    crate::event_inbox::ACTIVE_RECEIPT_POLL_MS
                } else {
                    500
                };
            }
            _ => self.fail_interrupted(
                j,
                if text.is_empty() {
                    "Delegated task did not return a result."
                } else {
                    text
                },
            ),
        }
    }
}
