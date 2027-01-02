use super::*;
use std::cell::RefCell;

const RUN: &str = "0194ff28-ea98-47e5-8274-77c31d98f4a0";
#[derive(Default)]
struct Mock {
    denied: std::cell::Cell<bool>,
    journal_reads: std::cell::Cell<usize>,
    time: std::cell::Cell<i64>,
    ledger: RefCell<Vec<AbiJournalEntry>>,
    competing_write: RefCell<Option<AbiJournalEntry>>,
    calls: RefCell<Vec<(String, Value)>>,
    outcome: RefCell<Value>,
    events: RefCell<Value>,
    pending: RefCell<Value>,
    published: RefCell<Vec<Value>>,
}

impl Mock {
    fn count(&self, op: &str) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|(name, _)| name == op)
            .count()
    }
    async fn send(&self, action: &str, extra: Value) -> Result<Value, PluginError> {
        let mut payload = json!({"action":action,"task_id":"task","conversation_id":"chat","run_id":RUN,"target":"agent:default"});
        if action == "start" {
            payload["message"] = json!("hello");
            payload["workspace_binding"] = json!({"no_workspace":true});
        }
        payload
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        handle(self, event(payload)).await
    }
    async fn start(&self) {
        assert_eq!(
            self.send("start", json!({})).await.unwrap()["status"],
            "running"
        );
        assert_eq!(self.count("request_start"), 1);
    }
    fn question(&self) {
        self.pending.replace(json!([{"call_id":"private-call","kind":"ask_user","tool_name":"ask_user","reason":"Which file?"}]));
    }
}

fn event(payload: Value) -> EventEnvelope {
    serde_json::from_value(json!({"event_id":"id","trace_id":"trace","seq":1,"topic":"bot.agent.v1","source_plugin":"agistack.bot","tenant_id":"tenant","user_id":"user","timestamp_ms":100,"payload":payload})).unwrap()
}

impl BridgeHost for Mock {
    async fn now(&self) -> Result<i64, PluginError> {
        Ok(100 + self.time.get())
    }
    async fn authorized_revision(&self) -> Result<i64, PluginError> {
        self.journal_reads.set(self.journal_reads.get() + 1);
        if self.denied.get() {
            return Err(error("journal delegation revoked"));
        }
        Ok(self.ledger.borrow().len() as i64)
    }
    async fn latest(
        &self,
        key: &str,
        through: i64,
    ) -> Result<Option<AbiJournalEntry>, PluginError> {
        let rows = self.ledger.borrow();
        Ok(rows
            .iter()
            .rev()
            .find(|r| r.item == key && r.seq <= through)
            .cloned())
    }
    async fn append(&self, expected: i64, row: AbiJournalEntry) -> Result<bool, PluginError> {
        let mut rows = self.ledger.borrow_mut();
        if let Some(mut competing) = self.competing_write.take() {
            competing.seq = rows.len() as i64 + 1;
            rows.push(competing);
        }
        if rows.len() as i64 != expected {
            return Ok(false);
        }
        rows.push(row);
        Ok(true)
    }
    async fn publish(&self, body: Value) {
        self.published.borrow_mut().push(body);
    }
    async fn request(&self, topic: &str, value: Value) -> Result<Value, PluginError> {
        let op = if topic == TASK {
            value["op"].as_str().unwrap()
        } else {
            topic
        };
        self.calls
            .borrow_mut()
            .push((op.to_string(), value.clone()));
        let (op, value) = if op == "request_call" {
            (value["topic"].as_str().unwrap(), &value["payload"])
        } else {
            (op, &value)
        };
        Ok(match op {
            TARGETS => json!({"targets":["agent:default"]}),
            OPEN => json!({"opened":true,"workspace_bound":true,"session_id":value["session_id"]}),
            EVENTS => {
                json!({"session_id":value["session_id"],"events":self.events.borrow().as_array().cloned().unwrap_or_default(),"pending_approvals":self.pending.borrow().as_array().cloned().unwrap_or_default()})
            }
            "request_start" => {
                self.outcome.replace(json!({"status":"running"}));
                json!({"status":"running"})
            }
            "request_poll" => self.outcome.borrow().clone(),
            "request_ack" => json!({"status":"acked"}),
            STEER => {
                json!({"session_id":value["session_id"],"run_id":value["run_id"],"steer_id":value["steer_id"],"revision":value["revision"],"digest":value["digest"],"status":"accepted","event_seq":7})
            }
            CANCEL => json!({"cancelled":true}),
            APPROVE => {
                self.pending.replace(json!([]));
                json!({"reason":"completed","turn":0})
            }
            _ => panic!("unexpected {op}"),
        })
    }
}

#[tokio::test]
async fn durable_launch_uses_private_guest_command_once_and_keeps_terminal_receipt() {
    let host = Mock::default();
    host.start().await;
    host.send("start", json!({"timeout_ms":200})).await.unwrap();
    assert!(host
        .send("start", json!({"message":"other"}))
        .await
        .is_err());
    assert_eq!(host.count("request_start"), 1);
    let args = host
        .calls
        .borrow()
        .iter()
        .find(|(m, _)| m == "request_start")
        .unwrap()
        .1
        .clone();
    assert_eq!(args["target_plugin_id"], PROVIDER);
    assert_eq!(args["topic"], SEND);
    assert_eq!(args["payload"]["private"], true);
    assert_eq!(args["payload"]["run_id"], RUN);
    assert_eq!(args["on_cancel"]["topic"], CANCEL);
    assert_eq!(
        args["on_cancel"]["payload"]["session_id"],
        args["payload"]["session_id"]
    );
    host.outcome.replace(json!({"status":"completed","reply":{"session_id":args["payload"]["session_id"],"reason":"completed","final_text":"reply"}}));
    let result = host.send("poll", json!({})).await.unwrap();
    assert_eq!(result["status"], "completed");
    assert_eq!(host.send("reconcile", json!({})).await.unwrap(), result);
    assert_eq!(
        host.send("ack", json!({})).await.unwrap()["status"],
        "acked"
    );
    assert_eq!(host.count("request_start"), 1);
    assert_eq!(host.count("request_ack"), 1);
    assert!(host.published.borrow().len() >= 2);
}

#[tokio::test]
async fn owner_and_run_are_fenced_before_discovery() {
    let host = Mock::default();
    let mut spoof = event(json!({"action":"list"}));
    spoof.source_plugin = "example.forged".into();
    assert!(handle(&host, spoof).await.is_err());
    assert!(host.send("start", json!({"principal":{}})).await.is_err());
    assert!(host.calls.borrow().is_empty());
    host.start().await;
    assert!(host
        .send(
            "cancel",
            json!({"run_id":"00000000-0000-0000-0000-000000000001"})
        )
        .await
        .is_err());
}

#[tokio::test]
async fn inline_approval_is_opaque_single_use_and_does_not_replace_the_turn() {
    let host = Mock::default();
    host.start().await;
    host.question();
    let approval = host.send("poll", json!({})).await.unwrap();
    assert_eq!(approval["status"], "waiting_approval");
    assert!(!approval.to_string().contains("private-call"));
    assert_eq!(
        host.send("poll", json!({})).await.unwrap()["approval_id"],
        approval["approval_id"]
    );
    let mut decision = json!({"approval_id":approval["approval_id"],"approved":true});
    assert!(host.send("approve", decision.clone()).await.is_err());
    decision["answer"] = json!("file A");
    host.send("approve", decision.clone()).await.unwrap();
    host.send("approve", decision.clone()).await.unwrap();
    decision["answer"] = json!("file B");
    assert!(host.send("approve", decision).await.is_err());
    let calls = host.calls.borrow();
    let approvals = calls
        .iter()
        .filter(|(_, v)| v["topic"] == APPROVE)
        .collect::<Vec<_>>();
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].1["payload"]["decision"], "answer");
    assert_eq!(host.count("request_start"), 1);
    assert!(host
        .ledger
        .borrow()
        .iter()
        .all(|row| !row.body.contains("private-call") && !row.body.contains("file A")));
}

#[tokio::test]
async fn cancel_is_not_a_terminal_receipt_and_missing_handles_never_resend() {
    let host = Mock::default();
    host.start().await;
    assert_ne!(
        host.send("cancel", json!({})).await.unwrap()["status"],
        "cancelled"
    );
    assert!(host
        .calls
        .borrow()
        .iter()
        .any(|(_, v)| v["topic"] == CANCEL));
    host.outcome.replace(json!({"status":"missing"}));
    let status = host.send("reconcile", json!({})).await.unwrap();
    assert_eq!(status["status"], "unknown");
    assert_eq!(host.count("request_start"), 1);
}

#[tokio::test]
async fn detached_prompts_continue_on_original_provider_and_ack_the_parent() {
    let host = Mock::default();
    host.start().await;
    host.question();
    host.outcome
        .replace(json!({"status":"completed","reply":{"reason":"awaiting_human"}}));
    let approval = host.send("poll", json!({})).await.unwrap();
    let decision =
        json!({"approval_id":approval["approval_id"],"approved":true,"answer":"old provider"});
    host.send("approve", decision.clone()).await.unwrap();
    host.send("approve", decision).await.unwrap();
    assert_eq!(host.count("request_ack"), 1);
    let calls = host.calls.borrow();
    let launches = calls
        .iter()
        .filter(|(op, _)| op == "request_start")
        .map(|v| &v.1)
        .collect::<Vec<_>>();
    assert_eq!(launches.len(), 2);
    assert_eq!(launches[1]["topic"], APPROVE);
    assert_eq!(launches[1]["parent_task_id"], launches[0]["task_id"]);
    assert_ne!(launches[1]["task_id"], launches[0]["task_id"]);
    assert!(launches[1]["payload"].get("message").is_none());
}

#[tokio::test]
async fn waiting_approval_emits_heartbeats_without_reissuing_the_challenge() {
    let host = Mock::default();
    host.start().await;
    host.question();
    let first = host.send("poll", json!({})).await.unwrap();
    host.time.set(6_000);
    let again = host.send("poll", json!({})).await.unwrap();
    assert_eq!(first, again);
    let notices = host.published.borrow();
    assert_eq!(notices.len(), 3);
    assert!(notices[2]["idempotency_key"]
        .as_str()
        .unwrap()
        .contains(":heartbeat:"));
    assert!(notices
        .iter()
        .all(|e| !e.to_string().contains("private-call")));
}

#[tokio::test]
async fn interrupted_or_replayed_input_is_never_sent_twice() {
    let host = Mock::default();
    host.start().await;
    host.outcome.replace(json!({"status":"missing"}));
    host.events.replace(json!([
        {"seq":0,"payload":{"type":"inbox_spliced","data":{"target":"next_turn","inserted":[{"source":{"kind":"user"},"message_id":RUN}]}}},
        {"seq":1,"payload":{"type":"assistant_message","data":{"content":[{"kind":"text","text":"recovered"}]}}},
        {"seq":2,"payload":{"type":"turn_end","data":{"reason":"completed"}}}
    ]));
    let receipt = host.send("reconcile", json!({})).await.unwrap();
    assert_eq!(receipt["text"], "recovered");
    assert_eq!(host.send("start", json!({})).await.unwrap(), receipt);
    assert_eq!(host.count("request_start"), 1);
}

#[tokio::test]
async fn cancellation_fences_a_concurrent_start_before_the_first_reservation() {
    let host = Mock::default();
    let stopped = host.send("cancel", json!({})).await.unwrap();
    assert_eq!(stopped["status"], "cancelled");
    assert_eq!(host.send("start", json!({})).await.unwrap(), stopped);
    assert_eq!(host.count("request_start"), 0);
}

#[tokio::test]
async fn legacy_receipts_remain_readable_without_dispatch_after_rollback() {
    let host = Mock::default();
    let sid = format!(
        "delegated-v1-{}",
        identifier(json!(["tenant", "user", "task", "agent:default"]))
    );
    let receipt = json!({"status":"completed","text":"from v2"});
    host.ledger.borrow_mut().push(AbiJournalEntry{category:"delegation".into(),item:sid,channel:String::new(),seq:1,
       body:json!({"run_id":RUN,"stage":"finished","digest":"old","launch":"old","receipt":receipt,"dispatch":{"prompt":"sent"}}).to_string()});
    assert_eq!(host.send("poll", json!({})).await.unwrap(), receipt);
    host.send("ack", json!({})).await.unwrap();
    assert!(host.ledger.borrow().last().unwrap().body.contains("prompt"));
    assert!(host.calls.borrow().is_empty());
}

#[tokio::test]
async fn steering_observes_the_original_terminal_turn_and_never_submits_on_poll() {
    let host = Mock::default();
    host.start().await;
    let steer = json!({"steer_id":"edit","run_id":RUN,"task_id":"task","target":"agent:default","revision":1,"digest":hash("extra")});
    let sent = host
        .send("steer_submit", json!({"steer":steer,"message":"extra"}))
        .await
        .unwrap();
    assert_eq!(sent["steer_status"], "accepted");
    let sid = host.ledger.borrow()[0].item.clone();
    host.outcome.replace(json!({"status":"completed","reply":{"session_id":sid,"reason":"completed","final_text":"settled"}}));
    let reply = host.send("poll", json!({"steer":steer})).await.unwrap();
    assert_eq!(reply["status"], "completed");
    assert_eq!(reply["text"], "settled");
    let calls = host.calls.borrow();
    assert_eq!(
        calls
            .iter()
            .filter(|(_, v)| v["payload"]["mode"] == "submit")
            .count(),
        1
    );
    assert!(calls
        .iter()
        .any(|(topic, v)| topic == STEER && v["mode"] == "query" && v.get("message").is_none()));
}

#[tokio::test]
async fn an_approval_cannot_be_reopened_by_changing_its_visible_details() {
    let host = Mock::default();
    host.start().await;
    host.question();
    host.events.replace(json!([{"seq":0,"payload":{"type":"tool_call","data":{"call_id":"private-call","name":"ask_user"}}}]));
    let challenge = host.send("poll", json!({})).await.unwrap();
    host.send(
        "approve",
        json!({"approval_id":challenge["approval_id"],"approved":false}),
    )
    .await
    .unwrap();
    host.question();
    host.pending.borrow_mut()[0]["reason"] = json!("Another choice?");
    let result = host.send("poll", json!({})).await.unwrap();
    assert_ne!(result["status"], "waiting_approval");
    assert!(host
        .ledger
        .borrow()
        .iter()
        .all(|row| !row.body.contains("private-call")));
}

#[tokio::test]
async fn a_corrupt_session_binding_is_never_used_for_control_calls() {
    let host = Mock::default();
    host.start().await;
    {
        let mut ledger = host.ledger.borrow_mut();
        let row = ledger.last_mut().unwrap();
        let mut body: Value = serde_json::from_str(&row.body).unwrap();
        body["session_digest"] = json!(hash("another"));
        row.body = body.to_string();
    }
    let calls = host.calls.borrow().len();
    assert!(host.send("cancel", json!({})).await.is_err());
    assert_eq!(host.calls.borrow().len(), calls);
}

#[tokio::test]
async fn an_untyped_pending_call_does_not_leave_the_agent_waiting() {
    let host = Mock::default();
    host.start().await;
    host.pending
        .replace(json!([{"kind":"tool_approval","tool_name":"ask_user","call_id":"bad"}]));
    let result = host.send("poll", json!({})).await.unwrap();
    assert_eq!(result["code"], "bot_missing_approval");
    assert!(host
        .calls
        .borrow()
        .iter()
        .any(|(_, v)| v["topic"] == CANCEL));
    assert!(!host
        .calls
        .borrow()
        .iter()
        .any(|(_, v)| v["topic"] == APPROVE));
}

#[tokio::test]
async fn discovery_and_poll_each_authenticate_with_one_scoped_journal_read() {
    let host = Mock::default();
    let reply = handle(&host, event(json!({"action": "list"})))
        .await
        .unwrap();
    assert_eq!(reply["targets"], json!(["agent:default"]));
    assert_eq!(host.journal_reads.get(), 1);
    host.start().await;
    let reads = host.journal_reads.get();
    host.send("poll", json!({})).await.unwrap();
    assert_eq!(host.journal_reads.get(), reads + 1);
}

#[tokio::test]
async fn revoked_authority_cannot_reopen_a_journaled_private_session() {
    let host = Mock::default();
    host.start().await;
    host.denied.set(true);
    let calls = host.calls.borrow().len();
    for action in ["poll", "approve", "list", "start", "reconcile"] {
        assert!(host.send(action, json!({})).await.is_err());
    }
    assert_eq!(host.calls.borrow().len(), calls);
}

#[tokio::test]
async fn approval_racing_a_poll_heartbeat_reloads_and_dispatches_once() {
    let host = Mock::default();
    host.start().await;
    host.question();
    let approval = host.send("poll", json!({})).await.unwrap();
    let decision =
        json!({"approval_id":approval["approval_id"],"approved":true,"answer":"same choice"});
    let mut heartbeat = host.ledger.borrow().last().unwrap().clone();
    let mut entry: Record = serde_json::from_str(&heartbeat.body).unwrap();
    entry.heartbeat_ms += 5_001;
    heartbeat.body = serde_json::to_string(&entry).unwrap();
    host.competing_write.replace(Some(heartbeat));
    host.send("approve", decision.clone()).await.unwrap();
    host.send("approve", decision).await.unwrap();
    let row: Record = serde_json::from_str(&host.ledger.borrow().last().unwrap().body).unwrap();
    assert_eq!(row.heartbeat_ms, entry.heartbeat_ms);
    assert_eq!(row.decisions.len(), 1);
    assert_eq!(
        host.calls
            .borrow()
            .iter()
            .filter(|(_, v)| v["topic"] == APPROVE)
            .count(),
        1
    );
}

#[tokio::test]
async fn poll_cannot_restore_a_challenge_over_a_concurrent_decision() {
    let host = Mock::default();
    host.start().await;
    host.question();
    let approval = host.send("poll", json!({})).await.unwrap();
    let mut resolved = host.ledger.borrow().last().unwrap().clone();
    let mut entry: Record = serde_json::from_str(&resolved.body).unwrap();
    entry.decisions.insert(
        entry.approval_id.take().unwrap(),
        "different decision".into(),
    );
    resolved.body = serde_json::to_string(&entry).unwrap();
    host.competing_write.replace(Some(resolved));
    host.time.set(5_100);
    assert_eq!(
        host.send("poll", json!({})).await.unwrap()["status"],
        "running"
    );
    let decision =
        json!({"approval_id":approval["approval_id"],"approved":true,"answer":"other choice"});
    assert!(host.send("approve", decision).await.is_err());
    assert!(!host
        .calls
        .borrow()
        .iter()
        .any(|(_, v)| v["topic"] == APPROVE));
}
