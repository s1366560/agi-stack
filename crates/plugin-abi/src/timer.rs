//! Portable wire DTOs for Host-managed durable timers (`wasm_abi:timer:v1`).
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Plugin permission required to call `timer_*` Host operations.
pub const TIMER_CAPABILITY: &str = "timer:self";

/// Maximum concurrently armed timers per `(plugin, tenant, user)` owner.
pub const MAX_TIMERS_PER_OWNER: usize = 64;

/// Maximum serialized JSON payload size (in bytes) attached to a timer.
pub const MAX_TIMER_PAYLOAD_BYTES: usize = 4096;

/// Request accepted by `timer_arm`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbiTimerArmRequest {
    pub timer_id: String,
    pub fire_at_ms: i64,
    pub callback_topic: String,
    #[serde(default)]
    pub payload: Value,
    #[serde(default)]
    pub session_id: Option<String>,
}

/// Armed timer metadata returned by `timer_list`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AbiTimerEntry {
    pub timer_id: String,
    pub fire_at_ms: i64,
    pub callback_topic: String,
    pub payload: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Request accepted by `timer_cancel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbiTimerCancelRequest {
    pub timer_id: String,
}

/// Request accepted by `timer_cancel_by_session`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbiTimerCancelBySessionRequest {
    pub session_id: String,
}

/// Structured reply returned by a plugin's timer callback handler.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum AbiTimerCallbackAction {
    Disarm,
    Reschedule {
        next_fire_at_ms: i64,
        #[serde(default)]
        payload: Option<Value>,
    },
}
