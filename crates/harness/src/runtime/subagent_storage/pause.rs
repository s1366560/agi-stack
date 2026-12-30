//! Approval notices remain readable after a child is evicted or the host restarts.
use super::*;
use std::collections::BTreeMap;

const PREFIX: &str = "sub-pause-v1:";
const PRODUCER: &str = "runtime-subagent";

/// Old model-review notices cannot be resumed. Read them as stopped children
/// without mutating the journal or waking the parent.
pub(super) fn retired(reason: &str) -> bool {
    matches!(reason, "SUPERVISOR_UNAVAILABLE" | "LOOP_PAUSED")
}

pub(super) fn notice(
    runtime: &HarnessRuntime,
    parent: &str,
    tenant: &str,
    ev: &SubagentSettledEvent,
) -> Option<QueuedInput> {
    let mut summary = runtime
        .list_subagents_for_tenant(parent, Some(tenant))
        .into_iter()
        .find(|record| {
            record.child_session_id == ev.child_session_id
                && record.parent_session_id == parent
                && record.status == SubagentStatus::AwaitingHuman
        })?;
    summary.summary = None;
    Some(QueuedInput {
        message_id: format!("{PREFIX}{}", serde_json::to_string(&summary).ok()?),
        content: vec![ContentBlock::Text {
            text: ev.tool_result().to_string(),
        }],
        source: MessageSource::injected(PRODUCER),
    })
}

pub(super) fn parse(input: &QueuedInput, parent: &str) -> Option<SubagentRecordSummary> {
    if !matches!(&input.source, MessageSource::Injected { producer, .. } if producer == PRODUCER) {
        return None;
    }
    let mut record: SubagentRecordSummary =
        serde_json::from_str(input.message_id.strip_prefix(PREFIX)?).ok()?;
    if record.parent_session_id != parent || record.status != SubagentStatus::AwaitingHuman {
        return None;
    }
    let reason = record.stop_reason.as_deref()?;
    if retired(reason) {
        // Preserve the historical cancellation receipt so an explicit end
        // already stored under this child id remains idempotent.
        record.status = SubagentStatus::Failed;
        record.stop_reason = Some("aborted".into());
        record.summary = Some("Child task ended while awaiting review.".into());
    } else if !SubagentSettledEvent::is_pause(reason) {
        return None;
    }
    Some(record)
}

pub(super) fn receipt(record: SubagentRecordSummary) -> SubagentSettledEvent {
    SubagentSettledEvent {
        path: record.path,
        child_session_id: record.child_session_id,
        parent_path: record.parent_path,
        stop_reason: record
            .stop_reason
            .unwrap_or_else(|| "awaiting_human".into()),
        failed: record.status == SubagentStatus::Failed,
        summary: record.summary.unwrap_or_default(),
    }
}

impl HarnessRuntime {
    /// List live children plus durable pauses after eviction or process restart.
    pub async fn list_subagents_with_pauses(
        &self,
        parent: &str,
        tenant: Option<&str>,
    ) -> CoreResult<Vec<SubagentRecordSummary>> {
        let result = self.scoped_children(parent, tenant).await;
        // LIST hides a deleted or reclaimed parent. Confirm the ownership
        // change so an unrelated storage failure never looks like an empty list.
        if let (Err(_), Some(expected)) = (&result, tenant) {
            let owner = self.persistence.read_header(parent).await?;
            if owner
                .is_none_or(|h| normalize_tenant_id(&h.tenant_id) != normalize_tenant_id(expected))
            {
                return Ok(Vec::new());
            }
        }
        result
    }

    async fn scoped_children(
        &self,
        parent: &str,
        tenant: Option<&str>,
    ) -> CoreResult<Vec<SubagentRecordSummary>> {
        let mut live = self.list_subagents_for_tenant(parent, tenant);
        let log = self.parent_history(parent, tenant).await?;
        let mut stored = BTreeMap::new();
        for event in log.iter_events().skip(log.inherited_event_count() as usize) {
            if let SessionEventPayload::InboxSpliced { inserted, .. } = &event.payload {
                for input in inserted {
                    if let Some(summary) = parse(input, parent) {
                        stored.insert(summary.child_session_id.clone(), summary);
                    } else if let MessageSource::SubagentSettled {
                        sender_session_id,
                        stop_reason,
                        summary,
                    } = &input.source
                    {
                        if stop_reason == "aborted" {
                            if let Some(record) = stored.get_mut(sender_session_id) {
                                record.stop_reason = Some(stop_reason.clone());
                                record.summary = Some(summary.clone());
                                record.status = SubagentStatus::Failed;
                            }
                        } else {
                            stored.remove(sender_session_id);
                        }
                    }
                }
            }
        }
        for summary in stored.into_values() {
            if !live
                .iter()
                .any(|r| r.child_session_id == summary.child_session_id)
            {
                live.push(summary);
            }
        }
        Ok(live)
    }
}
