//! A poll observes the original command. Inline approval is a separate
//! control call. Older Agents return a detached turn which needs a new
//! command, bound to the completed parent's execution.
use super::*;

impl<H: BridgeHost> Ledger<'_, H> {
    pub(super) async fn poll(&mut self, mut row: Record, decision: Option<&Request>) -> Reply {
        let result = self
            .host
            .request(TASK, json!({"op":"request_poll","task_id":row.ticket}))
            .await?;
        let reply = &result["reply"];
        let detached = match result["status"].as_str() {
            Some("completed") if reply["reason"] == "awaiting_human" => {
                if !reply["pause_code"].is_null() {
                    return self.finish(row, missing_approval()).await;
                }
                true
            }
            Some("completed") => return self.terminal(row, reply).await,
            Some("running") => false,
            Some("missing" | "failed") => {
                // A lost handle can prove a completed run only from a matching
                // private history. Recovery never dispatches a replacement.
                let recovered = self.recover(row.run_id.as_deref()).await;
                if recovered["status"] == "unknown"
                    && result["status"] == "missing"
                    && !row.stopping
                    && self.now.saturating_sub(row.dispatched_ms) < 2_000
                {
                    return Ok(json!({"status":"running","text":"","accepted":false}));
                }
                return self.finish(row, recovered).await;
            }
            _ => return Err(error("invalid host request receipt")),
        };
        if row.stopping || self.now >= row.deadline_ms {
            if detached {
                return self
                    .finish(row, update("unknown", "Agent paused during cancellation"))
                    .await;
            }
            let _ = self.control(&row, CANCEL, self.private()).await;
            return Ok(update("running", "Stopping delegation"));
        }
        let query = row.tracker.query(&self.sid, 0);
        // A large transcript may exceed the event transport budget. A
        // pending-only read still allows the caller to approve or deny.
        let snapshot = match self.control(&row, EVENTS, query).await {
            Ok(reply) => reply,
            Err(_) => {
                self.control(
                    &row,
                    EVENTS,
                    json!({"session_id":self.sid,"private":true,"after_seq":u64::MAX}),
                )
                .await?
            }
        };
        if snapshot["session_id"] != self.sid {
            return Err(error("private Agent session mismatch"));
        }
        let progress = row
            .tracker
            .absorb(snapshot["events"].as_array().map_or(&[], Vec::as_slice));
        let approvals: &[Value] = snapshot["pending_approvals"]
            .as_array()
            .map_or(&[], Vec::as_slice);
        if let [pending, ..] = approvals {
            if detached && approvals.len() != 1 {
                return self.finish(row, missing_approval()).await;
            }
            return self.review(row, pending, detached, decision).await;
        }
        if detached {
            return self.finish(row, missing_approval()).await;
        }
        if decision.is_some() {
            return Err(error("approval expired"));
        }
        let stale = row.approval_id.take().is_some();
        let heartbeat = self.now.saturating_sub(row.heartbeat_ms) >= 5_000;
        if heartbeat {
            row.heartbeat_ms = self.now;
        }
        let status = progress.unwrap_or_else(|| update("running", ""));
        let changed = status["text"] != "";
        if stale || changed || heartbeat {
            self.save(&row).await?;
            if changed {
                self.notify(&row, "progress", &status).await;
            }
            if heartbeat {
                self.notify(&row, "heartbeat", &status).await;
            }
        }
        Ok(status)
    }

    async fn terminal(&mut self, row: Record, reply: &Value) -> Reply {
        if reply["session_id"] != self.sid {
            let result = self.recover(row.run_id.as_deref()).await;
            return self.finish(row, result).await;
        }
        let reason = reply["reason"].as_str().unwrap_or_default();
        let text = reply["final_text"].as_str().unwrap_or_default();
        let policy = crate::policy::process(
            "bridge.finish",
            json!({"reason":reason,"has_text":!text.trim().is_empty()}),
        )
        .map_err(error)?;
        let mut answer = failure::Evidence::direct(reply).finish(
            policy.as_str().unwrap_or_default(),
            reason,
            text,
        );
        if matches!(reason, "error" | "max_tokens") && answer["status"] == "failed" {
            if let Ok(snapshot) = self.control(&row, EVENTS, self.private()).await {
                if let Some(source) =
                    command_source(&snapshot, &self.sid, row.run_id.as_deref(), reply)
                {
                    answer["code"] = json!(source.code);
                    answer["retryable"] = json!(false);
                    answer["source_failure"] = json!(source);
                }
            }
        }
        self.finish(row, answer).await
    }

    async fn review(
        &mut self,
        mut row: Record,
        pending: &Value,
        detached: bool,
        decision: Option<&Request>,
    ) -> Reply {
        let tool = &pending["tool_name"];
        let kind = &pending["kind"];
        let classified =
            crate::policy::process("bridge.approval", json!({"tool":tool,"kind":kind})).ok();
        let class = question(kind, tool).filter(|asked| classified == Some(json!(asked)));
        let call_id = pending["call_id"]
            .as_str()
            .filter(|id| !id.trim().is_empty());
        let (Some(question), Some(call_id)) = (class, call_id) else {
            if !detached {
                let _ = self.control(&row, CANCEL, self.private()).await;
            }
            return self.finish(row, missing_approval()).await;
        };
        let details = format!(
            "{}\n{}\n{}",
            tool.as_str().unwrap_or_default(),
            pending["reason"].as_str().unwrap_or_default(),
            pending["raw_arguments"].as_str().unwrap_or_default()
        );
        if details.len() > MAX_BYTES {
            if !detached {
                let _ = self.control(&row, CANCEL, self.private()).await;
            }
            return self
                .finish(row, update("failed", "Approval details exceed limit"))
                .await;
        }
        // Never expose or persist the Agent call ID. Re-read the private
        // pending call and compare the notice commitment before every answer.
        let id = identifier(json!([self.sid, row.run_id, call_id, kind, details]));
        if row.decisions.contains_key(&id) {
            return Ok(update("running", ""));
        }
        if row.reviewed_calls.contains(&hash(call_id)) {
            let _ = self.control(&row, CANCEL, self.private()).await;
            return self
                .finish(row, update("unknown", "Agent repeated a resolved approval"))
                .await;
        }
        let Some(req) = decision else {
            let value = approval(&id, &details, question);
            if row.approval_id.as_deref() != Some(&id) {
                row.approval_id = Some(id);
                self.save(&row).await?;
                self.notify(&row, "approval", &value).await;
            } else if self.now.saturating_sub(row.heartbeat_ms) >= 5_000 {
                row.heartbeat_ms = self.now;
                self.save(&row).await?;
                self.notify(&row, "heartbeat", &update("running", "")).await;
            }
            return Ok(value);
        };
        if req.approval_id.as_deref() != Some(&id) {
            return Err(error("approval ID mismatch"));
        }
        let approved = req.approved.ok_or_else(|| error("missing decision"))?;
        let text = req.answer.as_deref().unwrap_or_default();
        if approved && question == text.trim().is_empty() {
            return Err(error("approval answer mismatch"));
        }
        let action = approval_action(approved, question, text);
        let policy = crate::policy::process(
            "bridge.decision",
            json!({"approved":approved,"question":question,"answered":!text.trim().is_empty()}),
        )
        .map_err(error)?;
        if policy != action {
            return Err(error("approval decision mismatch"));
        }
        let digest = Record::decision(req)?;
        row.decision_digest = Some(digest.clone());
        row.decisions.insert(id, digest);
        row.reviewed_calls.insert(hash(call_id));
        row.approval_id = None;
        let payload = json!({"private":true,"session_id":self.sid,"call_id":call_id,"decision":action,"text":text});
        if detached {
            return self.dispatch(row, APPROVE, payload).await;
        }
        // CAS before crossing the command boundary. A lost acknowledgement
        // must not authorize another dispatch.
        self.save(&row).await?;
        let ack = self.control(&row, APPROVE, payload).await;
        if !ack.is_ok_and(|v| v["reason"] == "completed" && v["turn"] == 0) {
            let _ = self.control(&row, CANCEL, self.private()).await;
            return self
                .finish(
                    row,
                    update("unknown", "Agent did not confirm inline approval"),
                )
                .await;
        }
        Ok(update("running", ""))
    }

    pub(super) async fn steer(&mut self, row: Record, req: &Request, steer: &AgentSteer) -> Reply {
        if !matches!(req.action.as_str(), "steer_submit" | "poll")
            || req.run_id.as_ref() != Some(&steer.run_id)
            || req.task_id != steer.task_id
            || req.target != steer.target
            || (req.action == "steer_submit" && hash(&req.message) != steer.digest)
        {
            return Err(error("invalid steering descriptor"));
        }
        let ticket = row.ticket.clone();
        let stopped = row.stopping || self.now >= row.deadline_ms;
        let mut reply = if let Some(receipt) = row.receipt {
            receipt
        } else if ticket.is_empty() {
            self.recover(row.run_id.as_deref()).await
        } else {
            self.poll(row, None).await?
        };
        let live = !stopped
            && !ticket.is_empty()
            && reply["accepted"] != false
            && matches!(
                reply["status"].as_str(),
                Some("running" | "waiting_approval")
            );
        let submit = live && req.action == "steer_submit" && reply["status"] == "running";
        let mut payload = json!({"private":true,"session_id":self.sid,"mode":if submit{"submit"}else{"query"},
            "run_id":steer.run_id,"steer_id":steer.steer_id,"digest":steer.digest,"revision":steer.revision});
        if submit {
            payload["message"] = json!(req.message);
        }
        reply["steer"] = json!(steer);
        reply["steer_status"] = json!("unknown");
        let receipt = if live {
            self.bound_call(&ticket, STEER, payload).await
        } else {
            self.host.request(STEER, payload).await
        };
        if let Ok(receipt) = receipt {
            if receipt["session_id"] == self.sid
                && receipt["steer_id"] == steer.steer_id
                && receipt["run_id"] == steer.run_id
                && receipt.get("revision") == Some(&json!(steer.revision))
                && receipt["digest"] == steer.digest
            {
                reply["steer_status"] = receipt["status"].clone();
                reply["steer_event_seq"] = receipt["event_seq"].clone();
            }
        }
        Ok(reply)
    }
}
