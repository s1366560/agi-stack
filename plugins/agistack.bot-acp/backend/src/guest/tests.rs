use super::*;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

#[derive(Default)]
struct Mock {
    now: Cell<i64>,
    denied: Cell<bool>,
    rows: RefCell<Vec<AbiJournalEntry>>,
    requests: RefCell<Vec<Value>>,
    input: RefCell<VecDeque<Value>>,
    active: Cell<bool>,
    scratch: RefCell<Value>,
    sent: RefCell<Vec<Value>>,
    notices: RefCell<Vec<Value>>,
    lose_ack: Cell<bool>,
}

fn event(payload: Value) -> EventEnvelope {
    serde_json::from_value(json!({"event_id":"id","trace_id":"trace","seq":1,"topic":TOPIC,
        "source_plugin":"agistack.bot","tenant_id":"tenant","user_id":"user","timestamp_ms":100,"payload":payload})).unwrap()
}

impl Mock {
    async fn call(&self, action: &str, extra: Value) -> Reply {
        let mut payload = json!({"action":action,"task_id":"t","target":"acp:test","conversation_id":"c",
            "run_id":"0194ff28-ea98-47e5-8274-77c31d98f4a0"});
        if action == "start" {
            payload["message"] = json!("hello");
            payload["binding"] = json!("local");
        }
        payload
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        handle(self, event(payload)).await
    }
    fn push(&self, mut frame: Value) {
        frame["jsonrpc"] = json!("2.0");
        self.input.borrow_mut().push_back(frame);
    }
    fn initialize(&self, agent: &str) {
        self.push(json!({"id":1,"result":{"protocolVersion":1,"agentInfo":{"name":agent}}}));
        self.push(json!({"id":2,"result":{"sessionId":"private-session"}}));
    }
    fn ask(&self) {
        self.push(json!({"method":"session/request_permission","id":"peer-call","params":{"sessionId":"private-session",
            "toolCall":{"title":"Check file"},"options":[{"kind":"allow_always","optionId":"unsafe"},
                {"kind":"allow_once","optionId":"once"},{"kind":"reject_once","optionId":"deny"}]}}));
    }
    fn replies(&self) -> Vec<Value> {
        self.sent
            .borrow()
            .iter()
            .filter(|f| f["id"] == "peer-call")
            .cloned()
            .collect()
    }
}

impl BridgeHost for Mock {
    async fn now(&self) -> Result<i64, PluginError> {
        Ok(100 + self.now.get())
    }
    async fn authorized_revision(&self) -> Result<i64, PluginError> {
        if self.denied.get() {
            return Err(error("revoked"));
        }
        Ok(self.rows.borrow().len() as i64)
    }
    async fn latest(
        &self,
        key: &str,
        through: i64,
    ) -> Result<Option<AbiJournalEntry>, PluginError> {
        Ok(self
            .rows
            .borrow()
            .iter()
            .rev()
            .find(|r| r.item == key && r.seq <= through)
            .cloned())
    }
    async fn append(&self, expected: i64, row: AbiJournalEntry) -> Result<bool, PluginError> {
        let mut rows = self.rows.borrow_mut();
        if rows.len() as i64 != expected {
            return Ok(false);
        }
        rows.push(row);
        Ok(true)
    }
    async fn publish(&self, body: Value) {
        self.notices.borrow_mut().push(body)
    }
    async fn port(&self, v: Value) -> Reply {
        self.requests.borrow_mut().push(v.clone());
        Ok(match v["op"].as_str().unwrap() {
            "list" => {
                json!({"endpoints":[{"name":"test","binding":"local","available":true,"timeout_ms":15000,
                "allow_network":false,"workspace":"changes","transport":"local_stdio"}]})
            }
            "open" => {
                assert!(!self.active.replace(true));
                json!({"handle":"opaque","status":"opened","cwd":"/work","lease":"one"})
            }
            "read" => match self.input.borrow_mut().pop_front() {
                Some(frame) => json!({"status":"frame","line":frame.to_string()}),
                None => json!({"status":"pending"}),
            },
            "send" => {
                let frame: Value = serde_json::from_str(v["line"].as_str().unwrap()).unwrap();
                self.sent.borrow_mut().push(frame);
                if self.lose_ack.replace(false) {
                    return Err(error("lost send acknowledgement"));
                }
                json!({"status":"sent"})
            }
            "resume" if !self.active.get() => json!({"status":"missing"}),
            "resume" => json!({"status":"local","state":self.scratch.take(),"lease":"two"}),
            "checkpoint" => {
                self.scratch.replace(v["state"].clone());
                json!({"status":"saved"})
            }
            "close" => {
                self.active.set(false);
                json!({"status":"closed","files":[{"path":"answer","content":"answer","version":"v"}]})
            }
            other => panic!("unexpected {other}"),
        })
    }
}

#[tokio::test]
async fn a_private_peer_gets_one_prompt_and_only_one_ephemeral_decision() {
    let h = Mock::default();
    h.initialize("peer");
    h.ask();
    let pending = h.call("start", json!({})).await.unwrap();
    assert_eq!(pending["status"], "waiting_approval");
    assert_eq!(h.sent.borrow()[2]["method"], "session/prompt");
    assert_eq!(h.call("start", json!({})).await.unwrap(), pending);
    let answer = json!({"approval_id":pending["approval_id"],"approved":true});
    assert_eq!(
        h.call("approve", answer.clone()).await.unwrap()["status"],
        "running"
    );
    h.call("approve", answer.clone()).await.unwrap();
    assert_eq!(h.replies().len(), 1);
    assert_eq!(h.replies()[0]["result"]["outcome"]["optionId"], "once");
    assert!(h
        .call(
            "approve",
            json!({"approval_id":pending["approval_id"],"approved":false})
        )
        .await
        .is_err());
    h.push(json!({"id":3,"result":{"stopReason":"end_turn","text":"done"}}));
    let done = h.call("poll", json!({})).await.unwrap();
    assert_eq!(done["text"], "done");
    assert_eq!(h.call("approve", answer).await.unwrap(), done);
    assert!(!h.active.get());
    assert!(h
        .rows
        .borrow()
        .iter()
        .all(|r| !r.body.contains("private-session") && !r.body.contains("peer-call")));
}

#[tokio::test]
async fn a_lost_authorization_or_a_lost_write_cannot_trigger_a_replay() {
    let h = Mock::default();
    h.initialize("peer");
    h.ask();
    let pending = h.call("start", json!({})).await.unwrap();
    let action = json!({"approval_id":pending["approval_id"],"approved":true});
    h.denied.set(true);
    assert!(h.call("approve", action.clone()).await.is_err());
    assert!(h.call("list", json!({})).await.is_err());
    assert!(h.replies().is_empty());
    h.denied.set(false);
    h.lose_ack.set(true);
    let lost = h.call("approve", action.clone()).await.unwrap();
    assert_eq!(lost["status"], "unknown");
    assert_eq!(lost["dispatch"]["decision"], "sending");
    assert_eq!(h.call("approve", action).await.unwrap(), lost);
    assert_eq!(h.replies().len(), 1);
}

#[tokio::test]
async fn peer_loss_or_restart_never_redelivers_the_prompt() {
    let h = Mock::default();
    h.initialize("peer");
    h.call("start", json!({})).await.unwrap();
    h.active.set(false);
    let receipt = h.call("reconcile", json!({})).await.unwrap();
    assert_eq!(receipt["status"], "unknown");
    assert_eq!(receipt["dispatch"]["prompt"], "sent");
    assert_eq!(h.call("start", json!({})).await.unwrap(), receipt);
    assert_eq!(h.sent.borrow().len(), 3);
}

fn typed() -> Value {
    json!({"method":"session/update","params":{"sessionId":"private-session","update":{
        "sessionUpdate":"approval_required","callId":"private-ask","kind":"ask_user",
        "toolName":"ask_user","reason":"Which file?"}}})
}

#[tokio::test]
async fn typed_inline_acknowledgement_and_a_paused_turn_have_distinct_completion_ids() {
    for paused in [false, true] {
        let h = Mock::default();
        h.initialize("agistack-host");
        h.push(typed());
        h.push(typed());
        if paused {
            h.push(json!({"id":3,"result":{"stopReason":"awaiting_human"}}));
        }
        let card = h.call("start", json!({})).await.unwrap();
        assert_eq!(card["approval_kind"], "question");
        let answer =
            json!({"approval_id":card["approval_id"],"approved":true,"answer":"private-file"});
        h.call("approve", answer.clone()).await.unwrap();
        assert_eq!(h.sent.borrow()[3]["params"]["decision"], "answer");
        assert_eq!(h.sent.borrow()[3]["params"]["text"], "private-file");
        if !paused {
            h.push(json!({"id":4,"result":{"turn":0,"stopReason":"completed"}}));
            assert_eq!(
                h.call("poll", json!({})).await.unwrap()["status"],
                "running"
            );
        }
        h.push(json!({"id":if paused{4}else{3},"result":{"stopReason":"completed","text":"done"}}));
        let receipt = h.call("poll", json!({})).await.unwrap();
        assert_eq!(receipt["status"], "completed");
        assert_eq!(h.call("approve", answer).await.unwrap(), receipt);
        assert_eq!(h.sent.borrow().len(), 4);
        assert!(h
            .rows
            .borrow()
            .iter()
            .all(|row| !row.body.contains("private-ask") && !row.body.contains("private-file")));
    }
}

#[tokio::test]
async fn cancellation_requires_peer_proof_and_never_collects_changes() {
    for race in ["cancelled", "end_turn", "disconnected"] {
        let h = Mock::default();
        h.initialize("peer");
        h.ask();
        h.call("start", json!({"workspace":"changes"}))
            .await
            .unwrap();
        if race != "disconnected" {
            h.push(json!({"id":3,"result":{"stopReason":race,"text":"done"}}));
        }
        let receipt = h.call("cancel", json!({})).await.unwrap();
        assert_eq!(
            receipt["status"],
            match race {
                "cancelled" => "cancelled",
                "end_turn" => "completed",
                _ => "unknown",
            }
        );
        assert_eq!(h.replies()[0]["result"]["outcome"]["outcome"], "cancelled");
        assert_eq!(h.sent.borrow().last().unwrap()["method"], "session/cancel");
        assert_eq!(h.requests.borrow().last().unwrap()["collect"], false);
        assert!(receipt["changes"].is_null());
        assert_eq!(h.call("cancel", json!({})).await.unwrap(), receipt);
    }
}

#[tokio::test]
async fn credentials_are_bound_to_the_current_endpoint_and_files_are_collected_only_on_success() {
    let h = Mock::default();
    for extra in [
        json!({"binding":"stale"}),
        json!({"allow_network":true}),
        json!({"files":[{"path":"foo"}]}),
        json!({"workspace":"all"}),
    ] {
        assert!(h.call("start", extra).await.is_err());
    }
    assert!(!h.active.get());
    assert!(h.rows.borrow().is_empty());
    h.initialize("peer");
    h.push(json!({"id":3,"result":{"stopReason":"end_turn","text":"complete"}}));
    let receipt = h
        .call(
            "start",
            json!({"workspace":"changes","files":[{"path":"a","content":"sensitive-input"}]}),
        )
        .await
        .unwrap();
    assert_eq!(receipt["changes"][0]["path"], "answer");
    assert_eq!(h.requests.borrow().last().unwrap()["collect"], true);
    assert!(h
        .rows
        .borrow()
        .iter()
        .all(|row| !row.body.contains("sensitive-input")));
    assert_eq!(h.call("ack", json!({})).await.unwrap()["removed"], true);
    assert_eq!(h.call("ack", json!({})).await.unwrap()["removed"], false);
}

#[tokio::test]
async fn unrelated_callers_ambiguous_options_and_mismatched_runs_are_rejected() {
    let h = Mock::default();
    for (topic, source) in [
        (TOPIC, "untrusted"),
        (CONTINUE, "agistack.bot"),
        (CONTINUE, "agistack.bot-acp"),
    ] {
        let mut env = event(json!({"action":"list"}));
        env.topic = topic.into();
        env.source_plugin = source.into();
        assert!(handle(&h, env).await.is_err());
    }
    assert!(h.requests.borrow().is_empty());
    assert!(h.call("list", json!({"principal":{}})).await.is_err());
    h.initialize("peer");
    h.ask();
    h.input.borrow_mut().back_mut().unwrap()["params"]["options"][0]["optionId"] = json!("once");
    let card = h.call("start", json!({})).await.unwrap();
    assert!(h
        .call(
            "cancel",
            json!({"run_id":"0194ff28-ea98-47e5-8274-77c31d98f4a1"})
        )
        .await
        .is_err());
    h.call(
        "approve",
        json!({"approval_id":card["approval_id"],"approved":true}),
    )
    .await
    .unwrap();
    assert_eq!(h.replies()[0]["result"]["outcome"]["outcome"], "cancelled");
}

#[tokio::test]
async fn cursor_diagnostics_never_become_success_or_an_intermediate_message() {
    let h = Mock::default();
    h.initialize("peer");
    h.input.borrow_mut().front_mut().unwrap()["result"]["authMethods"] =
        json!([{"id":"cursor_login"}]);
    for text in ["Upgrade your plan ", "to continue"] {
        h.push(json!({"method":"session/update","params":{"sessionId":"private-session",
            "update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}}}));
    }
    h.push(json!({"id":3,"result":{"stopReason":"end_turn"}}));
    let receipt = h.call("start", json!({})).await.unwrap();
    assert_eq!(receipt["status"], "failed");
    assert!(!json!(h.notices.borrow().as_slice())
        .to_string()
        .contains("Upgrade your plan"));
}
