//! Structured session cards with authorized access to workspace review.
pub use agistack_deliverables_contracts::{
    DeliverableDto as DeliverableItem, DELIVERABLES_PLUGIN_ID, PRESENT_DELIVERABLE_TOOL,
};

mod guest;
mod remote_fs;

#[cfg(feature = "in-host")]
mod native;
#[cfg(feature = "in-host")]
mod review;
#[cfg(feature = "in-host")]
mod service;
#[cfg(feature = "in-host")]
pub use guest::DeliverablesWasmFactory;
#[cfg(feature = "in-host")]
pub use native::{DeliverablesFactory, DeliverablesPlugin};
#[cfg(feature = "in-host")]
pub use review::FixedWorkspaceReview;
#[cfg(feature = "in-host")]
pub use service::{DeliverableStore, DeliverablesService, DeliverablesTools};

mod page;

/// Keep the receipt below the normal tool spill threshold. Never truncate JSON
/// or guess the identifier from the last session item when reopening a turn.
fn receipt(item: &DeliverableItem) -> String {
    const INLINE: usize = 30 * 1024;
    let mut output = serde_json::json!(item);
    let full = output.to_string();
    if full.len() <= INLINE {
        return full;
    }
    output["content"] = serde_json::json!("");
    output["content_truncated"] = serde_json::json!(true);
    if output.to_string().len() > INLINE {
        output["title"] = serde_json::json!(item.title.chars().take(240).collect::<String>());
        output["kind"] = serde_json::json!(item.kind.chars().take(64).collect::<String>());
        output["path"] = serde_json::Value::Null;
    }
    output.to_string()
}

#[test]
fn spilled_body_keeps_a_parseable_identity_without_mutating_the_card() {
    let item = DeliverableItem {
        id: "deliv-legacy".into(),
        session_id: "session".into(),
        title: "Report".into(),
        kind: "report".into(),
        content: "报告".repeat(16000),
        path: None,
        attachment: None,
        created_at_ms: 1,
    };
    let response = receipt(&item);
    assert!(response.len() < 32 * 1024);
    let parsed: DeliverableItem = serde_json::from_str(&response).unwrap();
    assert_eq!(parsed.id, item.id);
    assert_eq!(parsed.session_id, item.session_id);
    assert!(parsed.content.is_empty());
    assert_eq!(item.content.len(), 96000);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&response).unwrap()["content_truncated"],
        true
    );
}
