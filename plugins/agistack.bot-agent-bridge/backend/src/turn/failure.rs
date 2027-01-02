//! Extract facts only from typed events in an owner- and run-bound snapshot.
//! Never infer a failure from assistant prose or forward tool contents.
use super::*;

#[derive(Default)]
pub(crate) struct Evidence<'a> {
    calls: std::collections::BTreeMap<&'a str, &'a str>,
    completed: Option<u32>,
    needs_delivery: bool,
    cause: Option<BotSourceFailure>,
    delivery: Option<&'a Value>,
    truncation_step: Option<u32>,
}

fn step(data: &Value) -> Option<u32> {
    data["step"].as_u64()?.try_into().ok()
}

fn source(stage: &str, code: &str) -> BotSourceFailure {
    BotSourceFailure {
        stage: stage.into(),
        code: code.into(),
        ..Default::default()
    }
}

impl<'a> Evidence<'a> {
    pub(crate) fn direct(reply: &'a Value) -> Self {
        Self {
            delivery: reply.get("delivery"),
            ..Default::default()
        }
    }

    pub(crate) fn absorb(&mut self, payload: &'a Value) {
        let data = &payload["data"];
        match payload["type"].as_str() {
            Some("turn_start" | "user_message") => *self = Self::default(),
            Some("assistant_attempt") => {
                let mut failure = source(
                    "model",
                    data["failure_code"].as_str().unwrap_or("UNCLASSIFIED"),
                );
                failure.diagnostic_id = data["diagnostic_id"].as_str().map(str::to_owned);
                failure.step = step(data);
                self.cause = failure.sanitized();
            }
            // A fresh generation supersedes earlier probes or a recovered attempt.
            Some("assistant_message") if data["interrupted"] != true => self.cause = None,
            Some("tool_call") => {
                self.needs_delivery = true;
                if let (Some(id), Some(name)) = (data["call_id"].as_str(), data["name"].as_str()) {
                    self.calls.insert(id, name);
                }
            }
            Some("tool_result") => {
                self.needs_delivery = true;
                let completed = self.completed.get_or_insert(0);
                let tool = data["call_id"]
                    .as_str()
                    .and_then(|id| self.calls.remove(id));
                if data["is_error"] == false {
                    *completed = completed.saturating_add(1);
                } else if data["is_error"] == true
                    && data["error"]["code"] != "TOOL_BATCH_SKIPPED"
                    && !self.cause.as_ref().is_some_and(|f| f.stage == "model")
                {
                    let mut failure = source(
                        "tool",
                        data["error"]["code"].as_str().unwrap_or("TOOL_FAILED"),
                    );
                    failure.step = step(data);
                    failure.tool = tool.map(str::to_owned);
                    self.cause = failure
                        .sanitized()
                        .or_else(|| Some(source("tool", "TOOL_FAILED")));
                }
            }
            Some("plugin_custom") if data["plugin_id"] == PROVIDER => {
                match data["event_type"].as_str() {
                    Some("model.truncation.v1") => self.truncation_step = step(&data["payload"]),
                    Some("delivery.v1") => self.delivery = data["payload"].get("delivery"),
                    Some("delivery.unreported.v1") => {
                        self.needs_delivery = true;
                        self.delivery = None;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    pub(crate) fn finish(self, status: &str, reason: &str, text: &str) -> Value {
        let mut cause = match reason {
            "completed" => match self.delivery.map(|v| v["outcome"].as_str()) {
                None if !self.needs_delivery => None,
                Some(Some("delivered")) => None,
                Some(Some("partial")) => Some(source("delivery", "DELIVERY_PARTIAL")),
                Some(Some("blocked")) => Some(source("delivery", "DELIVERY_BLOCKED")),
                _ => Some(source("delivery", "DELIVERY_UNVERIFIED")),
            },
            "max_tokens" => Some(BotSourceFailure {
                step: self.truncation_step,
                ..source("model", "OUTPUT_LIMIT")
            }),
            "refusal" => Some(source("model", "MODEL_REFUSAL")),
            "error" if status == "failed" => self.cause,
            _ => None,
        };
        let Some(failure) = cause.as_mut() else {
            return result(status, reason, text);
        };
        failure.completed_calls = self.completed;
        failure.partial = !text.trim().is_empty()
            || matches!(
                failure.code.as_str(),
                "DELIVERY_PARTIAL" | "PARTIAL_RESPONSE"
            );
        let mut value = update(
            "failed",
            if text.trim().is_empty() || text.len() > MAX_BYTES {
                &failure.code
            } else {
                text
            },
        );
        value["source_failure"] = json!(failure);
        value["code"] = json!(failure.code);
        // The source cannot attest that previous steps had no side effects.
        value["retryable"] = json!(false);
        value
    }
}
