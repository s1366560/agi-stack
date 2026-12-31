use agistack_core::{
    agent::{
        loop_driver::LoopCancellation,
        session::{
            MessageSource, SessionEventEnvelope, SessionEventPayload as Event, SessionHeader,
            SessionLog, TurnEndReason,
        },
    },
    ports::{CoreError, CoreResult},
};

/// Request identity and authority rechecked after acquiring a session actor.
pub struct InputFence<'a> {
    pub follow_up: Option<&'a super::FollowUp>,
    /// Inherited by explicit continuations, even after a restart.
    pub answer_only: bool,
    /// Journal attempt identifies a specific writer even if two users choose
    /// the same message ID in a shared session.
    pub operation_attempt: Option<&'a str>,
    pub sender: Option<&'a agistack_runtime::SessionSender>,
    pub admission: Option<super::AgentAdmission>,
    pub message_id: &'a str,
    pub session_created_at_ms: u64,
    pub authorized: &'a (dyn Fn() -> bool + Send + Sync),
}

pub struct ResumeCheckpoint<'a> {
    pub parent_message: &'a str,
    pub tail: u64,
    pub turn: u32,
    pub step: u32,
    pub revision: u64,
    pub upgrade: Option<&'a str>,
}

impl ResumeCheckpoint<'_> {
    /// Ignore only additive, typed child settlements. An edit, an approval
    /// notice or other queued input establishes a different recovery boundary.
    pub fn model_boundary(session: &SessionLog) -> Option<&Event> {
        Self::boundary_event(session).map(|event| &event.payload)
    }

    fn boundary_event(session: &SessionLog) -> Option<&SessionEventEnvelope> {
        session.iter_events().rev().find(|event| {
            !matches!(&event.payload, Event::InboxSpliced { delete_count: 0, inserted, .. }
                if !inserted.is_empty() && inserted.iter().all(|input|
                    matches!(input.source, MessageSource::SubagentSettled { .. })))
        })
    }

    /// Recheck on the leased log. The only supported drift from the reserved
    /// tail is a suffix of child reports on the same failed model step. A
    /// permission stop, crash recovery or upgrade retains the exact-tail fence.
    fn accepts_late_reports(&self, session: &SessionLog) -> bool {
        if self.upgrade.is_some() || self.tail >= session.next_seq() {
            return false;
        }
        let Some(boundary) = Self::boundary_event(session) else {
            return false;
        };
        let Event::TurnEnd { turn, reason } = boundary.payload else {
            return false;
        };
        if boundary.seq >= self.tail || turn != self.turn {
            return false;
        }
        for event in session
            .iter_events()
            .rev()
            .skip_while(|e| e.seq >= boundary.seq)
        {
            match &event.payload {
                Event::StepEnd { .. } => continue,
                Event::AssistantMessage {
                    turn,
                    step,
                    interrupted: true,
                    tool_calls,
                    ..
                } if *turn == self.turn && *step == self.step && tool_calls.is_empty() => {
                    if reason == TurnEndReason::MaxTokens {
                        return true;
                    }
                }
                Event::AssistantAttempt {
                    turn,
                    step,
                    failure_code: Some(_),
                    ..
                } => {
                    return reason == TurnEndReason::Error
                        && *turn == self.turn
                        && *step == self.step
                }
                _ => return false,
            }
        }
        false
    }

    /// Reads any [`super::TurnExecutionOverrides`] persisted in the matching parent
    /// `operation.bound.v1` record so resumed turns preserve their original prompt,
    /// tool narrowing, and step cap and pass policy-digest verification.
    pub(super) fn persisted_overrides(
        &self,
        session: &SessionLog,
    ) -> CoreResult<Option<super::TurnExecutionOverrides>> {
        let Some(previous) = session.iter_events().rev().find_map(|e| match &e.payload {
            Event::PluginCustom {
                plugin_id,
                event_type,
                payload,
            } if plugin_id == agistack_agent_runtime_contracts::AGENT_RUNTIME_PLUGIN_ID
                && event_type == "operation.bound.v1" =>
            {
                Some(payload)
            }
            _ => None,
        }) else {
            return Ok(None);
        };
        if previous["message"] != self.parent_message || previous["turn"] != self.turn {
            return Ok(None);
        }
        match previous.get("overrides") {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(value) => serde_json::from_value::<super::TurnExecutionOverrides>(value.clone())
                .map(Some)
                .map_err(|_| CoreError::Storage("stale checkpoint".into())),
        }
    }

    /// Validate both at reservation and under the session lease. Older
    /// malformed batches may contain colliding IDs. Only a skip result for
    /// every call proves that none of those calls reached dispatch.
    pub fn turn_settled(session: &SessionLog, turn: u32, tail: u64) -> bool {
        if tail != session.next_seq() || super::stopped_turn::retired_pause(session) {
            return false;
        }
        let boundary = Self::boundary_event(session).map(|e| e.seq);
        let mut pending = std::collections::BTreeMap::new();
        for ev in session.iter_events() {
            match &ev.payload {
                Event::TurnEnd { turn: t, reason }
                    if *t == turn
                        && (!matches!(reason, TurnEndReason::Error | TurnEndReason::MaxTokens)
                            || boundary != Some(ev.seq)) =>
                {
                    return false;
                }
                Event::TurnStart { turn: t } if *t > turn => return false,
                Event::ToolCall {
                    turn: t,
                    step,
                    call_id,
                    ..
                } => {
                    let (count, duplicate) =
                        pending.entry((t, step, call_id)).or_insert((0usize, false));
                    if *count > 0 {
                        if *t == turn {
                            return false;
                        }
                        *duplicate = true;
                    }
                    *count += 1;
                }
                Event::ToolResult {
                    turn,
                    step,
                    call_id,
                    is_error,
                    error,
                    ..
                } => {
                    let key = (turn, step, call_id);
                    if let Some((count, duplicate)) = pending.get_mut(&key) {
                        if *duplicate
                            && (!is_error
                                || error
                                    .as_ref()
                                    .is_none_or(|err| err.code != "TOOL_BATCH_SKIPPED"))
                        {
                            return false;
                        }
                        *count -= 1;
                        if *count == 0 {
                            pending.remove(&key);
                        }
                    }
                }
                _ => {}
            }
        }
        pending.is_empty()
    }

    /// The operation journal reserves one successor. Only this comparison
    /// against the leased log authorizes it to enter the model loop.
    pub(super) fn remaining_steps(
        &self,
        session: &SessionLog,
        policy: &str,
        current: &SessionHeader,
        operation: Option<&InputFence<'_>>,
        cancel: &LoopCancellation,
    ) -> CoreResult<u32> {
        let stale = || CoreError::Storage("stale checkpoint".into());
        let previous = session
            .iter_events()
            .rev()
            .find_map(|e| match &e.payload {
                Event::PluginCustom {
                    plugin_id,
                    event_type,
                    payload,
                } if plugin_id == agistack_agent_runtime_contracts::AGENT_RUNTIME_PLUGIN_ID
                    && event_type == "operation.bound.v1" =>
                {
                    Some(payload)
                }
                _ => None,
            })
            .ok_or_else(stale)?;
        let tail = session.last_event().map(|e| &e.payload);
        let consumed = self.step.saturating_sub(1);
        let eligible = match self.upgrade {
            None => Self::turn_settled(session, self.turn, session.next_seq()),
            Some(id) => {
                operation.is_some_and(|f| f.message_id == self.parent_message)
                    && matches!(tail,Some(Event::PluginCustom{plugin_id,event_type,payload})
                    if plugin_id==agistack_agent_runtime_contracts::AGENT_RUNTIME_PLUGIN_ID && event_type=="upgrade.checkpoint.v1"
                    && payload["state"]=="paused" && payload["witness"]==id
                    && payload["turn"]==self.turn && payload["step"]==self.step
                    && payload["tail"].as_u64().and_then(|n|n.checked_add(1))==Some(self.tail))
            }
        };
        if (session.next_seq() != self.tail && !self.accepts_late_reports(session))
            || previous["message"] != self.parent_message
            || previous["policy"] != policy
            || previous["turn"] != self.turn
            || self.step == 0
            || !eligible
            || !current.visibility.is_public()
            || current.archived
            || cancel.is_cancelled()
            || operation.is_none_or(|f| {
                f.session_created_at_ms != current.created_at_ms || !(f.authorized)()
            })
        {
            return Err(stale());
        }
        previous["limit"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .and_then(|n| n.checked_sub(consumed))
            .filter(|n| *n > 0)
            .ok_or_else(stale)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{
        approval_broker::PendingApproval,
        tests_m2c_iter5_support::{mk_reclaim_cfg, GatedStepModel},
        HarnessRuntime,
    };
    use agistack_adapters_mem::InMemorySessionPersistence;
    use agistack_core::agent::session::{SurfaceOp, ToolEffect, ToolErrorInfo};
    use std::sync::Arc;

    #[test]
    fn late_child_receipts_preserve_only_the_original_interrupted_turn() {
        use agistack_core::{enqueue_session_input, InboxTarget, MessageSource, QueuedInput};
        let mut log = SessionLog::new("late-children");
        for payload in [
            Event::PluginCustom {
                plugin_id: agistack_agent_runtime_contracts::AGENT_RUNTIME_PLUGIN_ID.into(),
                event_type: "operation.bound.v1".into(),
                payload: serde_json::json!({"turn":1,"message":"op-parent","policy":"policy","limit":5}),
            },
            Event::TurnStart { turn: 1 },
            Event::AssistantAttempt {
                turn: 1,
                step: 2,
                failure_code: Some("PROVIDER_FAILURE".into()),
                diagnostic_id: Some("model-failure".into()),
                network_error: None,
                stream: vec![],
                usage: None,
            },
            Event::TurnEnd {
                turn: 1,
                reason: TurnEndReason::Error,
            },
        ] {
            log.append(payload, 1, None, vec![], "test", false).unwrap();
        }
        let old_tail = log.next_seq();
        let header: SessionHeader = serde_json::from_value(serde_json::json!({
            "session_id":"late-children", "format_version":1, "created_at_ms":1, "updated_at_ms":1
        }))
        .unwrap();
        let fence = InputFence {
            answer_only: false,
            follow_up: None,
            operation_attempt: None,
            sender: None,
            admission: None,
            message_id: "op-next",
            session_created_at_ms: 1,
            authorized: &|| true,
        };
        let reserved = ResumeCheckpoint {
            parent_message: "op-parent",
            tail: old_tail,
            turn: 1,
            step: 2,
            revision: 1,
            upgrade: None,
        };
        let remaining = |log: &SessionLog, cancel: &LoopCancellation| {
            reserved.remaining_steps(log, "policy", &header, Some(&fence), cancel)
        };
        for id in ["a", "b", "c"] {
            enqueue_session_input(
                &mut log,
                InboxTarget::NextTurn,
                QueuedInput {
                    message_id: format!("sub-settled-v2:[\"{id}\",\"{id}\",\"\",true]"),
                    content: vec![],
                    source: MessageSource::SubagentSettled {
                        sender_session_id: id.into(),
                        summary: "MODEL_POLICY_UNAVAILABLE".into(),
                        stop_reason: "error".into(),
                    },
                },
                2,
            )
            .unwrap();
        }
        assert!(ResumeCheckpoint::turn_settled(&log, 1, log.next_seq()));
        assert!(!ResumeCheckpoint::turn_settled(&log, 1, old_tail));
        // The receipt can also arrive after reservation and before the
        // actor takes its lease. Only the same model failure can continue.
        assert_eq!(remaining(&log, &LoopCancellation::new()).ok(), Some(4));
        let cancelled = LoopCancellation::new();
        cancelled.cancel();
        assert!(remaining(&log, &cancelled).is_err());
        for later in [
            Event::TurnStart { turn: 2 },
            Event::InboxSpliced {
                target: InboxTarget::NextTurn,
                start: 0,
                delete_count: 1,
                inserted: vec![],
            },
            Event::InboxSpliced {
                target: InboxTarget::NextTurn,
                start: 3,
                delete_count: 0,
                inserted: vec![QueuedInput {
                    message_id: "user-message".into(),
                    content: vec![],
                    source: MessageSource::User,
                }],
            },
        ] {
            let mut changed = log.clone();
            changed
                .append(later, 3, None, vec![], "test", false)
                .unwrap();
            assert!(remaining(&changed, &LoopCancellation::new()).is_err());
            assert!(!ResumeCheckpoint::turn_settled(
                &changed,
                1,
                changed.next_seq()
            ));
        }
    }

    #[test]
    fn resume_accepts_failed_results_but_rejects_missing_or_ambiguous_results() {
        let mut log = SessionLog::new("resume");
        let header: SessionHeader = serde_json::from_value(serde_json::json!({
            "session_id":"resume", "format_version":1, "created_at_ms":1, "updated_at_ms":1
        }))
        .unwrap();
        let fence = InputFence {
            answer_only: false,
            follow_up: None,
            operation_attempt: None,
            sender: None,
            admission: None,
            message_id: "op-next",
            session_created_at_ms: 1,
            authorized: &|| true,
        };
        let remaining = |log: &SessionLog| {
            ResumeCheckpoint {
                parent_message: "op-parent",
                tail: log.next_seq(),
                turn: 1,
                step: 2,
                revision: 1,
                upgrade: None,
            }
            .remaining_steps(
                log,
                "policy",
                &header,
                Some(&fence),
                &LoopCancellation::new(),
            )
        };
        // A previous malformed batch was rejected before dispatch and each
        // duplicate call has its own skip result. It cannot veto this turn.
        for _ in 0..2 {
            log.append(
                Event::ToolCall {
                    turn: 0,
                    step: 1,
                    call_id: "id".into(),
                    name: "write".into(),
                    raw_arguments: "{}".into(),
                },
                0,
                None,
                vec![],
                "test",
                false,
            )
            .unwrap();
        }
        for _ in 0..2 {
            assert!(!ResumeCheckpoint::turn_settled(&log, 1, log.next_seq()));
            log.append(
                Event::ToolResult {
                    turn: 0,
                    step: 1,
                    call_id: "id".into(),
                    content: vec![],
                    is_error: true,
                    error: Some(ToolErrorInfo {
                        name: "ToolCallRecovery".into(),
                        code: "TOOL_BATCH_SKIPPED".into(),
                        reason: None,
                        effect: Some(ToolEffect::None),
                    }),
                    meta: None,
                },
                0,
                Some(SurfaceOp::Append),
                vec![],
                "test",
                false,
            )
            .unwrap();
        }
        assert!(!ResumeCheckpoint::turn_settled(&log, 0, log.next_seq()));
        assert!(ResumeCheckpoint::turn_settled(&log, 1, log.next_seq()));
        for event in [
            Event::PluginCustom {
                plugin_id: agistack_agent_runtime_contracts::AGENT_RUNTIME_PLUGIN_ID.into(),
                event_type: "operation.bound.v1".into(),
                payload: serde_json::json!({"turn":1,"message":"op-parent","policy":"policy","limit":5}),
            },
            Event::TurnStart { turn: 1 },
            Event::ToolCall {
                turn: 1,
                step: 1,
                call_id: "id".into(),
                name: "write".into(),
                raw_arguments: "{}".into(),
            },
        ] {
            log.append(event, 1, None, vec![], "test", false).unwrap();
        }
        assert!(remaining(&log).is_err());
        let mut duplicate = log.clone();
        let call = log.last_event().unwrap().payload.clone();
        duplicate
            .append(call, 1, None, vec![], "test", false)
            .unwrap();
        for (history, valid) in [(&mut log, true), (&mut duplicate, false)] {
            history
                .append(
                    Event::ToolResult {
                        turn: 1,
                        step: 1,
                        call_id: "id".into(),
                        content: vec![],
                        is_error: true,
                        error: Some(ToolErrorInfo {
                            name: "ToolError".into(),
                            code: "EXECUTION_FAILED".into(),
                            reason: None,
                            effect: Some(ToolEffect::Unknown),
                        }),
                        meta: None,
                    },
                    2,
                    Some(SurfaceOp::Append),
                    vec![],
                    "test",
                    false,
                )
                .unwrap();
            assert_eq!(remaining(history).ok(), valid.then_some(4));
            history
                .append(
                    Event::TurnEnd {
                        turn: 1,
                        reason: TurnEndReason::Error,
                    },
                    3,
                    None,
                    vec![],
                    "test",
                    false,
                )
                .unwrap();
            assert_eq!(remaining(history).ok(), valid.then_some(4));
        }
    }

    #[tokio::test]
    async fn stale_resume_preserves_other_pending_approval() {
        let rt = HarnessRuntime::new(
            mk_reclaim_cfg(),
            Arc::new(InMemorySessionPersistence::new()),
            Arc::new(GatedStepModel::new(None, None)),
        )
        .into_arc();
        rt.create_session_header("s", None, None, None)
            .await
            .unwrap();
        let header = rt.verify_session_tenant("s", "default").await.unwrap();
        let pending = PendingApproval {
            session_id: "s".into(),
            call_id: "id".into(),
            tool_name: "write".into(),
            kind: "tool_approval".into(),
            reason: String::new(),
            raw_arguments: "{}".into(),
            options: vec![],
            created_at_ms: 91,
        };
        rt.approvals.record_pending(pending.clone());
        let fence = InputFence {
            answer_only: false,
            follow_up: None,
            operation_attempt: None,
            sender: None,
            admission: None,
            message_id: "op-resume",
            session_created_at_ms: header.created_at_ms,
            authorized: &|| true,
        };
        let checkpoint = ResumeCheckpoint {
            parent_message: "op-parent",
            tail: 1,
            turn: 1,
            step: 1,
            revision: 1,
            upgrade: None,
        };
        assert!(rt
            .resume_operation_for_tenant("s", "default", None, fence, checkpoint)
            .await
            .is_err());
        assert_eq!(rt.list_pending_approvals("s"), vec![pending]);
    }
}
