//! The target is assigned by the execution service. No caller or grant is accepted in a request.
use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub enum AutomationStatus {
    Running,
    Pausing,
    Paused,
    Unconfirmed,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct AutomationRequest {
    pub target_id: String,
    pub expected_revision: u32,
    pub operation_id: String,
    pub pause: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, TS)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct AutomationReceipt {
    pub target_id: String,
    pub revision: u32,
    pub operation_id: Option<String>,
    pub status: AutomationStatus,
    pub can_control: bool,
    pub blocked_by_other: bool,
    pub manual: bool,
}

/// A task ID alone cannot authorize operating on a child or its descendants.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub enum TeamAction {
    Inspect,
    Cancel,
    Retry,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct TeamActionRequest {
    pub session_id: String,
    pub task_id: String,
    #[ts(type = "number")]
    pub revision: u64,
    pub owner_id: String,
    pub action: TeamAction,
    pub expected_attempt: Option<String>,
    pub expected_descendants: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize, TS)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct TeamActionReceipt {
    pub session_id: String,
    pub task_id: String,
    #[ts(type = "number")]
    pub revision: u64,
    pub owner_id: String,
    pub attempt_id: String,
    pub status: crate::recovery::OperationStatus,
    pub can_cancel: bool,
    pub can_retry: bool,
    pub descendants: u32,
}
