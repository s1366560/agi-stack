//! Public, redacted recovery data. Actions are hints, never authorization.
use serde::{Deserialize, Serialize};
use ts_rs::TS;

macro_rules! vocabulary {
    ($name:ident { $($item:ident),+ $(,)? }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
        #[serde(rename_all = "snake_case")]
        #[ts(export, export_to = "../../../packages/plugin-contracts/src/generated/")]
        pub enum $name { $($item),+ }
    }
}
vocabulary!(FailureDomain {
    Model,
    Transport,
    Tool,
    Workspace,
    Coordination,
    Storage,
    Authentication,
    Permission,
    Configuration,
    Plugin,
    Client
});
vocabulary!(FailureSeverity {
    Info,
    Warning,
    Error
});
vocabulary!(EffectStatus {
    None,
    Applied,
    Unknown
});
vocabulary!(RecoveryAction {
    RetrySafe,
    Reconcile,
    Resume,
    ConfirmRetry,
    OpenSettings,
    Reauthenticate,
    CopyDiagnostic
});
vocabulary!(OperationStatus {
    Accepted,
    Running,
    Completed,
    Failed,
    Cancelled,
    Unknown,
    Rejected,
    NotFound,
    Pending,
    Cancelling,
    AwaitingUser
});

vocabulary!(DesktopScope { View, Control });
vocabulary!(DesktopSystemPermission {
    Accessibility,
    ScreenRecording
});
vocabulary!(DesktopReviewState {
    Request,
    System,
    Waiting,
    Allowed,
    Declined,
    Unavailable,
    Revoked,
    CleanupRequired,
    Paused
});
vocabulary!(DesktopReviewAction {
    Allow,
    Decline,
    RequestSystem,
    CancelAuto,
    Downgrade,
    Revoke
});

/// Only the local user can decide. The target comes from the bound tool result.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct DesktopReviewRequest {
    pub session_id: String,
    pub request_id: String,
    #[ts(type = "number")]
    pub expected_revision: u64,
    pub permission_revision: String,
    pub action: DesktopReviewAction,
}

/// Authenticated, read-only projection. Never store native handles or input in a receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct DesktopReview {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub launch_if_needed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub system_permission: Option<DesktopSystemPermission>,
    pub application_id: String,
    pub application_name: String,
    pub access: DesktopScope,
    pub granted: Option<DesktopScope>,
    pub state: DesktopReviewState,
    pub revision: String,
}

/// A read-only action reference. Display text, placement and navigation stay with
/// the host. The opaque id is returned only to the current owning plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct PendingNoticeDto {
    pub id: String,
    pub reason: String,
    #[ts(type = "number")]
    pub revision: u64,
    #[ts(type = "number")]
    pub sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub view_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub created_at_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct PendingNoticePageDto {
    pub items: Vec<PendingNoticeDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct FailureInfo {
    pub code: String,
    // Preserve the retired machine code when reading an older operation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub original_code: Option<String>,
    pub domain: FailureDomain,
    pub severity: FailureSeverity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub operation_id: Option<String>,
    pub diagnostic_id: String,
    pub effect: EffectStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub retry_after_ms: Option<u64>,
    #[serde(deserialize_with = "read_actions")]
    pub actions: Vec<RecoveryAction>,
}

// FailureInfo is embedded in durable receipts and Bot snapshots. Ignore only
// retired actions on read, keeping the remaining wire vocabulary strict.
fn read_actions<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<RecoveryAction>, D::Error> {
    Vec::<String>::deserialize(deserializer)?
        .into_iter()
        .filter(|s| {
            !matches!(
                s.as_str(),
                "review_evidence"
                    | "stop_tracking"
                    | "guide"
                    | "end_task"
                    | "reassess"
                    | "skip_once"
            )
        })
        .map(|s| RecoveryAction::deserialize(serde::de::value::StringDeserializer::new(s)))
        .collect()
}

impl FailureInfo {
    /// Only for pre-turn admission failures, before any model or tool ran.
    /// Reusing an operation ID still returns its original receipt.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn model_unavailable() -> Self {
        use RecoveryAction::*;
        Self {
            effect: EffectStatus::None,
            actions: vec![OpenSettings, RetrySafe, CopyDiagnostic],
            ..Self::new(FailureDomain::Model, "MODEL_UNAVAILABLE")
        }
    }

    /// Accept machine codes only. Raw provider responses and errors must never
    /// become the diagnostic payload, including on an unclassified failure.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn new(domain: FailureDomain, code: &str) -> Self {
        Self::with_diagnostic_id(domain, code, uuid::Uuid::new_v4())
    }

    /// A guest can derive a fresh ID from Host entropy while using the same
    /// public code filtering and recovery actions as native callers.
    pub fn with_diagnostic_id(
        domain: FailureDomain,
        code: &str,
        diagnostic_id: uuid::Uuid,
    ) -> Self {
        use RecoveryAction::*;
        let code = if (1..=64).contains(&code.len())
            && code
                .bytes()
                .all(|x| x.is_ascii_uppercase() || x.is_ascii_digit() || x == b'_')
        {
            code
        } else {
            "UNCLASSIFIED"
        };
        let updating = domain == FailureDomain::Plugin && code == "PLUGIN_UPDATING";
        let mut actions = match (domain, code) {
            _ if updating => vec![RetrySafe],
            (FailureDomain::Authentication, _) => vec![Reauthenticate],
            (FailureDomain::Configuration, _)
            | (
                FailureDomain::Model,
                "SSRF_DENIED"
                | "NETWORK_DENIED"
                | "INSUFFICIENT_QUOTA"
                | "AUTH_ERROR"
                | "MODEL_NETWORK"
                | "MODEL_POLICY_UNAVAILABLE",
            ) => vec![OpenSettings],
            (
                FailureDomain::Model,
                "STREAM_INTERRUPTED"
                | "STREAM_IDLE_TIMEOUT"
                | "FIRST_TOKEN_TIMEOUT"
                | "OUTPUT_LIMIT"
                | "INCOMPLETE_TOOL_CALL"
                | "INVALID_STREAM",
            ) => vec![ConfirmRetry],
            (FailureDomain::Permission, _) => vec![],
            _ => vec![Reconcile],
        };
        actions.push(CopyDiagnostic);
        Self {
            code: code.into(),
            original_code: None,
            domain,
            severity: FailureSeverity::Error,
            operation_id: None,
            diagnostic_id: diagnostic_id.to_string(),
            effect: if updating {
                EffectStatus::None
            } else {
                EffectStatus::Unknown
            },
            retry_after_ms: updating.then_some(1000),
            actions,
        }
    }

    pub fn operation(mut self, id: impl Into<String>) -> Self {
        self.operation_id = Some(id.into());
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct OperationReceipt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub desktop_review: Option<DesktopReview>,
    pub operation_id: String,
    pub status: OperationStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub successor_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub failure: Option<FailureInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub session_created_at_ms: Option<u64>,
}

impl OperationReceipt {
    pub fn new(operation_id: impl Into<String>, status: OperationStatus) -> Self {
        Self {
            desktop_review: None,
            operation_id: operation_id.into(),
            status,
            session_id: None,
            message_id: None,
            request_id: None,
            task_id: None,
            successor_id: None,
            revision: None,
            failure: None,
            session_created_at_ms: None,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct AgentResumeRequest {
    pub session_id: String,
    pub request_id: String,
    #[ts(type = "number")]
    pub expected_revision: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_receipts_drop_only_retired_actions_and_fields() {
        let mut row =
            serde_json::to_value(OperationReceipt::new("legacy", OperationStatus::Unknown))
                .unwrap();
        row["failure"] = serde_json::json!(FailureInfo::new(
            FailureDomain::Tool,
            "TOOL_OUTCOME_UNKNOWN"
        ));
        row["failure"]["actions"] = serde_json::json!([
            "review_evidence",
            "copy_diagnostic",
            "stop_tracking",
            "guide",
            "end_task",
            "reassess",
            "skip_once"
        ]);
        row["tool_review"] = serde_json::json!({"call_id":"c"});
        row["tool_reviews"] = serde_json::json!([]);
        let receipt: OperationReceipt = serde_json::from_value(row.clone()).unwrap();
        let current = serde_json::json!(receipt);
        assert_eq!(
            current["failure"]["actions"],
            serde_json::json!(["copy_diagnostic"])
        );
        assert!(current.get("tool_review").is_none() && current.get("tool_reviews").is_none());
        row["failure"]["actions"] = serde_json::json!(["invalid_action"]);
        assert!(serde_json::from_value::<OperationReceipt>(row).is_err());
    }
    #[test]
    fn raw_failure_never_becomes_a_code_or_an_automatic_retry() {
        let info = FailureInfo::new(FailureDomain::Model, "unexpected body: confidential");
        assert_eq!(info.code, "UNCLASSIFIED");
        assert_eq!(info.effect, EffectStatus::Unknown);
        assert!(!info.actions.contains(&RecoveryAction::RetrySafe));
        assert!(!serde_json::to_string(&info)
            .unwrap()
            .contains("confidential"));
        assert!(!FailureInfo::new(FailureDomain::Permission, "DENIED")
            .actions
            .contains(&RecoveryAction::ConfirmRetry));
    }
}
