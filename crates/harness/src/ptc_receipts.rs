//! Only host-observed steps become audit events. The provider's independent
//! records stay in the program reply and cannot add, remove or repeat a step.
#[path = "ptc_budget.rs"]
mod budget;
use budget::ProgramBudget;

use super::{PtcAuditLog, PtcToolCallRecord, PtcToolInvoker};
use agistack_core::ports::CoreResult;
use async_trait::async_trait;
use serde_json::Value;
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub(super) struct CompletedSteps {
    limit: usize,
    steps: Arc<Mutex<Vec<PtcToolCallRecord>>>,
    budget: Arc<ProgramBudget>,
}

impl CompletedSteps {
    pub(super) fn observe(&self, id: &str, tool: &str, result: &CoreResult<PtcToolCallRecord>) {
        let Ok(mut steps) = self.steps.lock() else {
            return;
        };
        if steps.len() >= self.limit {
            return;
        }
        let (call_id, name, is_error, result_preview) = match result {
            Ok(r) => (&*r.call_id, &*r.tool, r.is_error, audit_preview(r)),
            Err(_) => (id, tool, true, String::new()),
        };
        // Never persist a second copy of arguments, outputs or error text.
        steps.push(PtcToolCallRecord {
            call_id: call_id.chars().take(256).collect(),
            tool: name.chars().take(128).collect(),
            is_error,
            arguments: Value::Null,
            output: Value::Null,
            result_preview,
        });
    }
}

fn audit_preview(record: &PtcToolCallRecord) -> String {
    // Observation happens before the WASM bridge redacts its secret operations.
    if record.tool == "__agistack_host_api"
        && record
            .arguments
            .get("op")
            .and_then(Value::as_str)
            .is_some_and(|op| op.starts_with("secret."))
    {
        return "[REDACTED]".into();
    }
    if record.is_error {
        return String::new();
    }
    record.result_preview.chars().take(160).collect()
}

pub(super) struct ProgramReceipts<'a> {
    log: &'a PtcAuditLog,
    parent: &'a str,
    completed: CompletedSteps,
    confirmed_steps: usize,
}

impl<'a> ProgramReceipts<'a> {
    pub(super) fn new(log: &'a PtcAuditLog, parent: &'a str, limit: usize) -> Self {
        Self {
            log,
            parent,
            confirmed_steps: 0,
            completed: CompletedSteps {
                limit,
                steps: Arc::default(),
                budget: Arc::new(ProgramBudget::new(
                    agistack_core::agent::PtcQuota::default().max_wall_ms,
                )),
            },
        }
    }
    pub(super) fn failure(
        &self,
        err: agistack_core::ports::CoreError,
    ) -> agistack_core::ports::CoreError {
        self.completed.budget.failure(err)
    }
    pub(super) fn observer(&self) -> CompletedSteps {
        self.completed.clone()
    }
    pub(super) fn supplied(&mut self, records: &[PtcToolCallRecord]) {
        let Ok(mut steps) = self.completed.steps.lock() else {
            return;
        };
        // A provider may omit or sanitize rows. Match each occurrence only
        // once, even for repeated calls with the same default nested ID.
        let mut available: Vec<_> = records.iter().take(self.completed.limit).collect();
        for step in steps.iter_mut() {
            let matched = available
                .iter()
                .position(|row| {
                    row.call_id == step.call_id
                        && row.tool == step.tool
                        && row.is_error == step.is_error
                })
                .map(|index| available.remove(index).result_preview.as_str());
            match matched {
                Some("[REDACTED]") => step.result_preview = "[REDACTED]".into(),
                Some(text) if text == step.result_preview => (),
                _ if step.result_preview == "[REDACTED]" => (),
                _ => step.result_preview.clear(),
            }
        }
        self.confirmed_steps = steps.len();
    }
}

impl Drop for ProgramReceipts<'_> {
    fn drop(&mut self) {
        let Ok(mut steps) = self.completed.steps.lock() else {
            return;
        };
        // Interruptions and late callbacks have no provider confirmation.
        for step in steps.iter_mut().skip(self.confirmed_steps) {
            step.result_preview.clear();
        }
        if !steps.is_empty() {
            if let Ok(mut log) = self.log.lock() {
                log.push((self.parent.to_owned(), std::mem::take(&mut *steps)));
            }
        }
    }
}

pub(super) struct RecordedDispatch<'a>(pub &'a dyn PtcToolInvoker, pub CompletedSteps);

#[async_trait]
impl PtcToolInvoker for RecordedDispatch<'_> {
    async fn invoke_tool(
        &self,
        id: &str,
        tool: &str,
        arguments: Value,
    ) -> CoreResult<PtcToolCallRecord> {
        let result = self.1.budget.invoke(self.0, id, tool, arguments).await;
        self.1.observe(id, tool, &result);
        result
    }
}
