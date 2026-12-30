//! Projection of trusted protocol outcomes. Never infer effects from model prose.
use super::*;
use agistack_contracts::recovery::{EffectStatus, FailureDomain, FailureInfo, RecoveryAction};

impl Account {
    /// Only the native pre-execution guard can attest that dispatch never
    /// happened. A provider error or a model's description cannot authorize
    /// re-execution of a possibly mutating call.
    pub(super) fn pause_policy(&mut self, j: &mut Job, call: &Value, response: &Value) -> bool {
        if response["denied"] != true
            || response["execution"] != "not_started"
            || !matches!(response["policy"].as_str(), Some("deny" | "ask"))
        {
            return false;
        }
        let tool = call["tool"].as_str().unwrap_or_default();
        let code = response["code"]
            .as_str()
            .unwrap_or("BOT_POLICY_UNAVAILABLE");
        let mut failure =
            FailureInfo::new(FailureDomain::Permission, code).operation(j.task.request_id.clone());
        failure.effect = EffectStatus::None;
        let mut saved = call.clone();
        // A policy change, denial or timeout consumes any previous approval.
        if let Some(fields) = saved.as_object_mut() {
            fields.remove("approved_policy");
            fields.remove("pending_policy");
        }
        let challenge = response["policy_challenge"].as_str().filter(|s| {
            !s.is_empty() && response["policy"] == "ask" && code == "APPROVAL_REQUIRED"
        });
        let note = format!("{tool} was not started ({}).", failure.code);
        let kind = if let Some(challenge) = challenge {
            saved["pending_policy"] = json!(challenge);
            j.task.approval_id = Some(id());
            j.task.approval_text = note.clone();
            j.set(BotState::WaitingApproval, Phase::Tool(saved));
            BotKind::Approval
        } else {
            failure.actions = vec![
                RecoveryAction::OpenSettings,
                RecoveryAction::Resume,
                RecoveryAction::CopyDiagnostic,
            ];
            j.set(BotState::WaitingInput, Phase::Idle);
            j.blocked_call = Some(saved);
            BotKind::Input
        };
        j.audit.push(json!({"action":"policy_blocked","tool":tool,
            "call_id":call["call_id"],"code":failure.code,"execution":"not_started","at":now()}));
        j.task.blocked_tool = Some(tool.to_owned());
        j.task.failure = Some(failure);
        self.emit(j, kind, &note);
        self.wake_owner(j, &note);
        true
    }
}

impl Job {
    // A timeout or lost worker ends that dispatch even if the bridge knows
    // it did not change any files. Keep that fact separate from retry policy.
    pub(super) fn can_auto_retry(&self) -> bool {
        !self.auto_retry_blocked
            && self.task.side_effects_possible != Some(true)
            && !self.task.failure.as_ref().is_some_and(|failure| {
                matches!(
                    failure.code.as_str(),
                    "DELEGATION_TIMED_OUT" | "DELEGATION_ORPHANED"
                )
            })
    }

    pub(super) fn inherit_retry_restriction(&mut self, child: &Job) {
        if child.task.state.terminal() && !child.can_auto_retry() {
            self.auto_retry_blocked = true;
            if child.task.side_effects_possible == Some(true) {
                self.task.side_effects_possible = Some(true);
            }
        }
    }

    /// Return a failed invocation to the next model decision. Do not retain
    /// the approved command or archive a failure as successful file content.
    pub(super) fn record_tool_error(&mut self, call: &Value, detail: &str) {
        let tool = call["tool"].as_str().unwrap_or("tool");
        let call_id = call["call_id"].as_str().map(str::to_owned);
        if !is_workspace_read(tool) {
            self.task.side_effects_possible = Some(true);
        }
        if tool == "bash" || tool.starts_with("mcp__") {
            self.context.untrusted_material = true;
        }
        self.audit
            .push(json!({"action":"tool_failed","tool":tool,"call_id":call_id,"at":now()}));
        self.record(
            context::Kind::Tool,
            call_id,
            format!("{tool} failed: {}", clip(detail, 2048)),
        );
        self.set(BotState::Reviewing, Phase::Review);
    }

    // A failed model request alone never requires a payment dialog. Only
    // omit confirmation if the whole execution history supports that choice.
    pub(super) fn project_retry(&mut self) {
        self.task.retry_requires_confirmation = (self.task.state == BotState::Failed).then(|| {
            self.external()
                || self.task.changes.is_some()
                || !self.can_auto_retry()
                || self.task.retry_of.is_some()
                || self.task.routine_id.is_some()
                || self.task.failure.is_none()
                || !self.reviews.is_empty()
                || self
                    .context
                    .archives
                    .values()
                    .any(|a| !is_workspace_read(&a.tool))
                || self.audit.iter().any(|row| {
                    matches!(
                        row["action"].as_str(),
                        Some("delegate" | "message" | "schedule" | "steer")
                    ) || (row["action"] == "tool" || row["tool"].is_string())
                        && !row["tool"].as_str().is_some_and(is_workspace_read)
                })
        });
    }

    pub(super) fn record_failure(&mut self, state: BotState, detail: &str) {
        use FailureDomain::*;
        if state != BotState::Failed {
            return;
        }
        let (domain, code) = match &self.phase {
            Phase::Bridge(_) => (Coordination, "DELEGATION_FAILED"),
            Phase::Tool(_) => (Tool, "TOOL_FAILED"),
            _ if self.external() => (Coordination, "DELEGATION_FAILED"),
            _ => (Model, "DECISION_FAILED"),
        };
        let mut failure = FailureInfo::new(domain, code).operation(self.task.request_id.clone());
        if domain == Model {
            let code = match detail {
                "CONTEXT_WINDOW_EXCEEDED"
                | "IMAGE_OFFLOAD_REQUIRED"
                | "RATE_LIMITED"
                | "AUTH_ERROR"
                | "INSUFFICIENT_QUOTA"
                | "STREAM_INTERRUPTED"
                | "INVALID_STREAM"
                | "INCOMPLETE_TOOL_CALL"
                | "FIRST_TOKEN_TIMEOUT"
                | "OUTPUT_LIMIT"
                | "STREAM_IDLE_TIMEOUT"
                | "EMPTY_RESPONSE"
                | "ABORTED"
                | "MODEL_REFUSAL"
                | "NO_DECISION_CALL"
                | "MULTIPLE_DECISION_CALLS"
                | "MODEL_BINDING_CHANGED"
                | "MODEL_UNAVAILABLE"
                | "PROVIDER_UNAVAILABLE"
                | "PROVIDER_REQUEST_REJECTED"
                | "PROVIDER_STREAM_REJECTED"
                | "TLS_FAILED"
                | "DNS_LOOKUP_FAILED"
                | "CONNECT_FAILED"
                | "TRANSPORT_FAILED"
                | "PROVIDER_GATEWAY_UNAVAILABLE"
                | "PROVIDER_GATEWAY_TIMEOUT"
                | "PROVIDER_OVERLOADED"
                | "MODEL_CLIENT_UNAVAILABLE"
                | "PROVIDER_SERVER_FAILED"
                | "PROVIDER_INVALID_STATUS"
                | "PROVIDER_REDIRECT"
                | "MODEL_PORT_FAILED"
                | "PROVIDER_FAILURE" => detail,
                "Bot inference timed out" | "Operation timed out" => "MODEL_TIMEOUT",
                _ if detail.starts_with("SSRF_DENIED: ") => "SSRF_DENIED",
                _ => code,
            };
            failure = FailureInfo::new(Model, code).operation(self.task.request_id.clone());
            if code == "SSRF_DENIED" {
                failure.effect = EffectStatus::None;
                if let Some(id) = detail
                    .rsplit_once("; diag=")
                    .map(|(_, id)| id)
                    .filter(|id| {
                        id.strip_prefix("NET-").is_some_and(|hex| {
                            hex.len() == 16 && hex.bytes().all(|b| b.is_ascii_hexdigit())
                        })
                    })
                {
                    failure.diagnostic_id = id.to_string();
                }
            } else if !failure.actions.contains(&RecoveryAction::OpenSettings) {
                failure.actions =
                    vec![RecoveryAction::ConfirmRetry, RecoveryAction::CopyDiagnostic];
            }
        } else if matches!(self.phase, Phase::Tool(_)) && !self.phase.effect() {
            failure.effect = EffectStatus::None;
        }
        self.task.failure = Some(failure);
    }
}
