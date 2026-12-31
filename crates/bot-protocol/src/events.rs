use crate::{BotApproval, BotFileChange, BotSourceFailure};
use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// HostEventBus topic for bridge-pushed lifecycle events (Agent & ACP).
pub const TOPIC_BRIDGE_EVENT_V2: &str = "bot.v2.event.bridge";

/// HostEventBus topic for durable Bot state change notifications (v2).
pub const TOPIC_BOT_CHANGED_V2: &str = "bot.v2.changed";

fn possible_effects() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(
    export,
    export_to = "../../../plugins/agistack.bot/contracts/src/generated/"
)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BotEventPayload {
    UserMessageReceived {
        message_id: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        reply_to: Option<String>,
    },
    TaskDispatched {
        target: String,
        objective: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, type = "number")]
        deadline_ms: Option<i64>,
        revision: u32,
    },
    TaskAccepted {
        delegation_key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        worker_owner: Option<String>,
    },
    TaskHeartbeat {
        delegation_key: String,
        #[ts(type = "number")]
        lease_until_ms: i64,
        #[serde(default)]
        summary: String,
    },
    TaskProgress {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        progress_code: Option<String>,
        #[serde(default)]
        announce: bool,
    },
    TaskInputRequired {
        question_id: String,
        prompt: String,
    },
    TaskApprovalRequired {
        approval_id: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        approval: Option<BotApproval>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        changes: Option<Vec<BotFileChange>>,
    },
    TaskSteerAck {
        steer_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        revision: Option<u32>,
        applied: bool,
        #[serde(default)]
        reason: String,
    },
    TaskCompleted {
        result: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        evidence: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        changes: Option<Vec<BotFileChange>>,
        #[serde(default)]
        tokens: u32,
    },
    TaskFailed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        source_failure: Option<BotSourceFailure>,
        #[serde(default)]
        code: String,
        message: String,
        #[serde(default)]
        retryable: bool,
        #[serde(default = "possible_effects")]
        side_effects_possible: bool,
    },
    TaskTimedOut {
        #[ts(type = "number")]
        elapsed_ms: i64,
        #[serde(default)]
        side_effects_possible: bool,
    },
    TaskCancelled {
        #[serde(default)]
        reason: String,
    },
    TaskOrphaned {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, type = "number")]
        last_heartbeat_ms: Option<i64>,
        #[serde(default)]
        side_effects_possible: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(
    export,
    export_to = "../../../plugins/agistack.bot/contracts/src/generated/"
)]
pub struct BotDomainEvent {
    pub event_id: String,
    #[ts(type = "number")]
    pub seq: i64,
    pub idempotency_key: String,
    pub correlation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub causation_id: Option<String>,
    pub conversation_id: String,
    pub task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub parent_task_id: Option<String>,
    pub target: String,
    pub source: String,
    #[ts(type = "number")]
    pub timestamp_ms: i64,
    pub payload: BotEventPayload,
}

impl BotDomainEvent {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.payload,
            BotEventPayload::TaskCompleted { .. }
                | BotEventPayload::TaskFailed { .. }
                | BotEventPayload::TaskTimedOut { .. }
                | BotEventPayload::TaskCancelled { .. }
                | BotEventPayload::TaskOrphaned { .. }
        )
    }

    pub fn needs_coordinator_attention(&self) -> bool {
        self.is_terminal()
            || matches!(
                self.payload,
                BotEventPayload::UserMessageReceived { .. }
                    | BotEventPayload::TaskInputRequired { .. }
                    | BotEventPayload::TaskApprovalRequired { .. }
            )
    }

    pub fn side_effects_possible(&self) -> bool {
        match &self.payload {
            BotEventPayload::TaskFailed {
                side_effects_possible,
                ..
            }
            | BotEventPayload::TaskTimedOut {
                side_effects_possible,
                ..
            }
            | BotEventPayload::TaskOrphaned {
                side_effects_possible,
                ..
            } => *side_effects_possible,
            _ => false,
        }
    }

    /// A structural protocol fact: the peer reached a boundary (a tool
    /// finished, a message was produced, or input is requested). Whether the
    /// coordinator acts on it is still decided by its model during Observe.
    pub fn is_progress_milestone(&self) -> bool {
        match &self.payload {
            BotEventPayload::TaskProgress {
                progress_code: Some(code),
                ..
            } => is_milestone_code(code),
            BotEventPayload::TaskInputRequired { .. } => true,
            _ => false,
        }
    }
}

/// Progress code a bridge attaches when a delegated tool call finished.
pub const PROGRESS_PEER_TOOL_FINISHED: &str = "peer_tool_finished";
/// An explicit failed tool result requires immediate coordinator attention.
pub const PROGRESS_PEER_TOOL_FAILED: &str = "peer_tool_failed";
/// Progress code a bridge attaches when the peer produced a message.
pub const PROGRESS_PEER_MESSAGE: &str = "peer_message";

pub fn is_milestone_code(code: &str) -> bool {
    matches!(
        code,
        PROGRESS_PEER_TOOL_FINISHED | PROGRESS_PEER_MESSAGE | PROGRESS_PEER_TOOL_FAILED
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delegation_retry_requires_an_explicit_effect_flag() {
        let event: BotEventPayload = serde_json::from_value(serde_json::json!({
            "kind": "task_failed", "message": "lost response", "retryable": true,
        }))
        .unwrap();
        assert!(matches!(
            event,
            BotEventPayload::TaskFailed {
                side_effects_possible: true,
                ..
            }
        ));
    }

    #[test]
    fn domain_event_roundtrip_and_helpers() {
        let ev = BotDomainEvent {
            event_id: "evt-1".into(),
            seq: 42,
            idempotency_key: "task-1:failed".into(),
            correlation_id: "root-1".into(),
            causation_id: Some("cmd-1".into()),
            conversation_id: "bot:main".into(),
            task_id: "task-1".into(),
            parent_task_id: Some("root-1".into()),
            target: "acp:coder".into(),
            source: "agistack.bot-acp".into(),
            timestamp_ms: 1_700_000_000_000,
            payload: BotEventPayload::TaskTimedOut {
                elapsed_ms: 60_000,
                side_effects_possible: true,
            },
        };
        assert!(ev.is_terminal());
        assert!(ev.needs_coordinator_attention());
        assert!(ev.side_effects_possible());

        let json = serde_json::to_string(&ev).unwrap();
        let parsed: BotDomainEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, ev);
    }

    #[test]
    fn progress_milestones_are_classified_by_code() {
        let mut ev = BotDomainEvent {
            event_id: "evt-2".into(),
            seq: 1,
            idempotency_key: "k:progress:1".into(),
            correlation_id: "root".into(),
            causation_id: None,
            conversation_id: "bot:main".into(),
            task_id: "task".into(),
            parent_task_id: Some("root".into()),
            target: "agent:default".into(),
            source: "bot.agent.v1".into(),
            timestamp_ms: 0,
            payload: BotEventPayload::TaskProgress {
                text: "Running read".into(),
                progress_code: None,
                announce: false,
            },
        };
        assert!(!ev.is_progress_milestone());
        for code in [PROGRESS_PEER_TOOL_FINISHED, PROGRESS_PEER_MESSAGE] {
            ev.payload = BotEventPayload::TaskProgress {
                text: "Finished read".into(),
                progress_code: Some(code.into()),
                announce: false,
            };
            assert!(ev.is_progress_milestone());
            assert!(!ev.needs_coordinator_attention());
        }
        ev.payload = BotEventPayload::TaskProgress {
            text: "Memory updated".into(),
            progress_code: Some("memory_updated".into()),
            announce: false,
        };
        assert!(!ev.is_progress_milestone());
        ev.payload = BotEventPayload::TaskInputRequired {
            question_id: "q".into(),
            prompt: "Which file?".into(),
        };
        assert!(ev.is_progress_milestone());
    }
}
