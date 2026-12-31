//! Public contracts for agistack.deliverables.
use serde::{Deserialize, Serialize};

pub const DELIVERABLES_PLUGIN_ID: &str = "agistack.deliverables";
pub const PRESENT_DELIVERABLE_TOOL: &str = "present_deliverable";

/// A snapshot in the owning session's existing attachment store. It is never
/// a public download URL, a filesystem grant, or the current working copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
pub struct DeliverableAttachment {
    pub id: String,
    pub filename: String,
    pub mime_type: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub byte_size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
pub struct DeliverableDto {
    pub id: String,
    pub session_id: String,
    pub title: String,
    pub kind: String,
    pub content: String,
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub attachment: Option<DeliverableAttachment>,
    #[cfg_attr(test, ts(type = "number"))]
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
pub struct DeliverablePage {
    pub items: Vec<DeliverableDto>,
    pub next_cursor: Option<usize>,
    // Absent on forward pages, including releases without reverse paging.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub newest: Option<bool>,
}

#[test]
fn legacy_cards_do_not_gain_a_synthetic_file() {
    let old = serde_json::json!({"id":"legacy","session_id":"s","title":"Report",
        "kind":"file_ref","content":"Notes","path":"report.docx","created_at_ms":5});
    let card: DeliverableDto = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(card.attachment, None);
    assert_eq!(serde_json::to_value(card).unwrap(), old);
}
