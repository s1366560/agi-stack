use super::*;

// Journals from older versions may end between a progress check and TurnEnd.
// Close the hold without ever turning it into a resumable model failure.
fn closed_hold(mut receipt: OperationReceipt, attempt: String) -> OperationReceipt {
    receipt.status = Status::Failed;
    let mut failure = FailureInfo::new(FailureDomain::Coordination, "AGENT_EXECUTION_FAILED")
        .operation(&receipt.operation_id);
    failure.diagnostic_id = attempt;
    failure.actions = vec![agistack_contracts::recovery::RecoveryAction::CopyDiagnostic];
    receipt.failure = Some(failure);
    receipt
}

impl Operations {
    /// A cancelled client request and a confirmed cancelled turn are different.
    /// Recover from the exact message/turn pair only, never the latest assistant.
    pub(super) async fn reconcile(
        &self,
        store: &Store,
        record: Record,
    ) -> RuntimeResult<OperationReceipt> {
        if record.remote {
            return remote::query(store, record).await;
        }
        let sid = record
            .receipt
            .session_id
            .as_deref()
            .ok_or_else(|| error("OPERATION_STORAGE"))?;
        if !matches!(
            record.receipt.status,
            Status::Accepted | Status::Unknown | Status::Cancelling | Status::AwaitingUser
        ) {
            return Ok(record.receipt);
        }
        let live = self
            .live
            .lock()
            .is_ok_and(|live| live.contains(&record.attempt));
        let rows = self
            .rt
            .load_events_range(sid, record.floor, None)
            .await
            .map_err(|_| error("OPERATION_STORAGE"))?;
        let binding = OperationBinding::read(&record, &rows);
        let mut r = record.receipt;
        let mut current = None;
        let mut target = binding.owned_turn;
        let mut cause = None;
        let mut retired_hold = record.digest.starts_with("supervision:") && target.is_none();
        let mut upgrade_pending = false;
        for event in rows {
            match event.payload {
                Event::PluginCustom {
                    plugin_id,
                    event_type,
                    payload,
                } if plugin_id == "agistack.agent-runtime"
                    && event_type == "upgrade.checkpoint.v1"
                    && target.is_some_and(|t| payload["turn"] == t) =>
                {
                    upgrade_pending = matches!(
                        payload["state"].as_str(),
                        Some("paused" | "verification_required")
                    );
                }
                Event::PluginCustom {
                    plugin_id,
                    event_type,
                    payload,
                } if plugin_id == "agistack.agent-runtime"
                    && matches!(
                        event_type.as_str(),
                        "supervisor.review.v1"
                            | "supervisor.attempt.v1"
                            | "supervisor.intervention.v1"
                            | "model.attempt.v1"
                            | "tool.dispatch.v1"
                    )
                    && target.is_some_and(|turn| payload["turn"] == turn) =>
                {
                    retired_hold = match event_type.as_str() {
                        "supervisor.review.v1" => {
                            matches!(payload["decision"].as_str(), Some("paused" | "unavailable"))
                        }
                        "model.attempt.v1" | "tool.dispatch.v1" => false,
                        _ => true,
                    };
                }
                Event::TurnStart { turn } => current = Some(turn),
                Event::UserMessage { message_id, .. }
                    if !binding.present && Some(&message_id) == r.message_id.as_ref() =>
                {
                    target = current
                }
                Event::ToolResult {
                    turn,
                    error: Some(e),
                    ..
                } if target == Some(turn) && e.desktop_permission() => {
                    let mut info = FailureInfo::new(FailureDomain::Permission, &e.code)
                        .operation(&r.operation_id);
                    info.effect = if matches!(
                        e.effect,
                        Some(agistack_core::agent::session::ToolEffect::None)
                    ) {
                        agistack_contracts::recovery::EffectStatus::None
                    } else {
                        agistack_contracts::recovery::EffectStatus::Applied
                    };
                    cause = Some(info);
                }
                Event::AssistantAttempt {
                    turn,
                    failure_code: Some(code),
                    diagnostic_id,
                    ..
                } if target == Some(turn) => {
                    let mut info =
                        FailureInfo::new(FailureDomain::Model, &code).operation(&r.operation_id);
                    if let Some(diagnostic) = diagnostic_id.filter(|v| valid_operation_id(v)) {
                        info.diagnostic_id = diagnostic;
                    }
                    cause = Some(info);
                }
                Event::TurnEnd { turn, reason } if record.cancel_turn == Some(turn) => {
                    r.status = status(store, reason, true).await?;
                    return Ok(r);
                }
                Event::TurnEnd { turn, reason } if target == Some(turn) => {
                    r.status = status(store, reason, false).await?;
                    r.failure = match r.status {
                        Status::Failed if reason == TurnEndReason::MaxTokens => Some(
                            FailureInfo::new(FailureDomain::Model, "OUTPUT_LIMIT")
                                .operation(&r.operation_id),
                        ),
                        Status::Failed => cause,
                        Status::AwaitingUser if retired_hold => {
                            // A real pending permission on this turn takes precedence
                            // over a legacy marker, just as it does in the UI.
                            let snapshot = self
                                .rt
                                .snapshot(
                                    r.session_id
                                        .as_deref()
                                        .ok_or_else(|| error("OPERATION_STORAGE"))?,
                                )
                                .await
                                .map_err(|_| error("OPERATION_STORAGE"))?;
                            if snapshot.current_turn != turn
                                || snapshot.pending_hitl_calls.is_empty()
                            {
                                return Ok(closed_hold(r, record.attempt));
                            }
                            None
                        }
                        _ => None,
                    };
                    return Ok(r);
                }
                _ => {}
            }
        }
        if retired_hold && !live && record.cancel_turn.is_none() {
            return Ok(closed_hold(r, record.attempt));
        }
        let cancelling = if let Some(turn) = record.cancel_turn {
            let sid = r
                .session_id
                .as_deref()
                .ok_or_else(|| error("OPERATION_STORAGE"))?;
            self.rt
                .active_turn_token_for_tenant(sid, &record.session_owner, turn)
                .await
                .is_some_and(|t| t.is_cancelled())
        } else {
            false
        };
        r.status = policy::recover(
            &store.host,
            &store.principal,
            json!({
                "cancel":record.cancel_turn.is_some(),"cancelling":cancelling,
                "live":live,"matched":target.is_some()
            }),
        )
        .await?;
        if r.status == Status::Unknown && r.failure.is_none() {
            let mut failure = if upgrade_pending {
                FailureInfo::new(FailureDomain::Plugin, "PLUGIN_REVALIDATION_REQUIRED")
            } else {
                FailureInfo::new(FailureDomain::Coordination, "OPERATION_UNCONFIRMED")
            }
            .operation(&r.operation_id);
            failure.diagnostic_id = record.attempt;
            r.failure = Some(failure);
        }
        Ok(r)
    }
}
