//! Each call advances a bounded number of ACP frames. The guest owns the
//! protocol machine, the signed endpoint policy and the delegation journal.
//! A live peer and its private checkpoint stay in the scoped transport.
use agistack_bot_bridge::{
    approval, approval_action, missing_approval, question, update, DEFAULT_TIMEOUT_MS, MAX_BYTES,
};
use agistack_plugin_sdk::{AbiJournalEntry, EventEnvelope, PluginError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use uuid::Uuid;

mod channels;
mod journal;
mod notices;
mod protocol;
#[cfg(test)]
mod tests;
#[cfg(all(target_arch = "wasm32", not(feature = "in-host")))]
mod wasm;

use journal::{Ledger, Record};
#[cfg(all(target_arch = "wasm32", not(feature = "in-host")))]
const DUPLEX: &str = "host.sandbox_duplex";
const CONTINUE: &str = "bot.acp.channel.v1";
const TOPIC: &str = "bot.acp.v1";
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
    async fn port(&self, value: Value) -> Reply;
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
    workspace: String,
    binding: String,
    files: Vec<Value>,
    allow_network: bool,
    approved: Option<bool>,
    approval_id: Option<String>,
    answer: Option<String>,
}

async fn handle(host: &impl BridgeHost, env: EventEnvelope) -> Reply {
    let internal = env.topic == CONTINUE && env.source_plugin == "agistack.bot-acp";
    if !(internal || (env.topic == TOPIC && env.source_plugin == "agistack.bot"))
        || env.tenant_id.trim().is_empty()
        || env.user_id.trim().is_empty()
        || env.payload.get("principal").is_some()
    {
        return Err(error("authenticated Bot delegation required"));
    }
    let mut payload = env.payload;
    let req: Request =
        serde_json::from_value(payload.clone()).map_err(|_| error("invalid delegation"))?;
    if req.action == "list" && !internal {
        host.authorized_revision().await?;
        return channels::list(host).await;
    }
    if req.task_id.is_empty()
        || req.task_id.len() > 256
        || !req.target.starts_with("acp:")
        || req.target.len() <= 4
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
    let mut db = Ledger::load(host, sid).await?;
    if let Some(previous) = &db.old {
        if previous.run_id != req.run_id {
            return Err(error("delegation run mismatch"));
        }
    }
    if internal && db.old.is_none() {
        return Err(error("delegation missing"));
    }
    if req.action == "start" {
        if req.message.trim().is_empty() {
            return Err(error("empty ACP prompt"));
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
            return db.start(&req, digest).await;
        }
    }
    if !matches!(
        req.action.as_str(),
        "poll" | "reconcile" | "start" | "cancel" | "approve" | "ack"
    ) {
        return Err(error("unknown delegation action"));
    }
    let mut record = match db.old.take() {
        Some(r) => r,
        None if matches!(req.action.as_str(), "poll" | "reconcile") => {
            return Ok(update("unknown", "Delegation unavailable"))
        }
        None if req.action == "cancel" => {
            // Fence an in-flight start even if it has not reserved its slot
            // yet. A late start observes this same user's terminal receipt.
            let mut row = Record::reserve(&req, String::new(), db.now, &db.sid);
            row.stopping = true;
            return db
                .finish(row, update("cancelled", "Cancelled before launch"))
                .await;
        }
        None if req.action == "ack" => return Ok(json!({"status":"acked","removed":false})),
        None => return Ok(update("unknown", "Delegation unavailable")),
    };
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
    if req.action == "approve" {
        record.decision_retry(&req)?;
    }
    if let Some(reply) = &record.receipt {
        return Ok(if reply["status"] == "waiting_intervention" {
            missing_approval()
        } else {
            reply.clone()
        });
    }
    if record.stage == "reserved" {
        if req.action == "cancel" {
            record.stopping = true;
            return db
                .finish(record, update("cancelled", "Cancelled before launch"))
                .await;
        }
        if record.created_ms > 0 && db.now.saturating_sub(record.created_ms) < 16_000 {
            return Ok(busy());
        }
    }
    db.resume(record, &req, payload).await
}

fn busy() -> Value {
    json!({"status":"running","accepted":false,"text":""})
}

impl<H: BridgeHost> Ledger<'_, H> {
    async fn finish(&mut self, mut row: Record, mut value: Value) -> Reply {
        if value["status"] == "unknown" && row.dispatch.is_object() {
            value["dispatch"] = row.dispatch.clone();
        }
        row.stage = "finished".into();
        row.receipt = Some(value.clone());
        row.approval_id = None;
        self.save(&row).await?;
        self.notify(&row, "terminal", &value).await;
        Ok(value)
    }
}
