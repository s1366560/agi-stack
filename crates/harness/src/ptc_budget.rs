//! One monotonic deadline and one read batch across all callbacks of a
//! program, including callbacks re-entering the host through the event bus.
use super::{PtcToolCallRecord, PtcToolInvoker};
use agistack_core::ports::{CoreError, CoreResult};
use serde_json::{json, Value};
use std::sync::Mutex;
use tokio::time::{Duration, Instant};

const MAX_PAGES: usize = 8;

#[derive(Default)]
struct Progress {
    reads: usize,
    returned: usize,
    pages: Vec<Value>,
    expired: bool,
    capped: bool,
}

pub(super) struct ProgramBudget {
    deadline: Instant,
    progress: Mutex<Progress>,
}

impl ProgramBudget {
    pub(super) fn new(wall_ms: u64) -> Self {
        // Reserve a short window for JS to catch the rejection and return
        // partial work. The original Wasmtime fuel and epoch limits still apply.
        let remaining = wall_ms.saturating_sub((wall_ms / 20).min(250));
        Self {
            deadline: Instant::now() + Duration::from_millis(remaining),
            progress: Mutex::default(),
        }
    }

    fn timeout(&self) -> CoreError {
        self.progress.lock().expect("PTC progress").expired = true;
        CoreError::Tool("PTC_TIMEOUT: nested deadline reached; return completed items now".into())
    }

    pub(super) async fn invoke(
        &self,
        invoker: &dyn PtcToolInvoker,
        id: &str,
        tool: &str,
        arguments: Value,
    ) -> CoreResult<PtcToolCallRecord> {
        if Instant::now() >= self.deadline {
            return Err(self.timeout());
        }
        let read = if matches!(tool, "spill_read" | "spill_grep") {
            let mut progress = self.progress.lock().expect("PTC progress");
            if progress.reads >= MAX_PAGES {
                progress.capped = true;
                return Err(CoreError::Tool("PTC_READ_BATCH_LIMIT: return completed pages and next_byte before requesting more".into()));
            }
            progress.reads += 1;
            Some(progress.reads)
        } else {
            None
        };
        // Drop the callback future on timeout. PtcEffects independently
        // fences uncertain writes. There is no replay of a timed out call.
        let call = invoker.invoke_tool(id, tool, arguments);
        let result = tokio::time::timeout_at(self.deadline, call)
            .await
            .map_err(|_| self.timeout())??;
        if !result.is_error {
            let mut progress = self.progress.lock().expect("PTC progress");
            progress.returned += 1;
            if let Some(index) = read {
                let cursor = result.output.get("next_byte");
                let mut page = json!({"read":index});
                if let Some(value) = cursor.filter(|v| v.is_u64() || v.is_null()) {
                    page["next_byte"] = value.clone();
                }
                progress.pages.push(page);
            }
        }
        Ok(result)
    }

    /// Only numeric progress from the actual invoker is eligible. No script
    /// output, tool arguments, user URL, error text or preview is copied here.
    pub(super) fn failure(&self, error: CoreError) -> CoreError {
        let CoreError::Tool(message) = error else {
            return error;
        };
        let progress = self.progress.lock().expect("PTC progress");
        let message = if progress.expired {
            "PTC_TIMEOUT: nested deadline reached".to_string()
        } else if progress.capped {
            "PTC_READ_BATCH_LIMIT: at most 8 spill pages per program".to_string()
        } else if progress.pages.is_empty() {
            return CoreError::Tool(message);
        } else {
            message
        };
        let stats = json!({"returned":progress.returned,"completed_pages":progress.pages});
        CoreError::Tool(format!("{message}. Host progress: {stats}. Verify earlier effects. Resume only missing work, with up to {MAX_PAGES} pages per program; use next_byte as start_byte."))
    }
}

#[cfg(test)]
#[path = "ptc_budget_tests.rs"]
mod tests;
