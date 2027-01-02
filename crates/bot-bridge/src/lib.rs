//! Shared Bot Protocol response and approval semantics. Wasm clients do not
//! link the Tokio workers, native transport, or host kernel.
#[cfg(feature = "in-host")]
mod runtime;
pub use agistack_bot_protocol as protocol;
pub use agistack_bot_protocol::{
    BotSourceFailure, PROGRESS_PEER_MESSAGE, PROGRESS_PEER_TOOL_FAILED, PROGRESS_PEER_TOOL_FINISHED,
};
#[cfg(feature = "in-host")]
pub use runtime::*;
use serde_json::{json, Value};

pub const MAX_BYTES: usize = 64 * 1024;
pub const DEFAULT_TIMEOUT_MS: u64 = 600_000;
pub fn update(status: &str, text: &str) -> Value {
    if text.len() > MAX_BYTES {
        return json!({"status":"unknown","text":"Agent response exceeds limit"});
    }
    json!({"status":status,"text":text})
}

/// Running progress with an optional structural code (for example
/// `peer_tool_finished`). The code is a wake signal only; the coordinator
/// model still decides what the progress means.
pub fn progress_update(text: &str, code: Option<&str>) -> Value {
    let mut value = update("running", text);
    if let (Some(code), Some("running")) = (code, value["status"].as_str()) {
        value["progress_code"] = json!(code);
    }
    value
}

#[test]
fn progress_update_carries_code_only_within_limits() {
    let v = progress_update("Finished read", Some("peer_tool_finished"));
    assert_eq!(v["status"], "running");
    assert_eq!(v["progress_code"], "peer_tool_finished");
    assert!(progress_update("Running read", None)
        .get("progress_code")
        .is_none());
    let big = "x".repeat(MAX_BYTES + 1);
    let v = progress_update(&big, Some("peer_message"));
    assert_eq!(v["status"], "unknown");
    assert!(v.get("progress_code").is_none());
}

/// A paused peer without a typed approval cannot be resumed on this transport.
pub fn missing_approval() -> Value {
    missing_approval_for_locale(agistack_i18n::SupportedLocale::En)
}

/// Locale-aware variant of [`missing_approval`] using the shared server i18n catalog.
pub fn missing_approval_for_locale(locale: agistack_i18n::SupportedLocale) -> Value {
    let key = agistack_i18n::ServerMessageKey::BotMissingApproval;
    json!({
        "status": "failed",
        "code": key.code(),
        "text": agistack_i18n::render_message(locale, key, &[]),
        "side_effects_possible": true,
        "retryable": false
    })
}

/// Render a structured localized bot system notice with a stable machine-readable `code`.
pub fn localized_bot_notice(
    locale: agistack_i18n::SupportedLocale,
    key: agistack_i18n::ServerMessageKey,
) -> Value {
    json!({
        "code": key.code(),
        "text": agistack_i18n::render_message(locale, key, &[])
    })
}

#[test]
fn missing_approval_localizes_for_en_and_zh_cn() {
    let en = missing_approval();
    assert_eq!(en["status"], "failed");
    assert_eq!(en["code"], "bot_missing_approval");
    assert_eq!(
        en["text"],
        "The delegated task ended without a valid approval request."
    );
    assert_eq!(en["side_effects_possible"], true);
    assert_eq!(en["retryable"], false);

    let zh = missing_approval_for_locale(agistack_i18n::SupportedLocale::ZhCn);
    assert_eq!(zh["status"], "failed");
    assert_eq!(zh["code"], "bot_missing_approval");
    assert!(zh["text"].as_str().unwrap().contains("审批请求"));

    let notice = localized_bot_notice(
        agistack_i18n::SupportedLocale::ZhCn,
        agistack_i18n::ServerMessageKey::BotStaleApprovalId,
    );
    assert_eq!(notice["code"], "bot_stale_approval_id");
    assert!(notice["text"].as_str().unwrap().contains("审批请求"));
}

/// The harness has distinct typed question and permission records. A bare
/// call ID (projection fallback) cannot authorize an operation.
pub fn question(kind: &Value, tool: &Value) -> Option<bool> {
    match (kind.as_str()?, tool.as_str()?.trim()) {
        ("ask_user", "ask_user") => Some(true),
        ("tool_approval" | "approval", name) if !name.is_empty() && name != "ask_user" => {
            Some(false)
        }
        _ => None,
    }
}

#[test]
fn unknown_approval_kinds_never_grant_permission() {
    for kind in [Value::Null, json!("future_kind"), json!("ask_user")] {
        assert_eq!(question(&kind, &json!("edit")), None);
    }
    assert_eq!(question(&json!("tool_approval"), &json!("ask_user")), None);
    assert_eq!(question(&json!("ask_user"), &json!("ask_user")), Some(true));
    assert_eq!(
        question(&json!("approval"), &json!("workflow_approval_gate")),
        Some(false)
    );
}

pub fn approval_action(approved: bool, question: bool, answer: &str) -> &'static str {
    match (approved, question) {
        (true, true) if !answer.trim().is_empty() => "answer",
        (true, false) => "approve_once",
        _ => "deny",
    }
}

pub fn approval(id: &str, text: &str, question: bool) -> Value {
    // Legacy clients reserve the first line "ask_user" for a question.
    // A standard ACP permission title is peer-provided display text.
    let first = text
        .split('\n')
        .next()
        .unwrap_or_default()
        .trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    let prefix = match (question, first == "ask_user") {
        (false, true) => "Permission request\n",
        (true, false) => "ask_user\n",
        _ => "",
    };
    let text = format!("{prefix}{text}");
    json!({"status":"waiting_approval","text":text,"approval_id":id,
        "approval_kind": if question { "question" } else { "peer" }})
}

use agistack_bot_protocol::{BotEventPayload, BotFileChange};
fn parse_changes(value: &Value) -> Option<Vec<BotFileChange>> {
    value
        .get("changes")
        .and_then(|v| serde_json::from_value::<Vec<BotFileChange>>(v.clone()).ok())
        .filter(|v| !v.is_empty())
}

/// Terminal transport receipts must carry identical effect and retry semantics
/// whether delivered by a legacy worker or by a standalone Wasm invocation.
pub fn terminal_payload(
    value: &Value,
    elapsed_ms: i64,
    now_ms: i64,
) -> (&'static str, BotEventPayload) {
    let status = value["status"].as_str().unwrap_or("unknown");
    let text = value["text"].as_str().unwrap_or_default().to_string();
    let code = value["code"].as_str().unwrap_or_default().to_string();
    let side_effects = value["side_effects_possible"] != false;
    match status {
        "completed" => (
            "completed",
            BotEventPayload::TaskCompleted {
                result: text,
                evidence: None,
                changes: parse_changes(value),
                tokens: 0,
            },
        ),
        "cancelled" => ("cancelled", BotEventPayload::TaskCancelled { reason: text }),
        "failed" => (
            "failed",
            BotEventPayload::TaskFailed {
                source_failure: crate::BotSourceFailure::from_receipt(value),
                code,
                message: text,
                retryable: !side_effects && value["retryable"] != false,
                side_effects_possible: side_effects,
            },
        ),
        _ if code == "timeout" || text.to_ascii_lowercase().contains("timed out") => (
            "timeout",
            BotEventPayload::TaskTimedOut {
                elapsed_ms,
                side_effects_possible: true,
            },
        ),
        _ => (
            "orphaned",
            BotEventPayload::TaskOrphaned {
                reason: if text.is_empty() {
                    "External worker stopped without a terminal receipt".into()
                } else {
                    text
                },
                last_heartbeat_ms: Some(now_ms),
                side_effects_possible: value["side_effects_possible"].as_bool().unwrap_or(true),
            },
        ),
    }
}
