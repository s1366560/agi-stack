//! Sidebar sections, privacy archives, server-derived inbox, and batch model DTOs.
use super::*;

dto!(BotSection {
    pub id: String,
    pub name: String,
    pub collapsed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub color: Option<String>,
    pub order: i32,
});

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(
    export,
    export_to = "../../../plugins/agistack.bot/contracts/src/generated/"
)]
pub enum BotSectionAction {
    #[default]
    Create,
    Rename,
    Recolor,
    Collapse,
    Reorder,
    Dissolve,
}

dto!(BotSectionCommand {
    pub action: BotSectionAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub collapsed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub order: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub section_ids: Option<Vec<String>>,
});

dto!(BotPrivateArchive {
    pub bot_id: String,
    pub bot_name: String,
    pub workspace: String,
    #[ts(type = "number")]
    pub archived_at: i64,
});

#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, TS,
)]
#[serde(rename_all = "snake_case")]
#[ts(
    export,
    export_to = "../../../plugins/agistack.bot/contracts/src/generated/"
)]
pub enum BotInboxGroup {
    #[default]
    Decide,
    Fix,
    Suggest,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(
    export,
    export_to = "../../../plugins/agistack.bot/contracts/src/generated/"
)]
pub enum BotInboxKind {
    Approval,
    Question,
    WorkspaceChoice,
    PolicyBlock,
    GoalWaiting,
    Failed,
    MissingModel,
    RoomPaused,
    MemoryProposal,
    #[default]
    #[serde(other)]
    Unknown,
}

dto!(BotInboxItem {
    pub id: String,
    pub group: BotInboxGroup,
    pub kind: BotInboxKind,
    pub ref_id: String,
    pub conversation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub room_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub task_id: Option<String>,
    pub title: String,
    pub summary: String,
    #[ts(type = "number")]
    pub created_at: i64,
});

dto!(BotInbox {
    pub count: u32,
    pub decide_count: u32,
    pub fix_count: u32,
    pub suggest_count: u32,
    pub items: Vec<BotInboxItem>,
});

dto!(BotBatchModelRequest {
    pub bot_ids: Vec<String>,
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reasoning: Option<String>,
});

dto!(BotBatchModelItemResult {
    pub bot_id: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub error: Option<String>,
});

dto!(BotBatchModelResult {
    pub updated: u32,
    pub failed: u32,
    pub results: Vec<BotBatchModelItemResult>,
});

// Versioned targets intentionally have no legacy bot_ids. Older hosts reject
// these requests as empty instead of interpreting absent model fields as resets.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, TS)]
#[ts(
    export,
    export_to = "../../../plugins/agistack.bot/contracts/src/generated/"
)]
#[serde(deny_unknown_fields)]
pub struct BotBatchModelTarget {
    pub bot_id: String,
    pub version: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, TS)]
#[ts(
    export,
    export_to = "../../../plugins/agistack.bot/contracts/src/generated/"
)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[serde(deny_unknown_fields)]
pub enum BotBatchModelSelection {
    Keep,
    Default,
    Set { provider: String, model: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, TS)]
#[ts(
    export,
    export_to = "../../../plugins/agistack.bot/contracts/src/generated/"
)]
#[serde(deny_unknown_fields)]
pub struct BotBatchModelPatch {
    pub targets: Vec<BotBatchModelTarget>,
    pub selection: BotBatchModelSelection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reasoning: Option<String>,
}
