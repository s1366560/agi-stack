//! Reuse the journal category, item keys and stages of the v2 adapter. Older
//! readers ignore the additional cursor, ticket and decision commitments.
use super::*;

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
pub(super) struct Record {
    /// Keep fields written by older receipts when acknowledging them.
    #[serde(flatten)]
    pub extensions: BTreeMap<String, Value>,
    pub stage: String,
    pub digest: String,
    pub launch: String,
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt: Option<Value>,
    pub decision_digest: Option<String>,
    pub decisions: BTreeMap<String, String>,
    pub reviewed_calls: std::collections::BTreeSet<String>,
    pub ticket: String,
    pub stopping: bool,
    pub created_ms: i64,
    pub deadline_ms: i64,
    pub dispatched_ms: i64,
    pub heartbeat_ms: i64,
    pub tracker: activity::Tracker,
    pub approval_id: Option<String>,
    pub target: String,
    pub task_id: String,
    pub conversation_id: String,
    pub root_task_id: String,
    pub parent_task_id: Option<String>,
}

impl Record {
    pub fn reserve(req: &Request, digest: String, now: i64, sid: &str) -> Self {
        let timeout = req
            .timeout_ms
            .unwrap_or(DEFAULT_TIMEOUT_MS)
            .clamp(1, 3_600_000);
        Self {
            stage: "reserved".into(),
            launch: identifier(json!([sid, req.run_id, digest])),
            digest,
            run_id: req.run_id.clone(),
            created_ms: now,
            deadline_ms: now.saturating_add(timeout as i64),
            heartbeat_ms: now,
            target: req.target.clone(),
            task_id: req.task_id.clone(),
            conversation_id: req.conversation_id.clone(),
            root_task_id: req.root_task_id.clone(),
            parent_task_id: req.parent_task_id.clone(),
            ..Default::default()
        }
    }
    pub fn decision_retry(&self, req: &Request) -> Result<bool, PluginError> {
        let id = req
            .approval_id
            .as_deref()
            .ok_or_else(|| error("missing approval ID"))?;
        let decision = Self::decision(req)?;
        if let Some(digest) = self.decisions.get(id) {
            return if digest == &decision {
                Ok(true)
            } else {
                Err(error("conflicting approval"))
            };
        }
        if self.approval_id.as_deref() != Some(id) || self.stopping {
            return Err(error("approval not pending"));
        }
        Ok(false)
    }
    pub fn decision(req: &Request) -> Result<String, PluginError> {
        let approved = req
            .approved
            .ok_or_else(|| error("missing approval decision"))?;
        Ok(hash(
            json!([
                req.approval_id,
                approved,
                req.answer.as_deref().unwrap_or("")
            ])
            .to_string(),
        ))
    }
}

pub(super) struct Ledger<'a, H> {
    pub host: &'a H,
    pub now: i64,
    pub sid: String,
    pub seq: i64,
    pub old: Option<Record>,
    revision: i64,
    pub conflict: bool,
}
impl<'a, H: BridgeHost> Ledger<'a, H> {
    pub async fn load(host: &'a H, sid: String) -> Result<Self, PluginError> {
        let (revision, entry) = host.load(&sid).await?;
        let seq = entry.as_ref().map_or(0, |e| e.seq);
        let old: Option<Record> = entry
            .map(|e| serde_json::from_str(&e.body))
            .transpose()
            .map_err(|_| error("invalid delegation receipt"))?;
        if old
            .as_ref()
            .and_then(|row| row.session_digest.as_ref())
            .is_some_and(|digest| digest != &hash(&sid))
        {
            return Err(error("private session binding mismatch"));
        }
        Ok(Self {
            host,
            sid,
            revision,
            conflict: false,
            seq,
            old,
            now: host.now().await?,
        })
    }

    pub async fn save(&mut self, row: &Record) -> Result<(), PluginError> {
        let body = serde_json::to_string(row).map_err(|_| error("invalid delegation record"))?;
        for _ in 0..16 {
            let seq = self
                .revision
                .checked_add(1)
                .ok_or_else(|| error("delegation journal exhausted"))?;
            let entry = AbiJournalEntry {
                category: "delegation".into(),
                seq,
                channel: row.decision_digest.clone().unwrap_or_default(),
                item: self.sid.clone(),
                body: body.clone(),
            };
            if self.host.append(self.revision, entry).await? {
                self.seq = seq;
                self.revision = seq;
                return Ok(());
            }
            let (revision, other) = self.host.load(&self.sid).await?;
            // Rebase across unrelated tasks only. A competing cancellation,
            // decision or launch must be observed by a fresh invocation.
            if other.as_ref().map_or(0, |entry| entry.seq) != self.seq {
                self.conflict = true;
                return Err(error("delegation changed concurrently"));
            }
            self.revision = revision;
        }
        Err(error("delegation journal busy"))
    }
}
