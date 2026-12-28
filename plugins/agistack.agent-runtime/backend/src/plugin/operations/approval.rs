//! Fenced HITL resolution for live inline waiters and parked ordinary `ask_user` prompts.
use agistack_core::agent::session::SessionEventPayload;
use agistack_harness::runtime::{
    approval_broker::ApprovalDecision, dispatch::ParkedAskUserReply, AgentAdmission,
};
use agistack_plugin_sdk::native::SessionSender;

use super::{
    parse_approval_decision, status, FailureInfo, InputFence, Operations, Record, Status, Store,
};

pub(super) struct ApprovalResolution<'a> {
    pub sid: &'a str,
    pub owner: &'a str,
    pub call_id: &'a str,
    pub decision: &'a str,
    pub text: Option<&'a str>,
    pub expected_turn: u32,
    pub expected_approval_ms: i64,
    pub sender: Option<&'a SessionSender>,
    pub admission: Option<AgentAdmission>,
}

impl Operations {
    async fn parent_preset_for_turn(
        &self,
        store: &Store,
        sid: &str,
        owner: &str,
        session_created: u64,
        expected_turn: u32,
    ) -> Option<String> {
        let log = self.rt.load_session(sid).await.ok()?;
        let bound_op_id = log.events().iter().rev().find_map(|ev| match &ev.payload {
            SessionEventPayload::PluginCustom {
                plugin_id,
                event_type,
                payload,
            } if plugin_id == agistack_agent_runtime_contracts::AGENT_RUNTIME_PLUGIN_ID
                && event_type == "operation.bound.v1"
                && payload.get("turn").and_then(serde_json::Value::as_u64)
                    == Some(u64::from(expected_turn)) =>
            {
                payload
                    .get("message")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|m| m.strip_prefix("op-"))
                    .map(str::to_string)
            }
            _ => None,
        })?;
        let parent = store.lookup(&bound_op_id).await.ok()??;
        if parent.session_owner != owner
            || parent.session_created != session_created
            || parent.receipt.session_id.as_deref() != Some(sid)
        {
            return None;
        }
        parent.preset.filter(|id| !id.trim().is_empty())
    }

    pub(super) async fn resolve_approval(
        &self,
        store: &Store,
        record: &mut Record,
        req: ApprovalResolution<'_>,
    ) -> Status {
        let Some(decision) = parse_approval_decision(req.decision, req.text) else {
            return Status::Rejected;
        };
        let affirmative = matches!(
            decision,
            ApprovalDecision::ApproveOnce | ApprovalDecision::ApproveSession
        );
        if let Some(token) = self
            .rt
            .active_turn_token_for_tenant(req.sid, req.owner, req.expected_turn)
            .await
        {
            if token.is_cancelled() || !store.authorized() {
                return Status::Rejected;
            }
            match self.rt.approvals().resolve_waiter_at(
                req.sid,
                Some(req.owner),
                req.call_id,
                decision.clone(),
                Some(req.expected_approval_ms),
            ) {
                Ok(true) => {
                    record.approved_turn = affirmative.then_some(req.expected_turn);
                    return Status::Completed;
                }
                Ok(false) => {
                    // Fall through ONLY when an ordinary `ask_user` prompt already released
                    // its inline waiter while finishing its park transition.
                    if !matches!(decision, ApprovalDecision::Answer { .. }) {
                        return Status::Rejected;
                    }
                }
                Err(_) => return Status::Unknown,
            }
        }
        let ApprovalDecision::Answer { text } = decision else {
            return Status::Rejected;
        };
        let answer_authorized =
            || store.authorized() && store.host.require_capability(req.owner, "llm:use").is_ok();
        if !answer_authorized() {
            return Status::Rejected;
        }
        let parent_preset = self
            .parent_preset_for_turn(
                store,
                req.sid,
                req.owner,
                record.session_created,
                req.expected_turn,
            )
            .await;
        let answer_fence = InputFence {
            operation_attempt: Some(&record.attempt),
            admission: req.admission,
            message_id: record.receipt.message_id.as_deref().unwrap_or_default(),
            session_created_at_ms: record.session_created,
            sender: req.sender,
            authorized: &answer_authorized,
            answer_only: false,
            follow_up: None,
        };
        match self
            .rt
            .resume_parked_ask_user_for_tenant(
                ParkedAskUserReply {
                    session_id: req.sid,
                    expected_tenant: req.owner,
                    call_id: req.call_id,
                    expected_turn: req.expected_turn,
                    expected_approval_ms: req.expected_approval_ms,
                    text: &text,
                    preset_id: parent_preset.as_deref(),
                },
                answer_fence,
            )
            .await
        {
            Ok(Some(result)) => status(store, result.reason, false)
                .await
                .unwrap_or(Status::Unknown),
            Ok(None) => Status::Rejected,
            Err(err) if super::super::auth::model_unavailable(&err) => {
                record.receipt.message_id = None;
                record.receipt.failure =
                    Some(FailureInfo::model_unavailable().operation(&record.receipt.operation_id));
                Status::Failed
            }
            Err(_) => Status::Unknown,
        }
    }
}
