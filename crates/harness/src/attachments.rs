//! Local content-addressed attachment port (zero S3/MinIO), authoritative
//! `LocalImageOffloadAuthority` for Stage-1/Stage-2 compaction, and
//! `SessionQueryTools` (`session_search` over FTS5).

use std::sync::Arc;

use agistack_core::agent::image_offload::ImageOffloadAuthority;
use agistack_core::agent::session::SessionPersistencePort;
use agistack_core::ports::{CoreError, CoreResult, ToolHost};
use agistack_core::tool_definition::ToolDefinition;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::json;

pub use crate::composite_tools::{capture_expected, provide_capture};

pub const SESSION_SEARCH_TOOL: &str = "session_search";

/// Remote snapshots use the same confinement as guest workspace reads, even
/// when the native workspace tools have a broader sandbox execution grant.
pub fn confined_delivery_path(raw: &str) -> agistack_runtime::RuntimeResult<String> {
    agistack_runtime::sanitize_confined_workspace_path("agistack.tools-workspace", raw, false)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentMeta {
    pub id: String,
    pub session_id: String,
    pub filename: String,
    pub mime_type: String,
    pub byte_size: u64,
    pub sha256: String,
    pub created_at_ms: i64,
}

/// Host port backed by strictly local content-addressed storage (`data_dir/blobs/` + SQLite).
pub trait AttachmentStorePort: Send + Sync {
    fn save_bytes(
        &self,
        session_id: &str,
        filename: &str,
        mime_type: &str,
        bytes: &[u8],
    ) -> CoreResult<AttachmentMeta>;

    /// Persist attachment bytes attributed to an explicit authoritative `tenant_id`
    /// (enforcing `StorageBytes` quota in Cloud PostgreSQL+S3 deployments).
    fn save_bytes_for_tenant(
        &self,
        _tenant_id: &str,
        session_id: &str,
        filename: &str,
        mime_type: &str,
        bytes: &[u8],
    ) -> CoreResult<AttachmentMeta> {
        self.save_bytes(session_id, filename, mime_type, bytes)
    }

    fn get_meta(&self, id: &str) -> CoreResult<Option<AttachmentMeta>>;

    fn get_meta_for_tenant(
        &self,
        _tenant_id: &str,
        id: &str,
    ) -> CoreResult<Option<AttachmentMeta>> {
        self.get_meta(id)
    }

    fn read_bytes(&self, id: &str) -> CoreResult<Option<(AttachmentMeta, Vec<u8>)>>;

    fn read_bytes_for_tenant(
        &self,
        _tenant_id: &str,
        id: &str,
    ) -> CoreResult<Option<(AttachmentMeta, Vec<u8>)>> {
        self.read_bytes(id)
    }

    fn list_for_session(&self, session_id: &str) -> CoreResult<Vec<AttachmentMeta>>;

    fn list_for_session_for_tenant(
        &self,
        _tenant_id: &str,
        session_id: &str,
    ) -> CoreResult<Vec<AttachmentMeta>> {
        self.list_for_session(session_id)
    }

    fn exists_for_session(&self, session_id: &str, media_id: &str) -> CoreResult<bool>;

    fn exists_for_session_for_tenant(
        &self,
        _tenant_id: &str,
        session_id: &str,
        media_id: &str,
    ) -> CoreResult<bool> {
        self.exists_for_session(session_id, media_id)
    }
}

/// Real `ImageOffloadAuthority` validating local content-addressed blobs before
/// `CompactionSeam` offloads historical image blocks from model context.
pub struct LocalImageOffloadAuthority {
    store: Arc<dyn AttachmentStorePort>,
    tenant_id: Option<String>,
}

impl LocalImageOffloadAuthority {
    pub fn new(store: Arc<dyn AttachmentStorePort>) -> Self {
        Self {
            store,
            tenant_id: None,
        }
    }

    pub fn for_tenant(store: Arc<dyn AttachmentStorePort>, tenant_id: impl Into<String>) -> Self {
        let raw = tenant_id.into();
        let normalized = if raw.trim().is_empty() {
            "default".to_string()
        } else {
            raw.trim().to_string()
        };
        Self {
            store,
            tenant_id: Some(normalized),
        }
    }
}

#[async_trait]
impl ImageOffloadAuthority for LocalImageOffloadAuthority {
    async fn permits(
        &self,
        session_id: &str,
        _generation: &str,
        media_id: &str,
    ) -> CoreResult<bool> {
        if let Some(tid) = &self.tenant_id {
            self.store
                .exists_for_session_for_tenant(tid, session_id, media_id)
        } else {
            self.store.exists_for_session(session_id, media_id)
        }
    }
}

/// Exposes `session_search` so agents can query past sessions via SQLite FTS5.
pub struct SessionQueryTools {
    persistence: Arc<dyn SessionPersistencePort>,
    tenant_id: Option<String>,
}

impl SessionQueryTools {
    pub fn new(persistence: Arc<dyn SessionPersistencePort>) -> Self {
        Self {
            persistence,
            tenant_id: None,
        }
    }

    pub fn for_tenant(
        persistence: Arc<dyn SessionPersistencePort>,
        tenant_id: impl Into<String>,
    ) -> Self {
        let raw = tenant_id.into();
        let normalized = if raw.trim().is_empty() {
            "default".to_string()
        } else {
            raw.trim().to_string()
        };
        Self {
            persistence,
            tenant_id: Some(normalized),
        }
    }
}

#[async_trait]
impl ToolHost for SessionQueryTools {
    fn list_tools(&self) -> Vec<String> {
        vec![SESSION_SEARCH_TOOL.into()]
    }

    fn tool_definition(&self, name: &str) -> Option<ToolDefinition> {
        (name == SESSION_SEARCH_TOOL).then(|| {
            ToolDefinition::new(
                SESSION_SEARCH_TOOL,
                "Search across all persisted sessions using full-text search to recall past decisions and fixes.",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["query"],
                    "properties": {
                        "query": { "type": "string", "minLength": 1 },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 50 }
                    }
                }),
            )
        })
    }

    fn tool_risk(&self, name: &str) -> agistack_core::agent::tool_pipeline::ToolRiskMetadata {
        if name == SESSION_SEARCH_TOOL {
            agistack_core::agent::tool_pipeline::ToolRiskMetadata::read_only()
        } else {
            agistack_core::agent::tool_pipeline::ToolRiskMetadata::fail_closed()
        }
    }

    async fn call(&self, tool: &str, input_json: &str) -> CoreResult<String> {
        if tool != SESSION_SEARCH_TOOL {
            return Err(CoreError::Tool(format!(
                "unknown session query tool: {tool}"
            )));
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            query: String,
            #[serde(default)]
            limit: Option<usize>,
        }
        let args: Args = serde_json::from_str(input_json)
            .map_err(|e| CoreError::Tool(format!("invalid session_search args: {e}")))?;
        let limit = args.limit.unwrap_or(10).clamp(1, 50);
        let hits = if let Some(tid) = &self.tenant_id {
            self.persistence
                .search_sessions_for_tenant(&args.query, tid, limit)
                .await?
        } else {
            self.persistence.search_sessions(&args.query, limit).await?
        };
        let rows: Vec<_> = hits
            .into_iter()
            .map(|(session_id, seq, snippet)| {
                json!({
                    "session_id": session_id,
                    "seq": seq,
                    "snippet": snippet,
                })
            })
            .collect();
        Ok(json!({ "query": args.query, "count": rows.len(), "hits": rows }).to_string())
    }
}

/// Compact references for non-GUI clients. The current turn can contain several
/// cards. Old turns and failed tool invocations must never be shown as its work.
pub async fn turn_deliverables(
    runtime: &crate::HarnessRuntime,
    sid: &str,
    turn: u32,
) -> CoreResult<Vec<serde_json::Value>> {
    use agistack_core::agent::session::SessionEventPayload;
    use agistack_deliverables_contracts::PRESENT_DELIVERABLE_TOOL;
    let snapshot = runtime.snapshot(sid).await?;
    let mut remaining: std::collections::BTreeSet<_> = snapshot
        .tool_cards
        .iter()
        .filter(|card| card.turn == turn && !card.is_error && card.name == PRESENT_DELIVERABLE_TOOL)
        .map(|card| (card.step, card.call_id.clone()))
        .collect();
    let mut end = snapshot.event_count as u64;
    let mut refs = Vec::new();
    while end > 0 && !remaining.is_empty() {
        let start = end.saturating_sub(128);
        let page = runtime.load_events_range(sid, start, Some(end)).await?;
        for ev in page.iter().rev() {
            if let SessionEventPayload::ToolResult {
                turn: t,
                step,
                call_id,
                is_error: false,
                content,
                error: None,
                ..
            } = &ev.payload
            {
                if *t == turn && remaining.remove(&(*step, call_id.clone())) {
                    refs.extend(receipt_reference(sid, content));
                }
            }
        }
        end = start;
    }
    refs.reverse();
    Ok(refs)
}

fn receipt_reference(
    sid: &str,
    content: &[agistack_core::agent::session::ContentBlock],
) -> Option<serde_json::Value> {
    let [agistack_core::agent::session::ContentBlock::Text { text }] = content else {
        return None;
    };
    let item: agistack_deliverables_contracts::DeliverableDto = serde_json::from_str(text).ok()?;
    if item.session_id != sid || item.id.is_empty() {
        return None;
    }
    Some(json!({
        "session_id": sid, "id": item.id, "title": item.title, "kind": item.kind,
        "path": item.path, "attachment_id": item.attachment.map(|file| file.id),
    }))
}

#[test]
fn console_references_never_repeat_bodies_or_cross_sessions() {
    use agistack_core::agent::session::ContentBlock;
    let content = [ContentBlock::Text {
        text: json!({"id":"deliv-42","title":"Research",
        "session_id":"one","content":"private","path":"out.md","kind":"report","created_at_ms":0})
        .to_string(),
    }];
    assert!(receipt_reference("two", &content).is_none());
    let row = receipt_reference("one", &content).unwrap();
    assert_eq!(row["id"], "deliv-42");
    assert_eq!(row["path"], "out.md");
    assert!(row.get("content").is_none());
}
