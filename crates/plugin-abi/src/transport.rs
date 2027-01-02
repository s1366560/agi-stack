//! Serializable guest data. Host permissions, credentials and body streams never
//! cross this boundary. Caller metadata describes a request, not a grant.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Event sent by the Host. Never trust a guest to establish a caller identity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(
    test,
    ts(
        export,
        export_to = "../../../packages/plugin-contracts/src/generated/"
    )
)]
pub struct EventEnvelope {
    pub event_id: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub seq: u64,
    pub topic: String,
    pub source_plugin: String,
    pub tenant_id: String,
    pub user_id: String,
    #[serde(default)]
    pub caller_superadmin: bool,
    #[serde(default)]
    pub caller_role: String,
    #[serde(default)]
    pub caller_auth_method: String,
    pub trace_id: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub timestamp_ms: i64,
    #[cfg_attr(test, ts(type = "import('../json').Json"))]
    pub payload: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(
    test,
    ts(
        export,
        export_to = "../../../packages/plugin-contracts/src/generated/"
    )
)]
pub struct CallContext {
    pub tenant_id: String,
    pub user_id: String,
    pub role: String,
}

/// Guest invocation kind 1. The host supplies the authenticated caller.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(
    test,
    ts(
        export,
        export_to = "../../../packages/plugin-contracts/src/generated/"
    )
)]
pub struct ToolInput {
    pub tool: String,
    #[cfg_attr(test, ts(type = "import('../json').Json"))]
    pub args: Value,
    pub ctx: CallContext,
}

/// Guest invocation kind 4. Projection folds have no host operations.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(
    test,
    ts(
        export,
        export_to = "../../../packages/plugin-contracts/src/generated/"
    )
)]
pub struct ProjectionFoldInput {
    pub projection_id: String,
    #[cfg_attr(test, ts(type = "import('../json').Json"))]
    pub state: Value,
    #[cfg_attr(test, ts(type = "import('../json').Json"))]
    pub event: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(
    test,
    ts(
        export,
        export_to = "../../../packages/plugin-contracts/src/generated/"
    )
)]
pub struct PluginHttpRequest {
    pub method: String,
    pub plugin_id: String,
    pub relative_path: String,
    pub full_path: String,
    pub path_params: BTreeMap<String, String>,
    pub query: BTreeMap<String, String>,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
    pub principal: CallContext,
    pub trace_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(
    test,
    ts(
        export,
        export_to = "../../../packages/plugin-contracts/src/generated/"
    )
)]
pub struct PluginHttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl PluginHttpResponse {
    pub fn not_found() -> Self {
        Self {
            status: 404,
            headers: BTreeMap::new(),
            body: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(
    test,
    ts(
        export,
        export_to = "../../../packages/plugin-contracts/src/generated/"
    )
)]
pub struct PluginError {
    pub code: String,
    pub message: String,
}

impl PluginError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn not_implemented(operation: &str) -> Self {
        Self::new(
            "not_implemented",
            format!("unsupported operation: {operation}"),
        )
    }
}

impl std::fmt::Display for PluginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for PluginError {}

/// Unprivileged journal entry wire DTO for standalone Wasm/process guests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbiJournalEntry {
    pub category: String,
    pub seq: i64,
    pub channel: String,
    pub item: String,
    pub body: String,
}

/// Snapshot head returned by `journal_load`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbiJournalLoad {
    /// Opt in only when the host advertises channel-conditional appends.
    #[serde(default)]
    pub channel_compare: bool,
    pub revision: i64,
    pub body: String,
}

/// Unprivileged page query accepted by `journal_page`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbiJournalPageQuery {
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub second_category: Option<String>,
    #[serde(default)]
    pub channel: String,
    #[serde(default)]
    pub item: String,
    #[serde(default)]
    pub after: i64,
    #[serde(default)]
    pub through: i64,
    #[serde(default)]
    pub reverse: bool,
    pub limit: i64,
}

/// Unprivileged CAS batch accepted by `journal_compare_and_append`.
/// Host constructs privileged fields (`policy_admission`, `publication`) from
/// verified mount metadata when `admit_policy` is requested.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbiJournalAppendBatch {
    pub expected_revision: i64,
    /// Compare the latest sequence of the first entry's category and channel.
    /// Allows advancing the revision across unrelated writes to the same
    /// journal. The body must be unchanged and every entry on that channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_channel_seq: Option<i64>,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub append: Vec<AbiJournalEntry>,
    #[serde(default)]
    pub trim: Vec<(String, String, i64)>,
    #[serde(default)]
    pub admit_policy: bool,
    #[serde(default)]
    pub expires_at_ms: Option<i64>,
}

/// Result returned by `journal_compare_and_append`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbiJournalAppendResult {
    pub committed: bool,
    /// The actual allocated sequence for a channel-conditional append.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committed_revision: Option<i64>,
}

/// Read-only Host runtime identity returned by `host_runtime_info`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbiHostRuntimeInfo {
    pub profile: String,
    pub shared_scheduling: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub entropy_hex: String,
}

/// Request passed to `eval_pinned_policy` to invoke a pure zero-import policy
/// evaluation against the current or retained previous signed artifact.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbiEvalPinnedPolicyRequest {
    pub artifact: String,
    pub op: String,
    #[serde(default)]
    pub input: Value,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn invocation_inputs_preserve_guest_json_keys() {
        let tool = json!({
            "tool": "echo",
            "args": { "message": "test" },
            "ctx": { "tenant_id": "t", "user_id": "u", "role": "member" }
        });
        let input: ToolInput = serde_json::from_value(tool.clone()).unwrap();
        assert_eq!(serde_json::to_value(input).unwrap(), tool);
        let fold = json!({
            "projection_id": "counter",
            "state": { "count": 0 },
            "event": { "step": 2 }
        });
        let input: ProjectionFoldInput = serde_json::from_value(fold.clone()).unwrap();
        assert_eq!(serde_json::to_value(input).unwrap(), fold);
    }
}

#[cfg(test)]
#[test]
fn event_bindings_use_json_numbers_and_a_portable_payload() {
    use ts_rs::TS;
    let declaration = EventEnvelope::decl();
    assert!(declaration.contains("seq: number"));
    assert!(declaration.contains("timestamp_ms: number"));
    assert!(declaration.contains("payload: import('../json').Json"));
}
