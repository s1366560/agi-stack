//! A delayed inbox append must not restart work that has already stopped.
use agistack_agent_runtime_contracts::AGENT_RUNTIME_PLUGIN_ID as RUNTIME;
use agistack_core::ports::CoreResult;
use agistack_core::{
    fold_session_inbox, InboxTarget, MessageSource, SessionEventPayload as Event, SessionLog,
    TurnEndReason,
};

/// Older logs contain paused or interrupted evaluations. They have no
/// continuation in the current protocol. Never treat one as an approval
/// or wake it on delayed input. A new user turn establishes a new boundary.
pub(super) fn retired_pause(log: &SessionLog) -> bool {
    let mut waiting = None;
    for event in log
        .iter_events()
        .rev()
        .take_while(|e| e.seq >= log.inherited_event_count())
    {
        match &event.payload {
            Event::TurnEnd {
                turn,
                reason: TurnEndReason::AwaitingHuman,
            } if waiting.is_none() => {
                waiting = Some(*turn);
            }
            Event::TurnEnd { .. } => return false,
            Event::TurnStart { turn } => {
                // A legacy continuation was journaled just before TurnStart.
                return waiting.is_none()
                    && event.seq > log.inherited_event_count()
                    && matches!(log.event(event.seq - 1).map(|e| &e.payload),
                        Some(Event::PluginCustom { plugin_id, event_type, payload })
                            if plugin_id == RUNTIME && event_type == "supervisor.intervention.v1"
                                && payload["turn"] == *turn);
            }
            Event::PluginCustom {
                plugin_id,
                event_type,
                payload,
            } if plugin_id == RUNTIME && waiting.is_none_or(|turn| payload["turn"] == turn) => {
                match event_type.as_str() {
                    "supervisor.review.v1" => {
                        return waiting.is_none()
                            || matches!(
                                payload["decision"].as_str(),
                                Some("paused" | "unavailable")
                            )
                    }
                    "supervisor.attempt.v1" | "supervisor.intervention.v1" => return true,
                    "model.attempt.v1" | "tool.dispatch.v1" => return false,
                    _ => (),
                }
            }
            _ => (),
        }
    }
    false
}

/// Drop only operation-bound input delayed past cancellation or exhaustion.
/// A retired pause can also contain unbound guidance for its old turn.
pub(super) fn discard_steering(log: &mut SessionLog, now: u64) -> CoreResult<()> {
    let retired = retired_pause(log);
    if !retired
        && !log
            .iter_events()
            .rev()
            .take_while(|e| e.seq >= log.inherited_event_count())
            .find_map(|e| match &e.payload {
                Event::TurnEnd { reason, .. } => Some(matches!(
                    reason,
                    TurnEndReason::Aborted | TurnEndReason::MaxSteps | TurnEndReason::MaxTokens
                )),
                Event::TurnStart { .. } => Some(false),
                _ => None,
            })
            .unwrap_or(false)
    {
        return Ok(());
    }
    let queue = fold_session_inbox(log)?.next_step;
    for (start, input) in queue.into_iter().enumerate().rev() {
        if input.source != MessageSource::User || (!retired && !input.message_id.starts_with("op-"))
        {
            continue;
        }
        log.append(
            Event::InboxSpliced {
                target: InboxTarget::NextStep,
                start,
                delete_count: 1,
                inserted: vec![],
            },
            now,
            None,
            vec![],
            "harness-v2",
            false,
        )?;
        log.append(
            Event::PluginCustom {
                plugin_id: RUNTIME.into(),
                event_type: "steering.discarded.v1".into(),
                payload: serde_json::json!({"message":input.message_id}),
            },
            now,
            None,
            vec![],
            "harness-v2",
            true,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agistack_core::{enqueue_session_input, QueuedInput};

    fn steer(log: &mut SessionLog, id: &str) {
        enqueue_session_input(
            log,
            InboxTarget::NextStep,
            QueuedInput {
                message_id: id.into(),
                content: vec![],
                source: MessageSource::User,
            },
            2,
        )
        .unwrap();
    }

    #[test]
    fn late_steering_cannot_restart_stopped_turns() {
        for reason in [
            TurnEndReason::Aborted,
            TurnEndReason::MaxSteps,
            TurnEndReason::MaxTokens,
        ] {
            let mut log = SessionLog::new("stopped");
            log.append(
                Event::TurnEnd { turn: 1, reason },
                1,
                None,
                vec![],
                "test",
                false,
            )
            .unwrap();
            steer(&mut log, "op-delayed");
            steer(&mut log, "standalone");
            discard_steering(&mut log, 3).unwrap();
            let queue = fold_session_inbox(&log).unwrap().next_step;
            assert_eq!(queue.len(), 1);
            assert_eq!(queue[0].message_id, "standalone");
            assert!(log.iter_events().any(|e| matches!(&e.payload,
                Event::PluginCustom {event_type, payload, ..}
                    if event_type == "steering.discarded.v1" && payload["message"] == "op-delayed")));
        }
    }

    #[test]
    fn interrupted_old_turns_are_not_checkpoints_or_idle_wakeups() {
        for kind in [
            "supervisor.attempt.v1",
            "supervisor.review.v1",
            "supervisor.intervention.v1",
        ] {
            let mut log = SessionLog::new("legacy");
            let start = Event::TurnStart { turn: 1 };
            let marker = Event::PluginCustom {
                plugin_id: RUNTIME.into(),
                event_type: kind.into(),
                payload: serde_json::json!({"turn":1,"step":8}),
            };
            let entries = if kind == "supervisor.intervention.v1" {
                [marker, start]
            } else {
                [start, marker]
            };
            for event in entries {
                log.append(event, 1, None, vec![], "test", false).unwrap();
            }
            assert!(retired_pause(&log), "{kind}");
            assert!(
                !crate::runtime::ResumeCheckpoint::turn_settled(&log, 1, log.next_seq()),
                "{kind}"
            );
        }
    }

    #[test]
    fn a_later_model_interruption_can_still_be_resumed() {
        for decision in ["guided", "corrected"] {
            let mut log = SessionLog::new("interrupted");
            for event in [
                Event::TurnStart { turn: 1 },
                Event::PluginCustom {
                    plugin_id: RUNTIME.into(),
                    event_type: "supervisor.review.v1".into(),
                    payload: serde_json::json!({"turn":1,"step":8,"decision":decision}),
                },
                Event::PluginCustom {
                    plugin_id: RUNTIME.into(),
                    event_type: "model.attempt.v1".into(),
                    payload: serde_json::json!({"turn":1,"step":9}),
                },
            ] {
                log.append(event, 1, None, vec![], "test", false).unwrap();
            }
            assert!(crate::runtime::ResumeCheckpoint::turn_settled(
                &log,
                1,
                log.next_seq()
            ));
        }
    }

    #[test]
    fn retired_pause_does_not_run_queued_guidance_or_block_a_new_approval() {
        let mut log = SessionLog::new("legacy");
        let append = |log: &mut SessionLog, event| {
            log.append(event, 1, None, vec![], "test", false).unwrap();
        };
        append(&mut log, Event::TurnStart { turn: 1 });
        append(
            &mut log,
            Event::PluginCustom {
                plugin_id: RUNTIME.into(),
                event_type: "supervisor.review.v1".into(),
                payload: serde_json::json!({"turn":1,"decision":"paused"}),
            },
        );
        append(
            &mut log,
            Event::TurnEnd {
                turn: 1,
                reason: TurnEndReason::AwaitingHuman,
            },
        );
        steer(&mut log, "queued");
        assert!(retired_pause(&log));
        discard_steering(&mut log, 3).unwrap();
        assert!(fold_session_inbox(&log).unwrap().next_step.is_empty());
        append(&mut log, Event::TurnStart { turn: 2 });
        append(
            &mut log,
            Event::TurnEnd {
                turn: 2,
                reason: TurnEndReason::AwaitingHuman,
            },
        );
        assert!(!retired_pause(&log));
    }
}
