use agistack_agent_runtime_contracts::AGENT_RUNTIME_PLUGIN_ID;
use agistack_core::agent::session::{SessionEventPayload as Event, SessionLog, TurnEndReason};

/// Checked on the leased log before a queued follow-up or a protected rewrite
/// can consume input. Neither may resume a suspended or replaced turn.
#[derive(Debug, Clone, serde::Serialize)]
pub struct FollowUp {
    pub turn: u32,
    pub expires_at_ms: u64,
    pub require_success: bool,
    pub rewrite: bool,
    pub parent: Option<(String, String)>,
}

impl FollowUp {
    pub(super) fn accepts(&self, log: &SessionLog, now: u64) -> bool {
        if now >= self.expires_at_ms || self.turn == 0 {
            return false;
        }
        let mut events = log.iter_events().rev().map(|e| &e.payload);
        let Some(Event::TurnEnd { turn, reason }) =
            events.find(|event| matches!(event, Event::TurnEnd { .. } | Event::TurnStart { .. }))
        else {
            return false;
        };
        if *turn != self.turn
            || *reason == TurnEndReason::AwaitingHuman
            || self.require_success && *reason != TurnEndReason::Completed
        {
            return false;
        }
        let Some((parent, attempt)) = &self.parent else {
            return true;
        };
        events
            .take_while(|e| !matches!(e, Event::TurnEnd { .. }))
            .any(|e| {
                matches!(e, Event::PluginCustom{plugin_id,event_type,payload}
              if plugin_id == AGENT_RUNTIME_PLUGIN_ID && event_type == "operation.bound.v1"
              && payload["turn"] == self.turn && payload["message"] == *parent
              && payload["operation_attempt"] == *attempt)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_completed_bound_turn_can_release_the_follow_up() {
        let rule = FollowUp {
            turn: 1,
            expires_at_ms: 10,
            require_success: true,
            rewrite: false,
            parent: None,
        };
        let mut log = SessionLog::new("s");
        let append = |log: &mut SessionLog, payload| {
            log.append(payload, 1, None, vec![], "test", true).unwrap();
        };
        append(&mut log, Event::TurnStart { turn: 1 });
        assert!(!rule.accepts(&log, 1));
        append(
            &mut log,
            Event::PluginCustom {
                plugin_id: AGENT_RUNTIME_PLUGIN_ID.into(),
                event_type: "operation.bound.v1".into(),
                payload: serde_json::json!({"turn":1,"message":"op-parent","operation_attempt":"writer"}),
            },
        );
        let mut parked = log.clone();
        append(
            &mut parked,
            Event::TurnEnd {
                turn: 1,
                reason: TurnEndReason::AwaitingHuman,
            },
        );
        assert!(!rule.accepts(&parked, 1));
        append(
            &mut log,
            Event::TurnEnd {
                turn: 1,
                reason: TurnEndReason::Completed,
            },
        );
        assert!(rule.accepts(&log, 1));
        assert!(!rule.accepts(&log, 10));
        assert!(FollowUp {
            parent: Some(("op-parent".into(), "writer".into())),
            ..rule.clone()
        }
        .accepts(&log, 1));
        assert!(!FollowUp {
            parent: Some(("op-parent".into(), "other-writer".into())),
            ..rule.clone()
        }
        .accepts(&log, 1));
        append(&mut log, Event::TurnStart { turn: 2 });
        assert!(!rule.accepts(&log, 1));
    }
}
