//! A delegation receipt may cross multiple coordinators. Keep the source
//! separate from each wrapper failure, without copying free-form Agent data.
use super::*;

dto!(BotSourceFailure {
    pub stage: String,
    pub code: String,
    #[ts(optional)] pub tool: Option<String>,
    #[ts(optional)] pub diagnostic_id: Option<String>,
    #[ts(optional)] pub step: Option<u32>,
    #[ts(optional)] pub completed_calls: Option<u32>,
    pub partial: bool,
    pub retryable: bool,
});

impl BotSourceFailure {
    pub fn from_receipt(value: &serde_json::Value) -> Option<Self> {
        serde_json::from_value::<Self>(value.get("source_failure")?.clone())
            .ok()?
            .sanitized()
    }

    pub fn sanitized(mut self) -> Option<Self> {
        let valid = match self.stage.as_str() {
            "model" => matches!(
                self.code.as_str(),
                "PROVIDER_FAILURE"
                    | "SSRF_DENIED"
                    | "QUOTA_EXCEEDED"
                    | "FIRST_TOKEN_TIMEOUT"
                    | "STREAM_IDLE_TIMEOUT"
                    | "STREAM_INTERRUPTED"
                    | "PARTIAL_RESPONSE"
                    | "INVALID_STREAM"
                    | "INCOMPLETE_TOOL_CALL"
                    | "OUTPUT_LIMIT"
                    | "ABORTED"
                    | "INSUFFICIENT_QUOTA"
                    | "RATE_LIMITED"
                    | "AUTH_ERROR"
                    | "EMPTY_RESPONSE"
                    | "CONTEXT_WINDOW_EXCEEDED"
                    | "IMAGE_OFFLOAD_REQUIRED"
                    | "TLS_FAILED"
                    | "CONNECT_FAILED"
                    | "TRANSPORT_FAILED"
                    | "MODEL_REFUSAL"
                    | "UNCLASSIFIED"
            ),
            "tool" => matches!(
                self.code.as_str(),
                "EXECUTION_FAILED"
                    | "TOOL_OUTCOME_UNKNOWN"
                    | "TOOL_FAILED"
                    | "TOOL_TIMEOUT"
                    | "PTC_TIMEOUT"
                    | "PTC_FUEL_EXHAUSTED"
                    | "PERMISSION_DENIED"
                    | "CUA_APP_CONSENT_REQUIRED"
                    | "CUA_ACCESSIBILITY_REQUIRED"
                    | "CUA_SCREEN_RECORDING_REQUIRED"
                    | "OPENSKY_ACCESSIBILITY_REQUIRED"
                    | "OPENSKY_SCREEN_RECORDING_REQUIRED"
            ),
            "delivery" => matches!(
                self.code.as_str(),
                "DELIVERY_BLOCKED" | "DELIVERY_PARTIAL" | "DELIVERY_UNVERIFIED"
            ),
            _ => false,
        };
        if !valid {
            return None;
        }
        self.tool = self.tool.filter(|tool| {
            self.stage == "tool"
                && matches!(
                    tool.as_str(),
                    "web_fetch"
                        | "run_code"
                        | "bash"
                        | "read"
                        | "edit"
                        | "write"
                        | "apply_patch"
                        | "read_large_result"
                        | "grep"
                        | "glob"
                        | "list"
                        | "screenshot"
                )
        });
        self.diagnostic_id = self.diagnostic_id.filter(|id| {
            [("LLM-", 24), ("NET-", 16)].iter().any(|(prefix, len)| {
                id.strip_prefix(prefix).is_some_and(|hex| {
                    hex.len() == *len && hex.bytes().all(|b| b.is_ascii_hexdigit())
                })
            })
        });
        Some(self)
    }
}

#[test]
fn private_arguments_and_unrecognized_identifiers_stay_private() {
    let mut value = serde_json::json!({"source_failure":{"stage":"model","code":"OUTPUT_LIMIT",
        "tool":"private-path","diagnostic_id":"LLM-private-key","reason":"raw payload"}});
    let source = BotSourceFailure::from_receipt(&value).unwrap();
    assert_eq!(source.diagnostic_id, None);
    assert_eq!(source.tool, None);
    assert!(!serde_json::to_string(&source)
        .unwrap()
        .contains("raw payload"));
    value["source_failure"]["code"] = "UNRECOGNIZED_PRIVATE_KEY".into();
    assert!(BotSourceFailure::from_receipt(&value).is_none());
}
