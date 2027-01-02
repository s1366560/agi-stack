use super::*;
use agistack_bot_bridge::{
    protocol::{BotApproval, BotApprovalKind, BotDomainEvent, BotEventPayload},
    terminal_payload,
};

impl<H: BridgeHost> Ledger<'_, H> {
    pub(super) async fn notify(&self, row: &Record, stage: &str, value: &Value) {
        if row.task_id.is_empty() || row.conversation_id.is_empty() {
            return;
        }
        let text = || value["text"].as_str().unwrap_or_default().to_owned();
        let (stage, payload) = match stage {
            "accepted" => (
                stage,
                BotEventPayload::TaskAccepted {
                    delegation_key: self.sid.clone(),
                    worker_owner: None,
                },
            ),
            "heartbeat" => (
                stage,
                BotEventPayload::TaskHeartbeat {
                    delegation_key: self.sid.clone(),
                    lease_until_ms: self.now.saturating_add(25_000),
                    summary: text().chars().take(240).collect(),
                },
            ),
            "approval" => (
                stage,
                BotEventPayload::TaskApprovalRequired {
                    approval_id: value["approval_id"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    text: text(),
                    approval: Some(BotApproval {
                        kind: if value["approval_kind"] == "question" {
                            BotApprovalKind::Question
                        } else {
                            BotApprovalKind::Peer
                        },
                        target: row.target.clone(),
                        ..Default::default()
                    }),
                    changes: None,
                },
            ),
            "progress" => (
                stage,
                BotEventPayload::TaskProgress {
                    text: text(),
                    progress_code: value["progress_code"].as_str().map(str::to_owned),
                    announce: false,
                },
            ),
            _ => terminal_payload(value, self.now.saturating_sub(row.created_ms), self.now),
        };
        let key = format!("{}:{}:{}", self.sid, stage, self.seq);
        let event = BotDomainEvent {
            event_id: identifier(json!([key])),
            seq: self.seq,
            idempotency_key: key,
            correlation_id: if row.root_task_id.is_empty() {
                row.task_id.clone()
            } else {
                row.root_task_id.clone()
            },
            causation_id: Some(self.sid.clone()),
            conversation_id: row.conversation_id.clone(),
            task_id: row.task_id.clone(),
            parent_task_id: row.parent_task_id.clone(),
            target: row.target.clone(),
            source: TOPIC.into(),
            timestamp_ms: self.now,
            payload,
        };
        if let Ok(body) = serde_json::to_value(event) {
            self.host.publish(body).await;
        }
    }
}
