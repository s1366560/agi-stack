//! Version 1 of the evaluation transport. Operation names are stable wire
//! values. Neither a guest nor a caller supplies the control API destination.
use super::{
    EvalComparisonRequestDto, EvalCreateRunDto, EvalCreateSuiteDto, EvalImportSuiteDto,
    EvalRetryDto,
};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};

pub const PORT: &str = "host.eval_transport";
pub const ID: &str = "agistack.evals";
pub const MAX_BODY: usize = 8 * 1024 * 1024;
pub const READ: &str = "agistack.evals:read";
pub const RUN: &str = "agistack.evals:run";
pub const MANAGE: &str = "agistack.evals:manage";

/// Fixed authority for each control operation, independent of a release's
/// route descriptions and its requested permission declarations.
pub fn operation(method: &str, pattern: &str) -> Option<(&'static str, &'static str)> {
    Some(match (method, pattern) {
        ("GET", "/catalog") => ("catalog", READ),
        ("GET", "/runs") => ("list_runs", READ),
        ("GET", "/runs/{id}") => ("read_run", READ),
        ("GET", "/trials/{id}") => ("read_trial", READ),
        ("GET", "/runs/{id}/export") => ("export_run", READ),
        ("POST", "/comparisons") => ("compare_runs", READ),
        ("POST", "/runs/estimate") => ("estimate_run", RUN),
        ("POST", "/runs") => ("submit_run", RUN),
        ("POST", "/runs/{id}/cancel") => ("cancel_run", RUN),
        ("POST", "/runs/{id}/retry") => ("retry_run", RUN),
        ("POST", "/suites") => ("create_suite", RUN),
        ("POST", "/suites/import") => ("import_suite", RUN),
        ("POST", "/suites/{id}/publish") => ("publish_suite", RUN),
        ("POST", "/suites/{id}/revoke") => ("revoke_suite", RUN),
        ("POST", "/credentials") => ("bind_provider", MANAGE),
        _ => return None,
    })
}

pub fn valid_id(id: &str) -> bool {
    (1..=160).contains(&id.len())
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        && !id.starts_with('.')
        && !id.contains("..")
}

fn checked<T: Serialize + DeserializeOwned>(body: &[u8]) -> Option<Value> {
    serde_json::to_value(serde_json::from_slice::<T>(body).ok()?).ok()
}

/// The guest can admit public requests. The protected transport independently
/// re-encodes the original bytes. Binding keys are never public payloads.
pub fn public_body(op: &str, body: &[u8]) -> Option<Value> {
    match op {
        "catalog" | "list_runs" | "read_run" | "read_trial" | "export_run" => {
            body.is_empty().then_some(Value::Null)
        }
        "submit_run" | "estimate_run" => checked::<EvalCreateRunDto>(body),
        "retry_run" => checked::<EvalRetryDto>(body),
        "create_suite" => checked::<EvalCreateSuiteDto>(body),
        "import_suite" => checked::<EvalImportSuiteDto>(body),
        "compare_runs" => checked::<EvalComparisonRequestDto>(body),
        "cancel_run" | "publish_suite" | "revoke_suite" => (body.is_empty()
            || serde_json::from_slice::<Value>(body).ok()? == json!({}))
        .then(|| json!({})),
        _ => None,
    }
}
