//! Standalone Bot Protocol v1. Every invocation is short lived. The journal
//! owns durable decisions and the Host owns the single pending Agent future.
use crate::turn::{
    activity, command_source, failure, replay_for_run, APPROVE, CANCEL, EVENTS, OPEN, PROVIDER,
    SEND, STEER, TARGETS,
};
use agistack_bot_bridge::{
    approval, approval_action, missing_approval, protocol::AgentSteer, question, update,
    DEFAULT_TIMEOUT_MS, MAX_BYTES,
};
use agistack_plugin_sdk::{AbiJournalEntry, EventEnvelope, PluginError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use uuid::Uuid;

mod actions;
mod journal;
mod notices;
#[cfg(test)]
mod tests;
#[cfg(all(target_arch = "wasm32", not(feature = "in-host")))]
mod wasm;

use journal::{Ledger, Record};
const TASK: &str = "host.task";
const TOPIC: &str = "bot.agent.v1";
type Reply = Result<Value, PluginError>;

fn error(reason: &str) -> PluginError {
    PluginError::new("delegation", reason)
}
fn hash(bytes: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn identifier(value: Value) -> String {
    Uuid::new_v5(&Uuid::NAMESPACE_OID, value.to_string().as_bytes()).to_string()
}

trait BridgeHost {
    // A journal read checks the source, provider, live permission and the
    // execution's authenticated principal. Reuse that exact revision for CAS.
    async fn authorized_revision(&self) -> Result<i64, PluginError>;
    async fn now(&self) -> Result<i64, PluginError>;
    async fn latest(&self, key: &str, through: i64)
        -> Result<Option<AbiJournalEntry>, PluginError>;
    async fn load(&self, key: &str) -> Result<(i64, Option<AbiJournalEntry>), PluginError> {
        let revision = self.authorized_revision().await?;
        let row = if revision == 0 {
            None
        } else {
            self.latest(key, revision).await?
        };
        Ok((revision, row))
    }
    async fn append(&self, expected: i64, row: AbiJournalEntry) -> Result<bool, PluginError>;
    async fn request(&self, topic: &str, value: Value) -> Reply;
    async fn publish(&self, body: Value);
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Request {
    action: String,
    target: String,
    task_id: String,
    conversation_id: String,
    root_task_id: String,
    parent_task_id: Option<String>,
    run_id: Option<String>,
    message: String,
    timeout_ms: Option<u64>,
    workspace_binding: Option<Value>,
    approved: Option<bool>,
    approval_id: Option<String>,
    answer: Option<String>,
    steer: Option<AgentSteer>,
}

async fn handle(host: &impl BridgeHost, env: EventEnvelope) -> Reply {
    if env.topic != TOPIC
        || env.source_plugin != "agistack.bot"
        || env.tenant_id.trim().is_empty()
        || env.user_id.trim().is_empty()
        || env.payload.get("principal").is_some()
    {
        return Err(error("authenticated Bot delegation required"));
    }
    let mut payload = env.payload;
    let req: Request =
        serde_json::from_value(payload.clone()).map_err(|_| error("invalid delegation"))?;
    if req.action == "list" {
        host.authorized_revision().await?;
        let targets = host
            .request(TARGETS, json!({}))
            .await
            .ok()
            .and_then(|v| serde_json::from_value::<Vec<String>>(v["targets"].clone()).ok())
            .unwrap_or_default();
        return Ok(json!({"status":"completed","text":"","targets":targets}));
    }
    if req.task_id.is_empty()
        || req.task_id.len() > 256
        || !req.target.starts_with("agent:")
        || req.target.len() > 256
        || req.message.len() > MAX_BYTES
        || req.answer.as_ref().is_some_and(|v| v.len() > MAX_BYTES)
        || req
            .run_id
            .as_deref()
            .is_some_and(|v| Uuid::parse_str(v).is_err())
    {
        return Err(error("invalid task, run, target or message"));
    }
    // Stable across restarts and migration from the native adapter.
    let sid = format!(
        "delegated-v1-{}",
        identifier(json!([env.tenant_id, env.user_id, req.task_id, req.target]))
    );
    // Heartbeats and human decisions share a session revision. Never merge
    // stale rows or retry host errors. On a local CAS race, reauthorize, read
    // the winning row, and check the run and decision before any dispatch.
    let retryable = req.steer.is_none()
        && matches!(
            req.action.as_str(),
            "poll" | "reconcile" | "approve" | "ack"
        );
    let mut retries = if retryable { 3 } else { 0 };
    loop {
        let mut db = Ledger::load(host, sid.clone()).await?;
        let result = act(&mut db, &req, &mut payload).await;
        if !db.conflict || retries == 0 {
            return result;
        }
        retries -= 1;
    }
}

async fn act(db: &mut Ledger<'_, impl BridgeHost>, req: &Request, payload: &mut Value) -> Reply {
    if let Some(previous) = &db.old {
        if previous.run_id != req.run_id {
            return Err(error("delegation run mismatch"));
        }
    }
    if req.action == "start" {
        let command = crate::policy::process(
            "bridge.prepare",
            json!({"target":req.target,"message":req.message}),
        )
        .map_err(error)?;
        let preset = req
            .target
            .strip_prefix("agent:")
            .filter(|p| *p != "default");
        if command["preset_id"] != json!(preset)
            || command["message"]
                .as_str()
                .is_none_or(|v| v.trim().is_empty() || v.len() > MAX_BYTES)
        {
            return Err(error("invalid private Agent command"));
        }
        payload
            .as_object_mut()
            .ok_or_else(|| error("missing request"))?
            .remove("timeout_ms");
        let digest = hash(payload.to_string());
        if let Some(old) = &db.old {
            if old.digest != digest && !(old.stopping && old.digest.is_empty()) {
                return Err(error("delegation launch conflict"));
            }
        } else {
            return db.start(req, digest, command).await;
        }
    }
    if !matches!(
        req.action.as_str(),
        "poll" | "reconcile" | "start" | "cancel" | "approve" | "ack" | "steer_submit"
    ) {
        return Err(error("unknown delegation action"));
    }
    let mut record = match db.old.take() {
        Some(r) => r,
        None if matches!(req.action.as_str(), "poll" | "reconcile") => {
            return Ok(db.recover(req.run_id.as_deref()).await)
        }
        None if req.action == "cancel" => {
            // Fence an in-flight start even if it has not reserved its slot
            // yet. A late start observes this same user's terminal receipt.
            let mut row = Record::reserve(req, String::new(), db.now, &db.sid);
            row.stopping = true;
            return db
                .finish(row, update("cancelled", "Cancelled before launch"))
                .await;
        }
        None if req.action == "ack" => return Ok(json!({"status":"acked","removed":false})),
        None => return Ok(update("unknown", "Delegation unavailable")),
    };
    if let Some(steer) = &req.steer {
        return db.steer(record, req, steer).await;
    }
    if req.action == "steer_submit" {
        return Err(error("missing steering descriptor"));
    }
    if req.action == "ack" {
        if record.stage == "finished" {
            record.stage = "acked".into();
            db.save(&record).await?;
            return Ok(json!({"status":"acked","removed":true}));
        }
        if record.stage != "acked" {
            return Err(error("no terminal delegation receipt"));
        }
        return Ok(json!({"status":"acked","removed":false}));
    }
    let retry = if req.action == "approve" {
        record.decision_retry(req)?
    } else {
        false
    };
    if let Some(reply) = record.receipt.as_ref() {
        return Ok(reply.clone());
    }
    if record.stage == "reserved" {
        if req.action == "cancel" {
            return db
                .finish(record, update("cancelled", "Cancelled before launch"))
                .await;
        }
        if record.created_ms > 0 && db.now.saturating_sub(record.created_ms) < 16_000 {
            return Ok(json!({"status":"running","accepted":false,"text":""}));
        }
        return Ok(
            json!({"status":"unknown","code":"orphaned","side_effects_possible":false,"text":"No launch receipt"}),
        );
    }
    if record.ticket.is_empty() {
        return Ok(db.recover(req.run_id.as_deref()).await);
    }
    if req.action == "cancel" {
        record.stopping = true;
        db.save(&record).await?;
        let _ = db.control(&record, CANCEL, db.private()).await;
    }
    db.poll(record, (req.action == "approve" && !retry).then_some(req))
        .await
}

impl<H: BridgeHost> Ledger<'_, H> {
    fn private(&self) -> Value {
        json!({"private":true,"session_id":self.sid})
    }

    async fn start(&mut self, req: &Request, digest: String, command: Value) -> Reply {
        let row = Record::reserve(req, digest, self.now, &self.sid);
        self.save(&row).await?;
        let targets = self
            .host
            .request(TARGETS, json!({"resolve":req.target}))
            .await;
        if !targets.is_ok_and(|v| {
            v["targets"]
                .as_array()
                .is_some_and(|t| t.contains(&json!(req.target)))
        }) {
            return self
                .finish(
                    row,
                    update("failed", "Agent or selected preset unavailable"),
                )
                .await;
        }
        let mut open = json!({"session_id":self.sid});
        if let Some(selection) = &req.workspace_binding {
            open["workspace_binding"] = selection.clone()
        }
        let opened = self.host.request(OPEN, open).await;
        if !opened.is_ok_and(|v| {
            v["session_id"] == self.sid
                && v["opened"] == true
                && (req.workspace_binding.is_none() || v["workspace_bound"] == true)
        }) {
            return self
                .finish(row, update("failed", "Private Agent session unavailable"))
                .await;
        }
        let snapshot = self.host.request(EVENTS, self.private()).await;
        let Some(events) = snapshot
            .as_ref()
            .ok()
            .filter(|v| v["session_id"] == self.sid)
            .and_then(|s| s["events"].as_array())
        else {
            return self
                .finish(row, update("unknown", "Private history unavailable"))
                .await;
        };
        if !events.is_empty() {
            let recovered = replay_for_run(events, row.run_id.as_deref());
            return self.finish(row, recovered).await;
        }
        let mut payload = self.private();
        payload["run_id"] = json!(row.run_id);
        payload["message"] = command["message"].clone();
        payload["preset_id"] = command["preset_id"].clone();
        self.dispatch(row, SEND, payload).await
    }

    async fn dispatch(&mut self, mut row: Record, topic: &str, payload: Value) -> Reply {
        let parent = std::mem::take(&mut row.ticket);
        let now = self.host.now().await?;
        let timeout = row.deadline_ms.saturating_sub(now);
        if timeout < 100 {
            return self
                .finish(row, update("unknown", "Agent request expired"))
                .await;
        }
        row.ticket = identifier(json!([
            self.sid,
            row.run_id,
            row.launch,
            row.decision_digest
        ]));
        row.stage = "session".into();
        row.session_digest = Some(hash(&self.sid));
        row.dispatched_ms = now;
        self.save(&row).await?;
        let mut request = json!({"op":"request_start","task_id":row.ticket,"target_plugin_id":PROVIDER,
            "topic":topic,"payload":payload,"timeout_ms":timeout,
            "on_cancel":{"topic":CANCEL,"payload":self.private()}});
        if !parent.is_empty() {
            request["parent_task_id"] = json!(parent);
        }
        let result = self.host.request(TASK, request).await;
        if result.is_ok_and(|v| v["status"] == "running") {
            if !parent.is_empty() {
                self.ack(&parent).await;
            }
            // Cancellation may race host admission between our dispatch CAS
            // and the Host registering the ticket. Recheck before publishing.
            let current = Ledger::load(self.host, self.sid.clone()).await?;
            if let Some(latest) = current.old.filter(|v| v.stopping) {
                let _ = self.control(&row, CANCEL, self.private()).await;
                return Ok(latest
                    .receipt
                    .unwrap_or_else(|| update("running", "Stopping delegation")));
            }
            if parent.is_empty() {
                self.notify(&row, "accepted", &Value::Null).await;
            }
            return Ok(update("running", ""));
        }
        // An interrupted RPC cannot prove the command did not cross the boundary.
        // Only observe the recorded ticket on retry. Never send a second turn.
        Ok(json!({"status":"running","accepted":false,"text":""}))
    }

    async fn control(&self, row: &Record, topic: &str, payload: Value) -> Reply {
        self.bound_call(&row.ticket, topic, payload).await
    }

    async fn bound_call(&self, ticket: &str, topic: &str, payload: Value) -> Reply {
        self.host
            .request(
                TASK,
                json!({"op":"request_call","task_id":ticket,"topic":topic,"payload":payload}),
            )
            .await
    }

    async fn ack(&self, task: &str) {
        let _ = self
            .host
            .request(TASK, json!({"op":"request_ack","task_id":task}))
            .await;
    }

    async fn finish(&mut self, mut row: Record, reply: Value) -> Reply {
        row.stage = "finished".into();
        row.receipt = Some(reply.clone());
        self.save(&row).await?;
        if !row.ticket.is_empty() {
            self.ack(&row.ticket).await;
        }
        self.notify(&row, "terminal", &reply).await;
        Ok(reply)
    }

    async fn recover(&self, run: Option<&str>) -> Value {
        if let Ok(snapshot) = self.host.request(EVENTS, self.private()).await {
            if let Some(events) = snapshot["events"]
                .as_array()
                .filter(|_| snapshot["session_id"] == self.sid)
            {
                return replay_for_run(events, run);
            }
        }
        update("unknown", "Agent history unavailable")
    }
}
